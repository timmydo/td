//! The reference the executor is held to: the schema's statements
//! interpreted from their syntax tree over in-memory tables, by full
//! scans in path order, with no plan, register, cursor or arena. It
//! keeps the store's trees too as the executor must have written them,
//! from its rows alone; a trigram index's postings as sets: which
//! documents are pending, which merged, which numbers ever entered a
//! merge (DESIGN.md §14).

use std::cell::Cell;
use std::collections::BTreeMap;
use td_db::key;
use td_db::row::{Field, RowSchema};
use td_db::types::{Column, Type, Value};
use td_db_client::schema::{
    BinOp, Body, Conflict, ExprKind, IndexKind, Order, Over, Res, Run, Schema, StepKind, Ty,
    PRIMARY_PATH,
};

/// An owned value.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum O {
    Null,
    Bool(bool),
    Uint(u64),
    Int(i64),
    Time(i64),
    Bytes(Vec<u8>),
    Text(String),
    Blob([u8; 32]),
}

impl O {
    pub fn value(&self) -> Value<'_> {
        match self {
            O::Null => Value::Null,
            O::Bool(b) => Value::Bool(*b),
            O::Uint(n) => Value::Uint(*n),
            O::Int(n) => Value::Int(*n),
            O::Time(n) => Value::Time(*n),
            O::Bytes(b) => Value::Bytes(b),
            O::Text(t) => Value::Text(t),
            O::Blob(b) => Value::Blob(b),
        }
    }

    fn bytes(&self) -> &[u8] {
        match self {
            O::Bytes(b) => b,
            O::Text(t) => t.as_bytes(),
            O::Blob(b) => b,
            _ => &[],
        }
    }
}

#[derive(Clone, Debug)]
pub enum MArg {
    V(O),
    A(Vec<O>),
}

/// A trigram document: its number, scope and set, `None` for
/// `overflow`, and whether a merge moved it into postings.
#[derive(Clone, Debug)]
pub struct Doc {
    pub num: u32,
    pub scope: Vec<u8>,
    pub set: Option<Vec<u32>>,
    pub merged: bool,
}

/// A number that entered a merge's slice: its scope and set, which
/// its postings may keep after its row is gone.
pub type Ever = BTreeMap<u32, (Vec<u8>, Option<Vec<u32>>)>;

#[derive(Clone, Debug, Default)]
pub struct State {
    /// Per table, primary key bytes to the row's every column.
    pub tables: Vec<BTreeMap<Vec<u8>, Vec<O>>>,
    /// Per index (trigram ones used), primary key bytes to document.
    pub docs: Vec<BTreeMap<Vec<u8>, Doc>>,
    pub counters: Vec<u32>,
    /// Per trigram index: every number a slice took, and the slice a
    /// merge has under way.
    pub ever: Vec<Ever>,
    pub slice: Vec<Option<Vec<u32>>>,
    /// Per table, primary key bytes to the row format it was written
    /// in (DESIGN.md §15): its table's when it was last written.
    pub fmt: Vec<BTreeMap<Vec<u8>, u16>>,
}

/// How a transaction aborted: a call's constraint, or a foreign key
/// at the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Abort {
    Call(u16, u16),
    End(u16),
}

type Rows = Vec<Vec<O>>;
type Place = (Option<O>, Option<Vec<O>>, u64);
type Cols = Vec<(u32, Column)>;

/// A let: its items' types, whether a `count`'s, its rows.
#[derive(Clone, Debug, Default)]
struct Let {
    types: Vec<Type>,
    count: bool,
    rows: Rows,
}

#[derive(Default)]
struct Env<'e> {
    args: &'e [MArg],
    caller: &'e str,
    rows: Vec<(u32, Vec<O>)>,
    lets: BTreeMap<u32, Let>,
    /// A `for`'s element or row, and its ordinal.
    loops: BTreeMap<u32, Place>,
    /// In a search's candidate mode, whether the row `contains` last
    /// judged truly holds the term.
    matched: Option<bool>,
}

pub struct Model<'a> {
    pub s: &'a Schema<'a>,
    pub st: State,
    /// Each table's row format, and the format that added each column,
    /// as the catalog says.
    pub formats: Vec<u16>,
    pub since: Vec<u16>,
    pub now: i64,
    /// A blob id's trigram set as its upload gives it.
    pub blob_sets: BTreeMap<[u8; 32], Option<Vec<u32>>>,
    /// Candidate mode: `contains` admits every indexed row of its
    /// scope and records whether it truly matches; a query's own
    /// `limit` is lifted.
    any: Cell<bool>,
}

pub fn trigrams(b: &[u8]) -> Option<Vec<u32>> {
    let mut v: Vec<u32> = b
        .windows(3)
        .map(|w| (u32::from(w[0]) << 16) | (u32::from(w[1]) << 8) | u32::from(w[2]))
        .collect();
    v.sort_unstable();
    v.dedup();
    (v.len() <= 65_536).then_some(v)
}

fn umax(ty: Type) -> u64 {
    match ty {
        Type::U8 => 255,
        Type::U16 => 65_535,
        Type::U32 => u64::from(u32::MAX),
        _ => u64::MAX,
    }
}

fn scalar(ty: Ty) -> Type {
    match ty {
        Ty::Scalar { ty, .. } => ty,
        _ => Type::Bool,
    }
}

fn cmp(a: &O, b: &O) -> std::cmp::Ordering {
    match (a, b) {
        (O::Bytes(x), O::Blob(y)) => x.as_slice().cmp(y.as_slice()),
        (O::Blob(x), O::Bytes(y)) => x.as_slice().cmp(y.as_slice()),
        _ => a.cmp(b),
    }
}

fn not(v: O) -> O {
    match v {
        O::Bool(b) => O::Bool(!b),
        o => o,
    }
}

/// The result and let row codec: a null bitmap, then fixed values little
/// endian at their width and variable ones after a `u16` length.
pub fn encode_row(types: &[Type], values: &[O]) -> Vec<u8> {
    let mut out = vec![0u8; values.len().div_ceil(8)];
    for (i, (ty, v)) in types.iter().zip(values).enumerate() {
        match v {
            O::Null => out[i / 8] |= 1 << (i % 8),
            O::Bool(b) => out.push(u8::from(*b)),
            O::Uint(n) => out.extend_from_slice(&n.to_le_bytes()[..ty.fixed_width().unwrap()]),
            O::Int(n) | O::Time(n) => out.extend_from_slice(&n.to_le_bytes()),
            O::Blob(b) => out.extend_from_slice(b),
            O::Bytes(b) if ty.fixed_width().is_some() => out.extend_from_slice(b),
            O::Bytes(b) => {
                out.extend_from_slice(&(b.len() as u16).to_le_bytes());
                out.extend_from_slice(b);
            }
            O::Text(t) => {
                out.extend_from_slice(&(t.len() as u16).to_le_bytes());
                out.extend_from_slice(t.as_bytes());
            }
        }
    }
    out
}

