//! Values as the executor holds them: numbers inline, bytes by where
//! they lie (the arena, a parameter, the literal pool, the defaults'
//! pool, the caller's role name), so that a value never borrows memory
//! an `exists` or a cursor then writes. They are read back as
//! [`Value`]s, compared, added and encoded into result and let rows.

use super::{ArgRef, Args, Fail};
use std::cmp::Ordering;
use td_db::types::{Type, Value, BLOB_ID};
use td_db_client::schema::BinOp;

/// Where a value's bytes lie.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Src {
    Arena,
    Literal,
    Pool,
    Caller,
    /// A parameter; `elem` is `u16::MAX` for a scalar, else the index
    /// of an array's element.
    Arg {
        param: u16,
        elem: u16,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Loc {
    pub src: Src,
    pub at: u32,
    pub len: u32,
}

/// A value of the executor's stack, a register's column or a let row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum V {
    #[default]
    Null,
    Bool(bool),
    Uint(u64),
    Int(i64),
    Time(i64),
    Bytes(Loc),
    Text(Loc),
    Blob(Loc),
}

/// What a value's bytes are read from.
pub(crate) struct Mem<'m> {
    pub arena: &'m [u8],
    pub literals: &'m [u8],
    pub pool: &'m [u8],
    pub caller: &'m str,
    pub args: &'m Args<'m>,
}

impl<'m> Mem<'m> {
    pub fn bytes(&self, l: Loc) -> Result<&'m [u8], Fail> {
        let span = |b: &'m [u8]| {
            let start = l.at as usize;
            b.get(start..start.saturating_add(l.len as usize))
                .ok_or(Fail::Invalid("a value outside its memory"))
        };
        match l.src {
            Src::Arena => span(self.arena),
            Src::Literal => span(self.literals),
            Src::Pool => span(self.pool),
            Src::Caller => span(self.caller.as_bytes()),
            Src::Arg { param, elem } => span(arg_bytes(self.args, param, elem)?),
        }
    }

    /// The [`Value`] a `V` stands for.
    pub fn value(&self, v: V) -> Result<Value<'m>, Fail> {
        Ok(match v {
            V::Null => Value::Null,
            V::Bool(b) => Value::Bool(b),
            V::Uint(n) => Value::Uint(n),
            V::Int(n) => Value::Int(n),
            V::Time(n) => Value::Time(n),
            V::Bytes(l) => Value::Bytes(self.bytes(l)?),
            V::Text(l) => {
                Value::Text(std::str::from_utf8(self.bytes(l)?).map_err(|_| Fail::Invalid("text"))?)
            }
            V::Blob(l) => Value::Blob(
                <&[u8; BLOB_ID]>::try_from(self.bytes(l)?).map_err(|_| Fail::Invalid("blob"))?,
            ),
        })
    }
}

/// A parameter's value: a scalar, or an array's element.
pub(crate) fn arg_value<'a>(args: &Args<'a>, param: u16, elem: u16) -> Result<Value<'a>, Fail> {
    match (args.get(usize::from(param)), elem) {
        (Some(ArgRef::Value(v)), u16::MAX) => Ok(v),
        (Some(ArgRef::Array(a)), e) if e != u16::MAX => a
            .get(usize::from(e))
            .ok_or(Fail::Invalid("an array element past its length")),
        _ => Err(Fail::Invalid("a parameter of another shape")),
    }
}

/// A bytes, text or blob parameter's bytes, or an array's element's,
/// read in place without checking text again.
fn arg_bytes<'a>(args: &Args<'a>, param: u16, elem: u16) -> Result<&'a [u8], Fail> {
    let p = usize::from(param);
    let b = if elem == u16::MAX {
        args.raw(p)
    } else {
        match args.get(p) {
            Some(ArgRef::Array(a)) => match a.element_type() {
                Type::Bytes(_) | Type::Blob | Type::VarBytes(_) | Type::Text(_) => {
                    a.raw(usize::from(elem))
                }
                _ => None,
            },
            _ => None,
        }
    };
    b.ok_or(Fail::Invalid("a parameter is not bytes"))
}

/// A `V` for a [`Value`] whose bytes lie at `loc`'s source.
pub(crate) fn from_value(v: Value<'_>, loc: impl Fn(&[u8]) -> Loc) -> V {
    match v {
        Value::Null => V::Null,
        Value::Bool(b) => V::Bool(b),
        Value::Uint(n) => V::Uint(n),
        Value::Int(n) => V::Int(n),
        Value::Time(n) => V::Time(n),
        Value::Bytes(b) => V::Bytes(loc(b)),
        Value::Text(t) => V::Text(loc(t.as_bytes())),
        Value::Blob(b) => V::Blob(loc(b.as_slice())),
    }
}