impl<'a> Model<'a> {
    pub fn new(s: &'a Schema<'a>, now: i64) -> Self {
        Self {
            s,
            st: State {
                tables: vec![BTreeMap::new(); s.tables().len()],
                docs: vec![BTreeMap::new(); s.indexes().len()],
                counters: vec![0; s.indexes().len()],
                ever: vec![BTreeMap::new(); s.indexes().len()],
                slice: vec![None; s.indexes().len()],
                fmt: vec![BTreeMap::new(); s.tables().len()],
            },
            formats: vec![0; s.tables().len()],
            since: vec![0; s.columns().len()],
            now,
            blob_sets: BTreeMap::new(),
            any: Cell::new(false),
        }
    }

    fn col(&self, c: u32) -> td_db_client::schema::Column {
        self.s.columns()[c as usize]
    }

    fn column(&self, part: u32) -> Column {
        let p = self.s.parts()[part as usize];
        let c = self.col(p.column);
        Column {
            ty: c.ty,
            nullable: c.nullable,
            descending: p.desc,
        }
    }

    /// A table's primary key columns: (schema column, key column).
    fn pk_cols(&self, t: u32) -> Vec<(u32, Column)> {
        let t = self.s.tables()[t as usize];
        t.primary
            .ids()
            .map(|p| (self.s.parts()[p as usize].column, self.column(p)))
            .collect()
    }

    fn off(&self, t: u32, column: u32) -> usize {
        (column - self.s.tables()[t as usize].columns.start) as usize
    }

    fn encode(&self, t: u32, cols: &[(u32, Column)], row: &[O]) -> Vec<u8> {
        let vals: Vec<Value<'_>> = cols
            .iter()
            .map(|(c, _)| row[self.off(t, *c)].value())
            .collect();
        let cs: Vec<Column> = cols.iter().map(|(_, c)| *c).collect();
        let mut out = vec![0u8; key::KEY_MAX];
        let n = key::encode(&cs, &vals, &mut out).unwrap();
        out.truncate(n);
        out
    }

    pub fn pk(&self, t: u32, row: &[O]) -> Vec<u8> {
        self.encode(t, &self.pk_cols(t), row)
    }

    /// An index's parts and its primary key suffix.
    fn index_cols(&self, i: u32) -> (Cols, Cols) {
        let ix = self.s.indexes()[i as usize];
        let parts: Vec<(u32, Column)> = ix
            .parts
            .ids()
            .map(|p| (self.s.parts()[p as usize].column, self.column(p)))
            .collect();
        let t = self.table_of(i);
        let suffix = if ix.kind == IndexKind::Trigram {
            vec![]
        } else {
            self.pk_cols(t)
                .into_iter()
                .filter(|(c, _)| !parts.iter().any(|(p, _)| p == c))
                .collect()
        };
        (parts, suffix)
    }

    pub fn table_of(&self, i: u32) -> u32 {
        self.s
            .tables()
            .iter()
            .position(|t| t.indexes.ids().any(|j| j == i))
            .unwrap() as u32
    }

    /// The order a lookup on `index` reads rows in.
    fn path_key(&self, t: u32, index: u32, row: &[O]) -> Vec<u8> {
        if index == PRIMARY_PATH {
            return self.pk(t, row);
        }
        let (mut parts, suffix) = self.index_cols(index);
        parts.extend(suffix);
        self.encode(t, &parts, row)
    }

    fn bind_table_row(&self, env: &mut Env<'_>, t: u32, row: &[O]) {
        let src = self.s.tables()[t as usize].source;
        env.rows.push((src, row.to_vec()));
    }

    /// A table-level predicate (`check`, partial index) on a row.
    fn row_pred(&self, t: u32, expr: u32, row: &[O]) -> Result<O, u16> {
        let mut env = Env::default();
        self.bind_table_row(&mut env, t, row);
        self.eval(&mut env, expr)
    }

    // Expressions.

    fn eval(&self, env: &mut Env<'_>, id: u32) -> Result<O, u16> {
        let e = self.s.exprs()[id as usize];
        let ty = scalar(e.ty);
        Ok(match e.kind {
            ExprKind::Int(n) => match ty {
                Type::I64 => O::Int(n as i64),
                Type::Time => O::Time(n as i64),
                _ => O::Uint(n),
            },
            ExprKind::NegInt(n) => {
                let v = 0i64.wrapping_sub(n as i64);
                if ty == Type::Time {
                    O::Time(v)
                } else {
                    O::Int(v)
                }
            }
            ExprKind::Str(n) => {
                let mut out = vec![0u8; n.len as usize];
                let len = self.s.string_value(n, &mut out).unwrap();
                out.truncate(len);
                match ty {
                    Type::Text(_) => O::Text(String::from_utf8(out).unwrap()),
                    _ => O::Bytes(out),
                }
            }
            ExprKind::Bytes(n) => {
                let mut out = vec![0u8; n.len as usize];
                let len = self.s.bytes_value(n, &mut out).unwrap();
                out.truncate(len);
                O::Bytes(out)
            }
            ExprKind::Bool(b) => O::Bool(b),
            ExprKind::Null => O::Null,
            ExprKind::Param(_) | ExprKind::Ref { .. } => self.reference(env, e.res)?,
            ExprKind::Not(x) => not(self.eval(env, x)?),
            ExprKind::Binary { op, left, right } => self.binary(env, op, left, right, ty)?,
            ExprKind::IsNull { operand, negated } => {
                O::Bool((self.eval(env, operand)? == O::Null) != negated)
            }
            ExprKind::InList {
                operand,
                list,
                negated,
            } => {
                let x = self.eval(env, operand)?;
                let mut r = O::Bool(false);
                if x == O::Null {
                    r = O::Null;
                } else {
                    for i in list.range() {
                        let y = self.eval(env, self.s.lists()[i])?;
                        if y == O::Null {
                            r = O::Null;
                        } else if cmp(&x, &y).is_eq() {
                            r = O::Bool(true);
                            break;
                        }
                    }
                }
                if negated {
                    not(r)
                } else {
                    r
                }
            }
            ExprKind::InParam {
                operand,
                array,
                negated,
            } => {
                let x = self.eval(env, operand)?;
                let Res::Param(p) = self.s.exprs()[array as usize].res else {
                    panic!()
                };
                let MArg::A(xs) = &env.args[p as usize] else {
                    panic!()
                };
                let r = if x == O::Null {
                    O::Null
                } else {
                    O::Bool(xs.iter().any(|y| cmp(&x, y).is_eq()))
                };
                if negated {
                    not(r)
                } else {
                    r
                }
            }
            ExprKind::Row(_) => panic!("a row outside a comparison"),
            ExprKind::Len(x) if matches!(self.s.exprs()[x as usize].ty, Ty::Array { .. }) => {
                let Res::Param(p) = self.s.exprs()[x as usize].res else {
                    panic!()
                };
                let MArg::A(xs) = &env.args[p as usize] else {
                    panic!()
                };
                O::Uint(xs.len() as u64)
            }
            ExprKind::Len(x) => match self.eval(env, x)? {
                O::Null => O::Null,
                v => O::Uint(v.bytes().len() as u64),
            },
            ExprKind::Coalesce(list) => {
                for i in list.range() {
                    let v = self.eval(env, self.s.lists()[i])?;
                    if v != O::Null {
                        return Ok(v);
                    }
                }
                O::Null
            }
            ExprKind::Case { arms, otherwise } => {
                let mut i = arms.start as usize;
                while i + 1 < arms.range().end {
                    if self.eval(env, self.s.lists()[i])? == O::Bool(true) {
                        return self.eval(env, self.s.lists()[i + 1]);
                    }
                    i += 2;
                }
                match otherwise {
                    Some(x) => self.eval(env, x)?,
                    None => O::Null,
                }
            }
            ExprKind::Now => O::Time(self.now),
            ExprKind::Caller => O::Text(env.caller.to_string()),
            ExprKind::Exists(sel) => O::Bool(!self.select(env, sel, true)?.1.is_empty()),
        })
    }

    fn reference(&self, env: &Env<'_>, res: Res) -> Result<O, u16> {
        Ok(match res {
            Res::Param(p) => match &env.args[p as usize] {
                MArg::V(v) => v.clone(),
                MArg::A(_) => panic!("an array as a value"),
            },
            Res::Column { source, column } => {
                let (_, row) = env.rows.iter().rev().find(|(s, _)| *s == source).unwrap();
                let t = self.s.sources()[source as usize].table;
                row[self.off(t, column)].clone()
            }
            Res::Let { step, item } => {
                let l = &env.lets[&step];
                let Some(row) = l.rows.first() else {
                    return Err(0);
                };
                row[item as usize].clone()
            }
            Res::Loop { step, item } => {
                let (el, row, _) = &env.loops[&step];
                match item {
                    Some(i) => row.as_ref().unwrap()[i as usize].clone(),
                    None => el.clone().unwrap(),
                }
            }
            Res::Ordinal { step } => O::Uint(env.loops[&step].2),
            Res::None | Res::Rows { .. } => panic!("an unresolved reference"),
        })
    }

    fn binary(
        &self,
        env: &mut Env<'_>,
        op: BinOp,
        left: u32,
        right: u32,
        ty: Type,
    ) -> Result<O, u16> {
        match op {
            BinOp::And | BinOp::Or => {
                let l = self.eval(env, left)?;
                let short = O::Bool(op == BinOp::Or);
                if l == short {
                    return Ok(l);
                }
                let r = self.eval(env, right)?;
                Ok(if r == short {
                    r
                } else if l == O::Null || r == O::Null {
                    O::Null
                } else {
                    r
                })
            }
            BinOp::Add | BinOp::Sub => {
                let (l, r) = (self.eval(env, left)?, self.eval(env, right)?);
                let add = op == BinOp::Add;
                Ok(match (l, r) {
                    (O::Null, _) | (_, O::Null) => O::Null,
                    (O::Uint(x), O::Uint(y)) => {
                        let v = if add {
                            x.checked_add(y)
                        } else {
                            x.checked_sub(y)
                        };
                        O::Uint(v.filter(|&v| v <= umax(ty)).ok_or(0u16)?)
                    }
                    (O::Int(x), O::Int(y)) => O::Int(
                        if add {
                            x.checked_add(y)
                        } else {
                            x.checked_sub(y)
                        }
                        .ok_or(0u16)?,
                    ),
                    (O::Time(x), O::Time(y)) => O::Time(
                        if add {
                            x.checked_add(y)
                        } else {
                            x.checked_sub(y)
                        }
                        .ok_or(0u16)?,
                    ),
                    other => panic!("arithmetic on {other:?}"),
                })
            }
            BinOp::Contains => {
                let term = self.eval(env, right)?;
                if term == O::Null {
                    return Ok(O::Null);
                }
                let Res::Column { source, column } = self.s.exprs()[left as usize].res else {
                    panic!()
                };
                let t = self.s.sources()[source as usize].table;
                let (_, row) = env.rows.iter().rev().find(|(s, _)| *s == source).unwrap();
                let ix = self.s.tables()[t as usize]
                    .indexes
                    .ids()
                    .find(|&i| {
                        let x = self.s.indexes()[i as usize];
                        x.kind == IndexKind::Trigram && x.indexed.column == column
                    })
                    .unwrap();
                let Some(doc) = self.st.docs[ix as usize].get(&self.pk(t, row)) else {
                    return Ok(O::Bool(false));
                };
                // A text holds the term as bytes; a blob's bytes are its
                // upload's, known here by the set its connection gave.
                let truth = match (&doc.set, &row[self.off(t, column)]) {
                    (None, _) => true,
                    (Some(_), O::Text(text)) => {
                        let (h, n) = (text.as_bytes(), term.bytes());
                        n.is_empty() || h.windows(n.len()).any(|w| w == n)
                    }
                    (Some(set), _) => {
                        let want = trigrams(term.bytes()).unwrap();
                        want.iter().all(|x| set.binary_search(x).is_ok())
                    }
                };
                if self.any.get() {
                    env.matched = Some(truth);
                    return Ok(O::Bool(true));
                }
                Ok(O::Bool(truth))
            }
            _ => {
                let (le, re) = (
                    self.s.exprs()[left as usize],
                    self.s.exprs()[right as usize],
                );
                let (ls, rs): (Vec<u32>, Vec<u32>) = match (le.kind, re.kind) {
                    (ExprKind::Row(a), ExprKind::Row(b)) => (
                        a.range().map(|i| self.s.lists()[i]).collect(),
                        b.range().map(|i| self.s.lists()[i]).collect(),
                    ),
                    _ => (vec![left], vec![right]),
                };
                let mut lv = vec![];
                for x in &ls {
                    lv.push(self.eval(env, *x)?);
                }
                let mut rv = vec![];
                for x in &rs {
                    rv.push(self.eval(env, *x)?);
                }
                let mut o = std::cmp::Ordering::Equal;
                for (l, r) in lv.iter().zip(&rv) {
                    if *l == O::Null || *r == O::Null {
                        return Ok(O::Null);
                    }
                    o = cmp(l, r);
                    if o.is_ne() {
                        break;
                    }
                }
                Ok(O::Bool(match op {
                    BinOp::Eq => o.is_eq(),
                    BinOp::Ne => o.is_ne(),
                    BinOp::Lt => o.is_lt(),
                    BinOp::Le => o.is_le(),
                    BinOp::Gt => o.is_gt(),
                    BinOp::Ge => o.is_ge(),
                    _ => unreachable!(),
                }))
            }
        }
    }