/// Compare two non-null values of one type: numbers by value, bytes
/// and text bytewise.
pub(crate) fn compare(m: &Mem<'_>, a: V, b: V) -> Result<Ordering, Fail> {
    Ok(match (a, b) {
        (V::Bool(x), V::Bool(y)) => x.cmp(&y),
        (V::Uint(x), V::Uint(y)) => x.cmp(&y),
        (V::Int(x), V::Int(y)) | (V::Time(x), V::Time(y)) => x.cmp(&y),
        (V::Bytes(x), V::Bytes(y))
        | (V::Text(x), V::Text(y))
        | (V::Blob(x), V::Blob(y))
        | (V::Bytes(x), V::Blob(y))
        | (V::Blob(x), V::Bytes(y)) => m.bytes(x)?.cmp(m.bytes(y)?),
        _ => return Err(Fail::Invalid("values of two types compared")),
    })
}

/// Whether an ordering satisfies a comparison operator.
pub(crate) fn holds(op: BinOp, o: Ordering) -> Result<bool, Fail> {
    Ok(match op {
        BinOp::Eq => o.is_eq(),
        BinOp::Ne => o.is_ne(),
        BinOp::Lt => o.is_lt(),
        BinOp::Le => o.is_le(),
        BinOp::Gt => o.is_gt(),
        BinOp::Ge => o.is_ge(),
        _ => return Err(Fail::Invalid("not a comparison")),
    })
}

/// The largest value of an unsigned type.
fn umax(ty: Type) -> u64 {
    match ty {
        Type::U8 => u64::from(u8::MAX),
        Type::U16 => u64::from(u16::MAX),
        Type::U32 => u64::from(u32::MAX),
        _ => u64::MAX,
    }
}

/// `a + b` or `a - b` of `ty`, checked: `None` on overflow, which
/// aborts the statement.
pub(crate) fn arith(ty: Type, add: bool, a: V, b: V) -> Result<Option<V>, Fail> {
    Ok(match (a, b) {
        (V::Uint(x), V::Uint(y)) => {
            let r = if add {
                x.checked_add(y)
            } else {
                x.checked_sub(y)
            };
            r.filter(|&r| r <= umax(ty)).map(V::Uint)
        }
        (V::Int(x), V::Int(y)) => {
            let r = if add {
                x.checked_add(y)
            } else {
                x.checked_sub(y)
            };
            r.map(V::Int)
        }
        (V::Time(x), V::Time(y)) => {
            let r = if add {
                x.checked_add(y)
            } else {
                x.checked_sub(y)
            };
            r.map(V::Time)
        }
        _ => return Err(Fail::Invalid("arithmetic on another type")),
    })
}

/// The bytes a non-null value of `ty` takes in a result or let row: a
/// fixed width, or a `u16` length and the bytes (at most the planner's
/// `Type::row_width`).
fn put(out: &mut [u8], at: &mut usize, bytes: &[u8]) -> Result<(), Fail> {
    let end = at
        .checked_add(bytes.len())
        .ok_or(Fail::Invalid("row too long"))?;
    out.get_mut(*at..end)
        .ok_or(Fail::Invalid("row too long"))?
        .copy_from_slice(bytes);
    *at = end;
    Ok(())
}

/// Encode `values` of `types` as a row: a null bitmap of a bit per
/// value, then each non-null value, fixed-width types little endian at
/// their width, variable ones a `u16` length and their bytes. Returns
/// the length written at `out`'s start.
pub(crate) fn encode_row(
    m: &Mem<'_>,
    types: impl Iterator<Item = Type> + Clone,
    values: &[V],
    out: &mut [u8],
) -> Result<usize, Fail> {
    let n = values.len();
    let bitmap = n.div_ceil(8);
    out.get_mut(..bitmap)
        .ok_or(Fail::Invalid("row too long"))?
        .fill(0);
    let mut at = bitmap;
    for (i, (ty, v)) in types.zip(values).enumerate() {
        if *v == V::Null {
            if let Some(b) = out.get_mut(i / 8) {
                *b |= 1 << (i % 8);
            }
            continue;
        }
        put_value(m, ty, *v, out, &mut at)?;
    }
    Ok(at)
}

fn put_value(m: &Mem<'_>, ty: Type, v: V, out: &mut [u8], at: &mut usize) -> Result<(), Fail> {
    match (ty, v) {
        (Type::Bool, V::Bool(b)) => put(out, at, &[u8::from(b)]),
        (Type::U8 | Type::U16 | Type::U32 | Type::U64, V::Uint(n)) => {
            let w = ty.fixed_width().unwrap_or(8);
            put(out, at, n.to_le_bytes().get(..w).unwrap_or_default())
        }
        (Type::I64, V::Int(n)) | (Type::Time, V::Time(n)) => put(out, at, &n.to_le_bytes()),
        (Type::Bytes(_) | Type::Blob, V::Bytes(l) | V::Blob(l)) => put(out, at, m.bytes(l)?),
        (Type::VarBytes(_) | Type::Text(_), V::Bytes(l) | V::Text(l)) => {
            let b = m.bytes(l)?;
            let len = u16::try_from(b.len()).map_err(|_| Fail::Invalid("value too long"))?;
            put(out, at, &len.to_le_bytes())?;
            put(out, at, b)
        }
        _ => Err(Fail::Invalid("a value of another type")),
    }
}