    /// Sources an expression reads, subselects' included.
    fn sources_read(&self, id: u32, out: &mut Vec<u32>) {
        let e = self.s.exprs()[id as usize];
        if let Res::Column { source, .. } = e.res {
            out.push(source);
        }
        let list = |r: Run, out: &mut Vec<u32>| {
            for i in r.range() {
                self.sources_read(self.s.lists()[i], out);
            }
        };
        match e.kind {
            ExprKind::Not(x) | ExprKind::Len(x) => self.sources_read(x, out),
            ExprKind::Binary { left, right, .. } => {
                self.sources_read(left, out);
                self.sources_read(right, out);
            }
            ExprKind::IsNull { operand, .. } => self.sources_read(operand, out),
            ExprKind::InList {
                operand, list: l, ..
            } => {
                self.sources_read(operand, out);
                list(l, out);
            }
            ExprKind::InParam { operand, .. } => self.sources_read(operand, out),
            ExprKind::Row(l) | ExprKind::Coalesce(l) => list(l, out),
            ExprKind::Case { arms, otherwise } => {
                list(arms, out);
                if let Some(x) = otherwise {
                    self.sources_read(x, out);
                }
            }
            ExprKind::Exists(sel) => {
                let s = self.s.selects()[sel as usize];
                if let Some(f) = s.bounds.filter {
                    self.sources_read(f, out);
                }
                for src in s.sources.ids() {
                    if let Some(on) = self.s.sources()[src as usize].on {
                        self.sources_read(on, out);
                    }
                }
            }
            _ => {}
        }
    }

    fn flatten(&self, id: u32, out: &mut Vec<u32>) {
        if let ExprKind::Binary {
            op: BinOp::And,
            left,
            right,
        } = self.s.exprs()[id as usize].kind
        {
            self.flatten(left, out);
            self.flatten(right, out);
        } else {
            out.push(id);
        }
    }