/// Decode item `k` of a row `encode_row` wrote at `row` (an arena
/// offset), of `types`; its bytes stay where they are. Returns the
/// value, and with `k` past the last, the row's length.
pub(crate) fn decode_item(
    arena: &[u8],
    row: usize,
    types: impl Iterator<Item = Type>,
    n: usize,
    k: usize,
) -> Result<(V, usize), Fail> {
    let bitmap = n.div_ceil(8);
    let flags = arena
        .get(row..row.saturating_add(bitmap))
        .ok_or(Fail::Invalid("a let row outside the arena"))?;
    let mut at = row.saturating_add(bitmap);
    let mut found = V::Null;
    let short = || Fail::Invalid("a let row cut short");
    for (i, ty) in types.enumerate().take(n) {
        let null = flags.get(i / 8).is_some_and(|b| b & (1 << (i % 8)) != 0);
        if null {
            continue;
        }
        let (v, len) = match ty.fixed_width() {
            Some(w) => {
                let b = arena.get(at..at.saturating_add(w)).ok_or_else(short)?;
                let mut le = [0u8; 8];
                if let Some(d) = le.get_mut(..w.min(8)) {
                    d.copy_from_slice(b.get(..w.min(8)).unwrap_or_default());
                }
                let loc = Loc {
                    src: Src::Arena,
                    at: u32::try_from(at).map_err(|_| short())?,
                    len: u32::try_from(w).map_err(|_| short())?,
                };
                let v = match ty {
                    Type::Bool => V::Bool(le.first().is_some_and(|&x| x != 0)),
                    Type::U8 | Type::U16 | Type::U32 | Type::U64 => V::Uint(u64::from_le_bytes(le)),
                    Type::I64 => V::Int(i64::from_le_bytes(le)),
                    Type::Time => V::Time(i64::from_le_bytes(le)),
                    Type::Blob => V::Blob(loc),
                    _ => V::Bytes(loc),
                };
                (v, w)
            }
            None => {
                let l = arena.get(at..at.saturating_add(2)).ok_or_else(short)?;
                let len = usize::from(u16::from_le_bytes([
                    l.first().copied().unwrap_or(0),
                    l.get(1).copied().unwrap_or(0),
                ]));
                let loc = Loc {
                    src: Src::Arena,
                    at: u32::try_from(at.saturating_add(2)).map_err(|_| short())?,
                    len: u32::try_from(len).map_err(|_| short())?,
                };
                let v = if matches!(ty, Type::Text(_)) {
                    V::Text(loc)
                } else {
                    V::Bytes(loc)
                };
                (v, 2 + len)
            }
        };
        if i == k {
            found = v;
        }
        at = at.saturating_add(len);
    }
    Ok((found, at.saturating_sub(row)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn rows_round_trip_and_fit_the_row_width() {
        let types = [
            Type::U16,
            Type::Text(10),
            Type::Bool,
            Type::I64,
            Type::Bytes(3),
        ];
        let mut arena = vec![0u8; 64];
        arena[40..45].copy_from_slice(b"hello");
        arena[50..53].copy_from_slice(b"abc");
        let m = Mem {
            arena: &arena,
            literals: &[],
            pool: &[],
            caller: "",
            args: &Args::EMPTY,
        };
        let at = |a, l| Loc {
            src: Src::Arena,
            at: a,
            len: l,
        };
        let values = [
            V::Uint(513),
            V::Text(at(40, 5)),
            V::Null,
            V::Int(-2),
            V::Bytes(at(50, 3)),
        ];
        let mut out = [0u8; 40];
        let n = encode_row(&m, types.iter().copied(), &values, &mut out).unwrap();
        let width: usize = 1 + types.iter().map(|t| t.row_width()).sum::<usize>();
        assert!(n <= width);
        arena[..n].copy_from_slice(&out[..n]);
        let m2 = arena.clone();
        let (v, len) = decode_item(&m2, 0, types.iter().copied(), 5, 9).unwrap();
        assert_eq!((v, len), (V::Null, n));
        assert_eq!(
            decode_item(&m2, 0, types.iter().copied(), 5, 0).unwrap().0,
            V::Uint(513)
        );
        assert_eq!(
            decode_item(&m2, 0, types.iter().copied(), 5, 3).unwrap().0,
            V::Int(-2)
        );
        let (t, _) = decode_item(&m2, 0, types.iter().copied(), 5, 1).unwrap();
        let mm = Mem {
            arena: &m2,
            literals: &[],
            pool: &[],
            caller: "",
            args: &Args::EMPTY,
        };
        assert_eq!(mm.value(t).unwrap(), Value::Text("hello"));
    }

    #[test]
    fn arithmetic_is_checked_by_type() {
        assert_eq!(
            arith(Type::U8, true, V::Uint(200), V::Uint(55)).unwrap(),
            Some(V::Uint(255))
        );
        assert_eq!(
            arith(Type::U8, true, V::Uint(200), V::Uint(56)).unwrap(),
            None
        );
        assert_eq!(
            arith(Type::U64, false, V::Uint(1), V::Uint(2)).unwrap(),
            None
        );
        assert_eq!(
            arith(Type::I64, false, V::Int(i64::MIN), V::Int(1)).unwrap(),
            None
        );
    }
}