    /// Rows of `source`'s table in its path's order, for a trigram
    /// search in document number order.
    fn ordered(&self, source: u32, reverse: bool, by_doc: Option<u32>) -> Rows {
        let src = self.s.sources()[source as usize];
        let t = src.table;
        let mut rows: Vec<(Vec<u8>, Vec<O>)> = self.st.tables[t as usize]
            .values()
            .map(|r| {
                let k = match by_doc {
                    Some(ix) => match self.st.docs[ix as usize].get(&self.pk(t, r)) {
                        Some(d) => d.num.to_be_bytes().to_vec(),
                        None => vec![0xFF; 5],
                    },
                    None => self.path_key(t, src.index, r),
                };
                (k, r.clone())
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        if reverse {
            rows.reverse();
        }
        rows.into_iter().map(|(_, r)| r).collect()
    }

    /// A select's item rows (a `count`'s one row); `first` stops at the
    /// first row.
    fn select(&self, env: &mut Env<'_>, sel: u32, first: bool) -> Result<(Vec<Type>, Rows), u16> {
        let sp = self.s.selects()[sel as usize];
        let types: Vec<Type> = sp
            .items
            .ids()
            .map(|i| scalar(self.s.exprs()[self.s.items()[i as usize].expr as usize].ty))
            .collect();
        let mut conj = vec![];
        if let Some(f) = sp.bounds.filter {
            self.flatten(f, &mut conj);
        }
        for src in sp.sources.ids().skip(1) {
            if let Some(on) = self.s.sources()[src as usize].on {
                self.flatten(on, &mut conj);
            }
        }
        let n = sp.sources.len as usize;
        let mut levels: Vec<Vec<u32>> = vec![vec![]; n];
        let mut guards = vec![];
        for c in conj {
            let mut read = vec![];
            self.sources_read(c, &mut read);
            let lvl = read
                .iter()
                .filter(|s| sp.sources.ids().any(|x| x == **s))
                .map(|s| (s - sp.sources.start) as usize)
                .max();
            match lvl {
                Some(l) => levels[l].push(c),
                None => guards.push(c),
            }
        }
        let mut out = vec![];
        let mut count = 0u64;
        let mut open = true;
        for g in guards {
            if self.eval(env, g)? != O::Bool(true) {
                open = false;
                break;
            }
        }
        if open {
            self.join(env, &sp, &levels, 0, first, &mut out, &mut count)?;
        }
        if sp.count {
            return Ok((vec![Type::U32], vec![vec![O::Uint(count)]]));
        }
        Ok((types, out))
    }

    #[allow(clippy::too_many_arguments)]
    fn join(
        &self,
        env: &mut Env<'_>,
        sp: &td_db_client::schema::Select,
        levels: &[Vec<u32>],
        level: usize,
        first: bool,
        out: &mut Rows,
        count: &mut u64,
    ) -> Result<bool, u16> {
        let source = sp.sources.start + level as u32;
        let src = self.s.sources()[source as usize];
        let (limit, reverse) = if level == 0 {
            let limit = if self.any.get() { 0 } else { sp.bounds.limit };
            (limit, sp.bounds.order == Order::KeyDesc)
        } else {
            (src.limit, false)
        };
        let by_doc = levels[level].iter().find_map(|&c| {
            let e = self.s.exprs()[c as usize];
            match e.kind {
                ExprKind::Binary {
                    op: BinOp::Contains,
                    left,
                    ..
                } => {
                    let Res::Column { column, .. } = self.s.exprs()[left as usize].res else {
                        return None;
                    };
                    self.s.tables()[src.table as usize]
                        .indexes
                        .ids()
                        .find(|&i| {
                            let x = self.s.indexes()[i as usize];
                            x.kind == IndexKind::Trigram && x.indexed.column == column
                        })
                }
                _ => None,
            }
        });
        let mut yielded = 0u32;
        for row in self.ordered(source, reverse, by_doc) {
            if limit > 0 && yielded >= limit {
                break;
            }
            env.rows.push((source, row));
            let mut ok = true;
            for &c in &levels[level] {
                match self.eval(env, c) {
                    Ok(O::Bool(true)) => {}
                    Ok(_) => {
                        ok = false;
                        break;
                    }
                    Err(e) => {
                        env.rows.pop();
                        return Err(e);
                    }
                }
            }
            let r = if ok {
                yielded += 1;
                if level + 1 < levels.len() {
                    self.join(env, sp, levels, level + 1, first, out, count)
                } else {
                    *count += 1;
                    if first {
                        out.push(vec![]);
                        Ok(true)
                    } else if sp.count {
                        Ok(false)
                    } else {
                        let mut items = vec![];
                        let mut err = None;
                        for i in sp.items.ids() {
                            match self.eval(env, self.s.items()[i as usize].expr) {
                                Ok(v) => items.push(v),
                                Err(e) => {
                                    err = Some(e);
                                    break;
                                }
                            }
                        }
                        match err {
                            Some(e) => Err(e),
                            None => {
                                if self.any.get() {
                                    items.push(O::Bool(env.matched.unwrap_or(false)));
                                }
                                out.push(items);
                                Ok(false)
                            }
                        }
                    }
                }
            } else {
                Ok(false)
            };
            env.rows.pop();
            if r? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // Queries.

    /// A query's rows, encoded as the executor sends them.
    pub fn query(&self, stmt: u16, args: &[MArg], caller: &str) -> Vec<Vec<u8>> {
        let st = self.s.statements()[stmt as usize];
        let Body::Query(sel) = st.body else { panic!() };
        let mut env = Env {
            args,
            caller,
            ..Env::default()
        };
        let (types, rows) = self.select(&mut env, sel, false).expect("a query aborts");
        if self.s.selects()[sel as usize].count {
            let Some(O::Uint(n)) = rows[0].first() else {
                panic!()
            };
            return vec![(*n as u32).to_le_bytes().to_vec()];
        }
        rows.iter().map(|r| encode_row(&types, r)).collect()
    }

    /// A `contains` query's candidates as a search may give them: every
    /// row its scope and other conditions admit, in document number
    /// order, no `limit`, each with whether it truly holds the term (a
    /// text the bytes, a blob its set, an overflow row always).
    pub fn search(&self, stmt: u16, args: &[MArg], caller: &str) -> Vec<(Vec<u8>, bool)> {
        let st = self.s.statements()[stmt as usize];
        let Body::Query(sel) = st.body else { panic!() };
        let mut env = Env {
            args,
            caller,
            ..Env::default()
        };
        self.any.set(true);
        let r = self.select(&mut env, sel, false);
        self.any.set(false);
        let (types, rows) = r.expect("a query aborts");
        rows.into_iter()
            .map(|mut r| {
                let Some(O::Bool(m)) = r.pop() else { panic!() };
                (encode_row(&types, &r), m)
            })
            .collect()
    }

    /// A merge starts a slice of index `ii`: the oldest pending rows,
    /// at most 64, of the first scope in key order.
    pub fn merge_start(&mut self, ii: usize) {
        let mut pending: Vec<(Vec<u8>, u32, Option<Vec<u32>>)> = self.st.docs[ii]
            .values()
            .filter(|d| !d.merged)
            .map(|d| (d.scope.clone(), d.num, d.set.clone()))
            .collect();
        pending.sort();
        let Some(first) = pending.first().map(|p| p.0.clone()) else {
            return;
        };
        let slice: Vec<u32> = pending
            .into_iter()
            .filter(|p| p.0 == first)
            .take(64)
            .map(|(scope, num, set)| {
                self.st.ever[ii].insert(num, (scope, set));
                num
            })
            .collect();
        self.st.slice[ii] = Some(slice);
    }

    /// The slice under way is merged: its rows still live leave pending.
    pub fn merge_end(&mut self, ii: usize) {
        let Some(slice) = self.st.slice[ii].take() else {
            return;
        };
        for d in self.st.docs[ii].values_mut() {
            if slice.contains(&d.num) {
                d.merged = true;
            }
        }
    }

    /// Index `ii`'s rows pending.
    pub fn pending(&self, ii: usize) -> u32 {
        self.st.docs[ii].values().filter(|d| !d.merged).count() as u32
    }

    // Commands.

    /// Run a transaction's calls; on an abort the state is as before.
    pub fn transaction(
        &mut self,
        calls: &[(u16, Vec<MArg>)],
        caller: &str,
    ) -> Result<Vec<u8>, Abort> {
        let saved = self.st.clone();
        let r = self.calls(calls, caller);
        if r.is_err() {
            self.st = saved;
        }
        r
    }

    fn calls(&mut self, calls: &[(u16, Vec<MArg>)], caller: &str) -> Result<Vec<u8>, Abort> {
        let mut out = vec![];
        for (i, (stmt, args)) in calls.iter().enumerate() {
            let st = self.s.statements()[*stmt as usize];
            let Body::Command(run) = st.body else {
                panic!()
            };
            let mut env = Env {
                args,
                caller,
                ..Env::default()
            };
            self.block(&mut env, run, &mut out)
                .map_err(|c| Abort::Call(i as u16, c))?;
        }
        if !self.foreign_keys_hold() {
            return Err(Abort::End(0));
        }
        Ok(out)
    }

    fn block(&mut self, env: &mut Env<'_>, run: Run, out: &mut Vec<u8>) -> Result<(), u16> {
        let mut i = run.start;
        while i < run.start + run.len {
            let step = self.s.steps()[i as usize];
            self.step(env, i, out)?;
            i = step.end;
        }
        Ok(())
    }

    fn step(&mut self, env: &mut Env<'_>, id: u32, out: &mut Vec<u8>) -> Result<(), u16> {
        let step = self.s.steps()[id as usize];
        match step.kind {
            StepKind::Require {
                one,
                source,
                filter,
                code,
                ..
            } => {
                let found = !self
                    .matching(env, source, filter, Order::None, 1)?
                    .is_empty();
                if found != one {
                    return Err(self.s.aborts()[code as usize].code);
                }
            }
            StepKind::Let {
                select: Some(sel), ..
            } => {
                let (types, rows) = self.select(env, sel, false)?;
                let count = self.s.selects()[sel as usize].count;
                env.lets.insert(id, Let { types, count, rows });
            }
            StepKind::Let { select: None, .. } => {
                let (types, rows) = self.write(env, id + 1)?;
                env.lets.insert(
                    id,
                    Let {
                        types,
                        count: false,
                        rows,
                    },
                );
            }
            StepKind::For { over, .. } => {
                let body = Run {
                    start: id + 1,
                    len: step.end - id - 1,
                };
                let items: Vec<(Option<O>, Option<Vec<O>>)> = match over {
                    Over::Param(p) => match &env.args[p as usize] {
                        MArg::A(xs) => xs.iter().map(|x| (Some(x.clone()), None)).collect(),
                        MArg::V(_) => panic!(),
                    },
                    Over::Let(l) => env.lets[&l]
                        .rows
                        .iter()
                        .map(|r| (None, Some(r.clone())))
                        .collect(),
                    Over::Unresolved => panic!(),
                };
                for (n, (el, row)) in items.into_iter().enumerate() {
                    env.loops.insert(id, (el, row, n as u64));
                    self.block(env, body, out)?;
                }
            }
            StepKind::Insert { .. } | StepKind::Update { .. } | StepKind::Delete { .. } => {
                self.write(env, id)?;
            }
            StepKind::Return { items, rows: false } => {
                let mut types = vec![];
                let mut vals = vec![];
                for i in items.ids() {
                    let e = self.s.items()[i as usize].expr;
                    types.push(scalar(self.s.exprs()[e as usize].ty));
                    vals.push(self.eval(env, e)?);
                }
                out.extend(encode_row(&types, &vals));
            }
            StepKind::Return { items, rows: true } => {
                let e = self.s.items()[items.start as usize].expr;
                let Res::Rows { step } = self.s.exprs()[e as usize].res else {
                    panic!()
                };
                let l = &env.lets[&step];
                out.extend((l.rows.len() as u32).to_le_bytes());
                for r in &l.rows {
                    if l.count {
                        let O::Uint(n) = r[0] else { panic!() };
                        out.extend((n as u32).to_le_bytes());
                    } else {
                        out.extend(encode_row(&l.types, r));
                    }
                }
            }
        }
        Ok(())
    }

    /// `source`'s rows meeting `filter`, in path order, at most `limit`.
    fn matching(
        &self,
        env: &mut Env<'_>,
        source: u32,
        filter: Option<u32>,
        order: Order,
        limit: u32,
    ) -> Result<Rows, u16> {
        let mut conj = vec![];
        if let Some(f) = filter {
            self.flatten(f, &mut conj);
        }
        let mut out = vec![];
        for row in self.ordered(source, order == Order::KeyDesc, None) {
            if limit > 0 && out.len() as u32 >= limit {
                break;
            }
            env.rows.push((source, row));
            let mut ok = true;
            for &c in &conj {
                match self.eval(env, c) {
                    Ok(O::Bool(true)) => {}
                    Ok(_) => {
                        ok = false;
                        break;
                    }
                    Err(e) => {
                        env.rows.pop();
                        return Err(e);
                    }
                }
            }
            let (_, row) = env.rows.pop().unwrap();
            if ok {
                out.push(row);
            }
        }
        Ok(out)
    }

    fn returning(
        &self,
        env: &mut Env<'_>,
        source: u32,
        run: Run,
        row: Vec<O>,
    ) -> Result<Vec<O>, u16> {
        env.rows.push((source, row));
        let mut vals = vec![];
        for i in run.ids() {
            match self.eval(env, self.s.items()[i as usize].expr) {
                Ok(v) => vals.push(v),
                Err(e) => {
                    env.rows.pop();
                    return Err(e);
                }
            }
        }
        env.rows.pop();
        Ok(vals)
    }

    /// Run the write at step `id`: its returned rows and their types.
    fn write(&mut self, env: &mut Env<'_>, id: u32) -> Result<(Vec<Type>, Rows), u16> {
        let step = self.s.steps()[id as usize];
        let ret_types = |run: Run| -> Vec<Type> {
            run.ids()
                .map(|i| scalar(self.s.exprs()[self.s.items()[i as usize].expr as usize].ty))
                .collect()
        };
        let mut rows = vec![];
        match step.kind {
            StepKind::Insert {
                source,
                values,
                conflict,
                returning,
            } => {
                let t = self.s.sources()[source as usize].table;
                let table = self.s.tables()[t as usize];
                let mut row: Vec<O> = table
                    .columns
                    .ids()
                    .map(|c| match self.col(c).default {
                        Some(d) => self.eval(&mut Env::default(), d).unwrap(),
                        None => O::Null,
                    })
                    .collect();
                let mut vals = vec![];
                for i in values.ids() {
                    let a = self.s.assigns()[i as usize];
                    vals.push((self.off(t, a.column), self.eval(env, a.value)?));
                }
                for (o, v) in vals {
                    row[o] = v;
                }
                let pk = self.pk(t, &row);
                let stored = self.st.tables[t as usize].get(&pk).cloned();
                let written = match (stored, conflict) {
                    (None, _) => {
                        self.insert_row(t, row)?;
                        Some(self.st.tables[t as usize][&pk].clone())
                    }
                    (Some(_), Conflict::Abort) => return Err(0),
                    (Some(_), Conflict::Ignore) => None,
                    (Some(old), Conflict::Update(set)) => {
                        Some(self.update(env, t, source, set, old)?)
                    }
                };
                if let Some(w) = written {
                    rows.push(self.returning(env, source, returning, w)?);
                }
                Ok((ret_types(returning), rows))
            }
            StepKind::Update {
                source,
                set,
                bounds,
                returning,
            } => {
                let t = self.s.sources()[source as usize].table;
                for old in self.matching(env, source, bounds.filter, bounds.order, bounds.limit)? {
                    let new = self.update(env, t, source, set, old)?;
                    rows.push(self.returning(env, source, returning, new)?);
                }
                Ok((ret_types(returning), rows))
            }
            StepKind::Delete {
                source,
                bounds,
                returning,
            } => {
                let t = self.s.sources()[source as usize].table;
                for old in self.matching(env, source, bounds.filter, bounds.order, bounds.limit)? {
                    let pk = self.pk(t, &old);
                    self.delete_row(t, &pk, 0)?;
                    rows.push(self.returning(env, source, returning, old)?);
                }
                Ok((ret_types(returning), rows))
            }
            _ => panic!("not a write"),
        }
    }

    /// `set` on `old`, every value read from it.
    fn update(
        &mut self,
        env: &mut Env<'_>,
        t: u32,
        source: u32,
        set: Run,
        old: Vec<O>,
    ) -> Result<Vec<O>, u16> {
        env.rows.push((source, old.clone()));
        let mut vals = vec![];
        for i in set.ids() {
            let a = self.s.assigns()[i as usize];
            match self.eval(env, a.value) {
                Ok(v) => vals.push((a.column, v)),
                Err(e) => {
                    env.rows.pop();
                    return Err(e);
                }
            }
        }
        env.rows.pop();
        let mut new = old.clone();
        let mut changed = 0u64;
        for (c, v) in vals {
            let o = self.off(t, c);
            new[o] = v;
            changed |= 1 << o;
        }
        self.update_row(t, &old, new.clone(), changed)?;
        Ok(new)
    }

    fn checks(&self, t: u32, row: &[O]) -> Result<(), u16> {
        let table = self.s.tables()[t as usize];
        for c in table.checks.ids() {
            if self.row_pred(t, self.s.checks()[c as usize].expr, row)? == O::Bool(false) {
                return Err(0);
            }
        }
        Ok(())
    }

    fn in_index(&self, t: u32, i: u32, row: &[O]) -> bool {
        match self.s.indexes()[i as usize].filter {
            Some(f) => self.row_pred(t, f, row) == Ok(O::Bool(true)),
            None => true,
        }
    }

    fn unique(&self, t: u32, row: &[O]) -> Result<(), u16> {
        let pk = self.pk(t, row);
        for i in self.s.tables()[t as usize].indexes.ids() {
            if self.s.indexes()[i as usize].kind != IndexKind::Unique || !self.in_index(t, i, row) {
                continue;
            }
            let (parts, _) = self.index_cols(i);
            if parts.iter().any(|(c, _)| row[self.off(t, *c)] == O::Null) {
                continue;
            }
            let mine = self.encode(t, &parts, row);
            for (k, other) in &self.st.tables[t as usize] {
                if *k != pk && self.in_index(t, i, other) && self.encode(t, &parts, other) == mine {
                    return Err(0);
                }
            }
        }
        Ok(())
    }

    /// A trigram index's scope key of `row`.
    fn scope(&self, t: u32, i: u32, row: &[O]) -> Vec<u8> {
        let (parts, _) = self.index_cols(i);
        self.encode(t, &parts, row)
    }

    fn doc_set(&self, v: &O) -> Option<Vec<u32>> {
        match v {
            O::Text(s) => trigrams(s.as_bytes()),
            O::Blob(id) => self.blob_sets.get(id).cloned().flatten(),
            _ => panic!(),
        }
    }

    fn index_doc(&mut self, t: u32, row: &[O]) {
        let pk = self.pk(t, row);
        for i in self.s.tables()[t as usize].indexes.ids() {
            let ix = self.s.indexes()[i as usize];
            if ix.kind != IndexKind::Trigram {
                continue;
            }
            let v = &row[self.off(t, ix.indexed.column)];
            if *v == O::Null {
                continue;
            }
            let num = self.st.counters[i as usize];
            self.st.counters[i as usize] += 1;
            let set = self.doc_set(v);
            let scope = self.scope(t, i, row);
            self.st.docs[i as usize].insert(
                pk.clone(),
                Doc {
                    num,
                    scope,
                    set,
                    merged: false,
                },
            );
        }
    }

    fn insert_row(&mut self, t: u32, row: Vec<O>) -> Result<(), u16> {
        self.checks(t, &row)?;
        self.unique(t, &row)?;
        let pk = self.pk(t, &row);
        self.index_doc(t, &row);
        self.st.fmt[t as usize].insert(pk.clone(), self.formats[t as usize]);
        self.st.tables[t as usize].insert(pk, row);
        Ok(())
    }

    fn update_row(&mut self, t: u32, old: &[O], new: Vec<O>, changed: u64) -> Result<(), u16> {
        self.checks(t, &new)?;
        self.unique(t, &new)?;
        let pk = self.pk(t, &new);
        // A trigram index whose columns changed indexes the row anew.
        for i in self.s.tables()[t as usize].indexes.ids() {
            let ix = self.s.indexes()[i as usize];
            if ix.kind != IndexKind::Trigram {
                continue;
            }
            let mut depends = 1u64 << self.off(t, ix.indexed.column);
            for p in ix.parts.ids() {
                depends |= 1 << self.off(t, self.s.parts()[p as usize].column);
            }
            if depends & changed == 0 {
                continue;
            }
            // A blob's set comes only with its upload: the checker keeps
            // a blob's scope to primary key columns, so a row is indexed
            // anew only when its blob is assigned (DESIGN.md §14).
            let blob = 1u64 << self.off(t, ix.indexed.column);
            if self.s.columns()[ix.indexed.column as usize].ty == Type::Blob {
                assert_ne!(blob & changed, 0, "a blob indexed anew without its upload");
            }
            self.st.docs[i as usize].remove(&pk);
            let v = new[self.off(t, ix.indexed.column)].clone();
            if v != O::Null {
                let num = self.st.counters[i as usize];
                self.st.counters[i as usize] += 1;
                let set = self.doc_set(&v);
                let scope = self.scope(t, i, &new);
                self.st.docs[i as usize].insert(
                    pk.clone(),
                    Doc {
                        num,
                        scope,
                        set,
                        merged: false,
                    },
                );
            }
        }
        let _ = old;
        self.st.fmt[t as usize].insert(pk.clone(), self.formats[t as usize]);
        self.st.tables[t as usize].insert(pk, new);
        Ok(())
    }

    fn delete_row(&mut self, t: u32, pk: &[u8], depth: u32) -> Result<(), u16> {
        assert!(depth <= 4);
        let Some(row) = self.st.tables[t as usize].remove(pk) else {
            return Ok(());
        };
        self.st.fmt[t as usize].remove(pk);
        for i in self.s.tables()[t as usize].indexes.ids() {
            self.st.docs[i as usize].remove(pk);
        }
        for f in 0..self.s.foreign_keys().len() {
            let fk = self.s.foreign_keys()[f];
            if fk.table != t || fk.cascade == 0 {
                continue;
            }
            let child = self
                .s
                .tables()
                .iter()
                .position(|x| x.foreign.ids().any(|g| g as usize == f))
                .unwrap() as u32;
            let parent_vals: Vec<O> = self
                .pk_cols(t)
                .iter()
                .map(|(c, _)| row[self.off(t, *c)].clone())
                .collect();
            let cols: Vec<u32> = fk
                .columns
                .ids()
                .map(|p| self.s.parts()[p as usize].column)
                .collect();
            let children: Vec<Vec<u8>> = self.st.tables[child as usize]
                .iter()
                .filter(|(_, r)| {
                    cols.iter()
                        .zip(&parent_vals)
                        .all(|(c, v)| r[self.off(child, *c)] == *v)
                })
                .map(|(k, _)| k.clone())
                .collect();
            if children.len() > fk.cascade as usize {
                return Err(0);
            }
            for k in children {
                self.delete_row(child, &k, depth + 1)?;
            }
        }
        Ok(())
    }

    fn foreign_keys_hold(&self) -> bool {
        for (ti, t) in self.s.tables().iter().enumerate() {
            let ti = ti as u32;
            for f in t.foreign.ids() {
                let fk = self.s.foreign_keys()[f as usize];
                let cols: Vec<u32> = fk
                    .columns
                    .ids()
                    .map(|p| self.s.parts()[p as usize].column)
                    .collect();
                let pcols: Vec<Column> = self.pk_cols(fk.table).iter().map(|(_, c)| *c).collect();
                for r in self.st.tables[ti as usize].values() {
                    let vals: Vec<&O> = cols.iter().map(|c| &r[self.off(ti, *c)]).collect();
                    if vals.iter().any(|v| **v == O::Null) {
                        continue;
                    }
                    let vv: Vec<Value<'_>> = vals.iter().map(|v| v.value()).collect();
                    let mut out = vec![0u8; key::KEY_MAX];
                    let n = key::encode(&pcols, &vv, &mut out).unwrap();
                    if !self.st.tables[fk.table as usize].contains_key(&out[..n]) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// The reference after a migration to `s2`, whose catalog gives
    /// each table's format and each column's: rows carried, an added
    /// column reading its default (null for none) in rows written
    /// before it; trigram documents carried by index. `tables`,
    /// `indexes` and `columns` map the new schema's to the old's, or
    /// `u32::MAX` for new ones.
    pub fn carry<'b>(
        &self,
        s2: &'b Schema<'b>,
        formats: &[u16],
        since: &[u16],
        tables: &[u32],
        indexes: &[u32],
        columns: &[u32],
    ) -> Model<'b> {
        let mut m = Model::new(s2, self.now);
        m.formats = formats.to_vec();
        m.since = since.to_vec();
        m.blob_sets = self.blob_sets.clone();
        for (ti, t) in s2.tables().iter().enumerate() {
            let o = tables[ti];
            if o == u32::MAX {
                continue;
            }
            let ot = self.s.tables()[o as usize];
            for (pk, row) in &self.st.tables[o as usize] {
                let new_row: Vec<O> = t
                    .columns
                    .ids()
                    .map(|c| match columns[c as usize] {
                        u32::MAX => match m.col(c).default {
                            Some(d) => m.eval(&mut Env::default(), d).unwrap(),
                            None => O::Null,
                        },
                        oc => row[(oc - ot.columns.start) as usize].clone(),
                    })
                    .collect();
                m.st.tables[ti].insert(pk.clone(), new_row);
            }
            m.st.fmt[ti] = self.st.fmt[o as usize].clone();
        }
        for (ii, &o) in indexes.iter().enumerate() {
            if o == u32::MAX {
                continue;
            }
            let o = o as usize;
            m.st.docs[ii] = self.st.docs[o].clone();
            m.st.counters[ii] = self.st.counters[o];
            m.st.ever[ii] = self.st.ever[o].clone();
            m.st.slice[ii] = self.st.slice[o].clone();
        }
        m
    }

    /// Trigram index `ii` as a build left it: each row's document
    /// pending under the number the store gave it, `nums` by primary
    /// key, and `next` the counter's next.
    pub fn adopt(&mut self, ii: usize, nums: &BTreeMap<Vec<u8>, u32>, next: u32) {
        let t = (0..self.s.tables().len())
            .find(|&t| self.s.tables()[t].indexes.ids().any(|i| i as usize == ii))
            .unwrap() as u32;
        let ix = self.s.indexes()[ii];
        let mut docs = BTreeMap::new();
        for (pk, row) in &self.st.tables[t as usize] {
            let v = &row[self.off(t, ix.indexed.column)];
            if *v == O::Null {
                continue;
            }
            let doc = Doc {
                num: nums[pk],
                scope: self.scope(t, ii as u32, row),
                set: self.doc_set(v),
                merged: false,
            };
            docs.insert(pk.clone(), doc);
        }
        assert_eq!(docs.len(), nums.len(), "a document per row");
        self.st.docs[ii] = docs;
        self.st.counters[ii] = next;
    }

    // The store as the executor must have written it.

    /// Every tree's rows, by the catalog's tree ids.
    pub fn trees(
        &self,
        tables: &[u32],
        indexes: &[u32],
    ) -> BTreeMap<u32, BTreeMap<Vec<u8>, Vec<u8>>> {
        let mut out = BTreeMap::new();
        for (ti, t) in self.s.tables().iter().enumerate() {
            let ti = ti as u32;
            let key: Vec<u32> = self.pk_cols(ti).iter().map(|(c, _)| *c).collect();
            let fields: Vec<(u32, Field<'_>)> = t
                .columns
                .ids()
                .filter(|c| !key.contains(c))
                .map(|c| {
                    let col = self.col(c);
                    (
                        c,
                        Field::new(Column {
                            ty: col.ty,
                            nullable: col.nullable,
                            descending: false,
                        }),
                    )
                })
                .collect();
            let mut rows = BTreeMap::new();
            for (k, r) in &self.st.tables[ti as usize] {
                // A row of an older format stores the fields it had.
                let f = self.st.fmt[ti as usize].get(k).copied().unwrap_or(0);
                let held: Vec<&(u32, Field<'_>)> = fields
                    .iter()
                    .filter(|(c, _)| self.since[*c as usize] <= f)
                    .collect();
                let fs: Vec<Field<'_>> = held.iter().map(|(_, x)| *x).collect();
                let schema = RowSchema::new(f, &fs).unwrap();
                let vals: Vec<Value<'_>> = held
                    .iter()
                    .map(|(c, _)| r[self.off(ti, *c)].value())
                    .collect();
                let mut buf = vec![0u8; 1 << 16];
                let n = schema.encode(&vals, &mut buf).unwrap();
                rows.insert(k.clone(), buf[..n].to_vec());
            }
            out.insert(tables[ti as usize], rows);
        }
        for (ii, ix) in self.s.indexes().iter().enumerate() {
            let i = ii as u32;
            let t = self.table_of(i);
            let base = indexes[ii];
            let (parts, suffix) = self.index_cols(i);
            if ix.kind == IndexKind::Trigram {
                let mut map = BTreeMap::new();
                let mut back = BTreeMap::new();
                let mut pending = BTreeMap::new();
                if self.st.counters[ii] > 0 {
                    let mut c = self.st.counters[ii].to_be_bytes().to_vec();
                    c.extend(self.pending(ii).to_be_bytes());
                    back.insert(vec![], c);
                }
                for (pk, doc) in &self.st.docs[ii] {
                    let row = &self.st.tables[t as usize][pk];
                    let mut k = self.encode(t, &parts, row);
                    k.extend(doc.num.to_be_bytes());
                    map.insert(k.clone(), pk.clone());
                    // The number and the lists a merge puts it in.
                    let lists = doc.set.as_ref().map_or(1, |s| s.len() as u32);
                    let mut v = doc.num.to_be_bytes().to_vec();
                    v.extend(lists.to_be_bytes());
                    back.insert(pk.clone(), v);
                    if doc.merged {
                        continue;
                    }
                    match &doc.set {
                        None => {
                            let mut p = k.clone();
                            p.push(0xFF);
                            pending.insert(p, vec![]);
                        }
                        Some(set) => {
                            let chunks: Vec<&[u32]> = if set.is_empty() {
                                vec![&[]]
                            } else {
                                set.chunks(960).collect()
                            };
                            for (n, c) in chunks.iter().enumerate() {
                                let mut p = k.clone();
                                p.push(n as u8);
                                pending.insert(p, c.iter().flat_map(|x| x.to_be_bytes()).collect());
                            }
                        }
                    }
                }
                out.insert(base, map);
                out.insert(base + 1, back);
                // Postings and counts are held to their sets apart.
                out.insert(base + 2, pending);
                continue;
            }
            let mut entries = BTreeMap::new();
            for row in self.st.tables[t as usize].values() {
                if !self.in_index(t, i, row) {
                    continue;
                }
                let null = parts.iter().any(|(c, _)| row[self.off(t, *c)] == O::Null);
                if ix.kind == IndexKind::Unique && !null {
                    entries.insert(self.encode(t, &parts, row), self.encode(t, &suffix, row));
                } else {
                    let mut all = parts.clone();
                    all.extend(suffix.iter().copied());
                    entries.insert(self.encode(t, &all, row), vec![]);
                }
            }
            out.insert(base, entries);
        }
        out
    }
}
