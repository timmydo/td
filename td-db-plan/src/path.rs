//! Access paths (DESIGN.md §13, rules 1 to 6): each conjunct of a
//! `where` or `on` filters the innermost lookup of its select it reads;
//! a lookup's conjuncts fix a prefix of its path by equality, then a
//! range on the next columns, and the rest are residual filters.

use super::expr::Deps;
use super::*;
use td_db_client::schema::{IndexKind, Order, Res, Source, Table, Ty};
use td_db_types::KEY_COLUMNS;

/// A select's or a single lookup's own bounds.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Clauses {
    pub filter: Option<u32>,
    pub order: Order,
    pub limit: u32,
    pub scan: u32,
}

/// A planned chain of lookups.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Chain {
    pub base: u8,
    pub guard: Run,
    /// Rows the innermost lookup yields per execution, all lookups
    /// multiplied.
    pub rows: u64,
    pub bounds: Bounds,
}

/// A column of a path.
#[derive(Clone, Copy, Debug, Default)]
struct PathColumn {
    column: u32,
    desc: bool,
    nullable: bool,
    width: u64,
}

/// One side of a range found among the conjuncts.
#[derive(Clone, Copy, Debug)]
struct Side {
    conj: usize,
    /// The values, consecutive path columns from the prefix's end.
    values: Run,
    /// A single value rather than a row's list.
    single: Option<u32>,
    inclusive: bool,
}

/// A conjunct read as a range: the logical side (true: lower),
/// whether inclusive, and the values: a row's list, or a single value.
type RangeOf = Option<(bool, bool, Run, Option<u32>)>;

/// What fixes a path column.
#[derive(Clone, Copy, Debug)]
enum Fix {
    One(u32),
    List(Run),
    Array(u16),
}

impl Planner<'_, '_> {
    fn source_node(&self, id: u32) -> Result<Source, Error> {
        self.s
            .sources()
            .get(id as usize)
            .copied()
            .ok_or(self.bad(0))
    }

    fn table_node(&self, id: u32) -> Result<Table, Error> {
        self.s.tables().get(id as usize).copied().ok_or(self.bad(0))
    }

    fn conj(&self, i: usize) -> Result<Conj, Error> {
        self.x.conj.get(i).copied().ok_or(self.bad(0))
    }

    /// Push the top-level `and` conjuncts of `id`.
    fn flatten(&mut self, id: u32) -> Result<(), Error> {
        let e = self.expr(id)?;
        if let ExprKind::Binary {
            op: BinOp::And,
            left,
            right,
        } = e.kind
        {
            self.flatten(left)?;
            return self.flatten(right);
        }
        put(
            &mut self.x.conj,
            Conj {
                expr: id,
                reg: GUARD,
                used: false,
            },
        )?;
        Ok(())
    }

    /// Plan a select at the next registers; stores its [`SelectPlan`].
    pub(super) fn select(&mut self, sel: u32, mode: Mode) -> Result<(), Error> {
        let s = self.select_node(sel)?;
        let clauses = Clauses {
            filter: s.bounds.filter,
            order: s.bounds.order,
            limit: s.bounds.limit,
            scan: s.bounds.scan,
        };
        let chain = self.chain(s.sources, clauses, mode, s.at)?;
        let r = (|| {
            let visits = self.items(s.items)?;
            let mut width = if s.count { 4 } else { 0 };
            for i in s.items.ids() {
                let item = self
                    .s
                    .items()
                    .get(i as usize)
                    .copied()
                    .ok_or(self.bad(s.at))?;
                width += self.item_width(item.expr)?;
            }
            width += u64::from(s.items.len).div_ceil(8);
            let rows = match (mode, s.count) {
                (Mode::First, _) | (_, true) => 1,
                (Mode::Rows, false) => chain.rows,
            };
            let mut bounds = chain.bounds;
            bounds.visits = bounds
                .visits
                .saturating_add(chain.rows.saturating_mul(visits));
            bounds.result_rows = rows;
            bounds.result_bytes = rows.saturating_mul(width);
            Ok(SelectPlan {
                planned: true,
                mode,
                sources: s.sources,
                guard: chain.guard,
                count: s.count,
                items: s.items,
                width,
                bounds,
            })
        })();
        self.pop_regs(chain.base);
        let plan = r?;
        // Its later sources, its items and their `exists` run under
        // each row of a source.
        let end = u8::try_from(self.places).unwrap_or(NO_PLACE);
        for id in s.sources.ids() {
            if let Some(l) = self.p.lookups.get_mut(id as usize) {
                l.under.1 = end;
            }
        }
        set(&mut self.p.selects, sel, plan)?;
        Ok(())
    }

    /// Plan the lookups of `sources` as nested loops, leaving them bound
    /// to registers for the caller's items; it pops them.
    pub(super) fn chain(
        &mut self,
        sources: Run,
        clauses: Clauses,
        mode: Mode,
        at: u32,
    ) -> Result<Chain, Error> {
        let base = self.push_regs(sources, at)?;
        let mark = self.x.conj.len();
        let r = self.chain_at(sources, clauses, mode, base, mark);
        self.x.conj.truncate(mark);
        if r.is_err() {
            self.pop_regs(base);
        }
        r
    }

    /// A `contains` term that cannot be read before its search, as it
    /// is: one reading a column or holding an `exists`.
    fn term_error(&self, term: u32) -> Result<Error, Error> {
        Ok(self.err(
            ErrorKind::Contains,
            self.expr(term)?.at,
            "a `contains` term reads no column and holds no `exists`",
        ))
    }

    fn chain_at(
        &mut self,
        sources: Run,
        clauses: Clauses,
        mode: Mode,
        base: u8,
        mark: usize,
    ) -> Result<Chain, Error> {
        if let Some(f) = clauses.filter {
            self.flatten(f)?;
        }
        for id in sources.ids().skip(1) {
            if let Some(on) = self.source_node(id)?.on {
                self.flatten(on)?;
            }
        }
        let end = self.x.conj.len();
        for i in mark..end {
            let c = self.conj(i)?;
            let d = self.deps(c.expr)?;
            let reg = match d.max {
                Some(r) if r >= base => r,
                _ => GUARD,
            };
            if d.contains && reg != base {
                // The first source's column searched by a join's term.
                if let ExprKind::Binary {
                    op: BinOp::Contains,
                    left,
                    right,
                } = self.expr(c.expr)?.kind
                {
                    if self.deps(left)?.max == Some(base) {
                        return Err(self.term_error(right)?);
                    }
                }
                return Err(self.err(
                    ErrorKind::Contains,
                    self.expr(c.expr)?.at,
                    "`contains` searches the first source of a query, not a join's",
                ));
            }
            if let Some(slot) = self.x.conj.get_mut(i) {
                slot.reg = reg;
            }
        }
        // Guards: conditions on no source of this select, run once
        // before its lookups and planned so, their `exists` taking
        // places before the sources' and outside the rows they range.
        let mut guard_visits = 0u64;
        for i in mark..end {
            let c = self.conj(i)?;
            if c.reg == GUARD {
                self.prepare(c.expr)?;
            }
        }
        let gstart = u32::try_from(self.p.conds.len()).map_err(|_| self.bad(0))?;
        for i in mark..end {
            let c = self.conj(i)?;
            if c.reg == GUARD {
                let prog = self.compile(c.expr)?;
                guard_visits = guard_visits.saturating_add(self.program_visits(prog));
                put(&mut self.p.conds, prog)?;
            }
        }
        let gend = u32::try_from(self.p.conds.len()).map_err(|_| self.bad(0))?;
        let joins = sources.len > 1;
        let mut costs = [(0u64, 0u64); LOOKUP_DEPTH + 1];
        for (j, id) in sources.ids().enumerate() {
            let reg = base.saturating_add(j as u8);
            let own = if j == 0 {
                clauses
            } else {
                let src = self.source_node(id)?;
                Clauses {
                    filter: None,
                    order: Order::None,
                    limit: src.limit,
                    scan: src.scan,
                }
            };
            let m = if j == 0 { mode } else { Mode::Rows };
            self.lookup(id, reg, mark, end, own, m, j == 0 && joins)?;
            let l = self
                .p
                .lookups
                .get(id as usize)
                .copied()
                .ok_or(self.bad(0))?;
            let mut residual = 0u64;
            for k in l.residual.ids() {
                let prog = self.p.conds.get(k as usize).copied().unwrap_or(NONE);
                residual = residual.saturating_add(self.program_visits(prog));
            }
            let own_visits = l.visits.saturating_add(l.visits.saturating_mul(residual));
            *costs.get_mut(j).ok_or(self.bad(0))? = (own_visits, l.rows);
        }
        let mut inner = 0u64;
        let mut rows = 1u64;
        for &(visits, r) in costs.iter().take(sources.len as usize).rev() {
            inner = visits.saturating_add(r.saturating_mul(inner));
            rows = rows.saturating_mul(r);
        }
        Ok(Chain {
            base,
            guard: Run {
                start: gstart,
                len: gend.saturating_sub(gstart),
            },
            rows,
            bounds: Bounds {
                visits: inner.saturating_add(guard_visits),
                ..Bounds::default()
            },
        })
    }

    /// The columns of a source's path, in key order.
    fn path_columns(
        &self,
        t: &Table,
        index: u32,
        out: &mut [PathColumn; KEY_COLUMNS],
    ) -> Result<(usize, usize), Error> {
        let mut n = 0usize;
        if index == PRIMARY_PATH {
            for p in t.primary.ids() {
                let part = self.s.parts().get(p as usize).ok_or(self.bad(t.at))?;
                self.path_push(out, &mut n, part.column, part.desc, t.at)?;
            }
            return Ok((n, n));
        }
        let ix = self.s.indexes().get(index as usize).ok_or(self.bad(t.at))?;
        for p in ix.parts.ids() {
            let part = self.s.parts().get(p as usize).ok_or(self.bad(t.at))?;
            self.path_push(out, &mut n, part.column, part.desc, t.at)?;
        }
        let unique_len = n;
        if ix.kind == IndexKind::Plain {
            for p in t.primary.ids() {
                let part = self.s.parts().get(p as usize).ok_or(self.bad(t.at))?;
                let mut present = false;
                for q in ix.parts.ids() {
                    let other = self.s.parts().get(q as usize).ok_or(self.bad(t.at))?;
                    present |= other.column == part.column;
                }
                if !present {
                    self.path_push(out, &mut n, part.column, part.desc, t.at)?;
                }
            }
            return Ok((n, n));
        }
        Ok((n, unique_len))
    }

    fn path_push(
        &self,
        out: &mut [PathColumn; KEY_COLUMNS],
        n: &mut usize,
        column: u32,
        desc: bool,
        at: u32,
    ) -> Result<(), Error> {
        let c = self.s.columns().get(column as usize).ok_or(self.bad(at))?;
        let slot = out.get_mut(*n).ok_or(self.bad(at))?;
        *slot = PathColumn {
            column,
            desc,
            nullable: c.nullable,
            width: c.ty.key_width(c.nullable) as u64,
        };
        *n += 1;
        Ok(())
    }

    /// Whether a value expression is known before the lookup at `reg`
    /// opens: it reads only outer registers, and has no `exists`.
    fn outer(&self, id: u32, reg: u8) -> Result<bool, Error> {
        let e = self.expr(id)?;
        if matches!(e.kind, ExprKind::Row(_)) || matches!(e.ty, Ty::Array { .. }) {
            return Ok(false);
        }
        let d: Deps = self.deps(id)?;
        Ok(!d.exists && !d.contains && d.max.is_none_or(|m| m < reg))
    }

    /// Whether conjunct `id` fixes `column` of `source` by equality.
    fn fixes(&self, id: u32, source: u32, column: u32, reg: u8) -> Result<Option<Fix>, Error> {
        let e = self.expr(id)?;
        Ok(match e.kind {
            ExprKind::Binary {
                op: BinOp::Eq,
                left,
                right,
            } => {
                if self.column_of(left, source)? == Some(column) && self.outer(right, reg)? {
                    Some(Fix::One(right))
                } else if self.column_of(right, source)? == Some(column) && self.outer(left, reg)? {
                    Some(Fix::One(left))
                } else {
                    None
                }
            }
            ExprKind::InList {
                operand,
                list,
                negated: false,
            } if self.column_of(operand, source)? == Some(column) => {
                for i in list.ids() {
                    if !self.outer(self.list(i)?, reg)? {
                        return Ok(None);
                    }
                }
                Some(Fix::List(list))
            }
            ExprKind::InParam {
                operand,
                array,
                negated: false,
            } if self.column_of(operand, source)? == Some(column) => match self.expr(array)?.res {
                Res::Param(p) => Some(Fix::Array(p)),
                _ => None,
            },
            _ => None,
        })
    }

    /// Whether conjunct `id` is a row equality `(c, ..) = (v, ..)` over
    /// exactly the path columns `cols[..k]`, in any order, with values
    /// known before the lookup; writes the values in path order and
    /// returns `k`, or 0.
    fn row_fixes(
        &self,
        id: u32,
        source: u32,
        cols: &[PathColumn],
        reg: u8,
        out: &mut [u32; KEY_COLUMNS],
    ) -> Result<usize, Error> {
        let ExprKind::Binary {
            op: BinOp::Eq,
            left,
            right,
        } = self.expr(id)?.kind
        else {
            return Ok(0);
        };
        let (ExprKind::Row(a), ExprKind::Row(b)) = (self.expr(left)?.kind, self.expr(right)?.kind)
        else {
            return Ok(0);
        };
        'side: for (names, values) in [(a, b), (b, a)] {
            let k = names.len as usize;
            if k > cols.len() {
                continue;
            }
            // Path columns are distinct, so k of them each matched to
            // an element uses every element once.
            for (j, col) in cols.iter().take(k).enumerate() {
                let mut found = None;
                for (n, v) in names.ids().zip(values.ids()) {
                    if self.column_of(self.list(n)?, source)? == Some(col.column) {
                        found = Some(self.list(v)?);
                        break;
                    }
                }
                match found {
                    Some(v) if self.outer(v, reg)? => {
                        *out.get_mut(j).ok_or(self.bad(0))? = v;
                    }
                    _ => continue 'side,
                }
            }
            return Ok(k);
        }
        Ok(0)
    }

    /// Whether conjunct `id` bounds the path columns from `cols[0]` as
    /// a range: `c op v`, `v op c`, or a row comparison over
    /// consecutive non-null columns of one direction. Returns the
    /// logical side (true: lower) or both, and the values.
    fn range_of(
        &self,
        id: u32,
        source: u32,
        cols: &[PathColumn],
        reg: u8,
    ) -> Result<RangeOf, Error> {
        let e = self.expr(id)?;
        let ExprKind::Binary { op, left, right } = e.kind else {
            return Ok(None);
        };
        if !matches!(op, BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge) {
            return Ok(None);
        }
        let Some(first) = cols.first() else {
            return Ok(None);
        };
        // Normalize to `columns op values`.
        let flip = |op: BinOp| match op {
            BinOp::Lt => BinOp::Gt,
            BinOp::Le => BinOp::Ge,
            BinOp::Gt => BinOp::Lt,
            BinOp::Ge => BinOp::Le,
            other => other,
        };
        let (l, r) = (self.expr(left)?, self.expr(right)?);
        let side = |op: BinOp| match op {
            BinOp::Gt => (true, false),
            BinOp::Ge => (true, true),
            BinOp::Lt => (false, false),
            _ => (false, true),
        };
        if let (ExprKind::Row(a), ExprKind::Row(b)) = (l.kind, r.kind) {
            for (cols_run, vals_run, o) in [(a, b, op), (b, a, flip(op))] {
                if cols_run.len as usize > cols.len() {
                    continue;
                }
                let mut ok = true;
                for (k, (ci, vi)) in cols_run.ids().zip(vals_run.ids()).enumerate() {
                    let c = cols.get(k).copied().unwrap_or_default();
                    let col = self.column_of(self.list(ci)?, source)?;
                    let v = self.expr(self.list(vi)?)?;
                    let nullable_value = matches!(v.ty, Ty::Scalar { nullable: true, .. });
                    ok &= col == Some(c.column)
                        && !c.nullable
                        && c.desc == first.desc
                        && !nullable_value
                        && self.outer(self.list(vi)?, reg)?;
                }
                if ok {
                    let (s, inclusive) = side(o);
                    return Ok(Some((s, inclusive, vals_run, None)));
                }
            }
            return Ok(None);
        }
        if self.column_of(left, source)? == Some(first.column) && self.outer(right, reg)? {
            let (s, inclusive) = side(op);
            return Ok(Some((s, inclusive, Run::default(), Some(right))));
        }
        if self.column_of(right, source)? == Some(first.column) && self.outer(left, reg)? {
            let (s, inclusive) = side(flip(op));
            return Ok(Some((s, inclusive, Run::default(), Some(left))));
        }
        Ok(None)
    }

    /// Plan the lookup of source `id` at `reg` from the conjuncts in
    /// `from..to` attached to it.
    #[allow(clippy::too_many_arguments)]
    fn lookup(
        &mut self,
        id: u32,
        reg: u8,
        from: usize,
        to: usize,
        own: Clauses,
        mode: Mode,
        joined: bool,
    ) -> Result<(), Error> {
        let src = self.source_node(id)?;
        let t = self.table_node(src.table)?;
        let spill = td_db_types::overflow_pages(t.key_max as usize, t.row_max as usize);
        self.spill = self.spill.max(spill as u64);
        let mut cols = [PathColumn::default(); KEY_COLUMNS];
        let first = u8::try_from(self.places).unwrap_or(NO_PLACE);
        let mut l = Lookup {
            planned: true,
            table: src.table,
            reg,
            reverse: own.order == Order::KeyDesc,
            partial: NONE,
            limit: own.limit,
            scan: own.scan,
            probes: 1,
            under: (first, first),
            ..Lookup::default()
        };
        let mut fixes = [(0usize, Fix::Array(0)); KEY_COLUMNS];
        let mut nfix = 0usize;
        let mut lo: Option<Side> = None;
        let mut hi: Option<Side> = None;
        let mut range_col = PathColumn::default();
        let mut unique = false;
        let mut term = None;

        // `contains`: the trigram path (rule 6).
        let mut contains = None;
        for i in from..to {
            let c = self.conj(i)?;
            if c.reg != reg {
                continue;
            }
            if let ExprKind::Binary {
                op: BinOp::Contains,
                left,
                right,
            } = self.expr(c.expr)?.kind
            {
                if contains.is_some() {
                    return Err(self.err(
                        ErrorKind::Contains,
                        self.expr(c.expr)?.at,
                        "a query has at most one `contains`",
                    ));
                }
                contains = Some((i, c.expr, left, right));
            }
        }
        if let Some((ci, cexpr, left, right)) = contains {
            let at = self.expr(cexpr)?.at;
            if src.path.is_some() {
                return Err(self.err(
                    ErrorKind::Contains,
                    at,
                    "`contains` reads through its trigram index; `using` names no other path",
                ));
            }
            if own.order != Order::None {
                return Err(self.err(
                    ErrorKind::Order,
                    at,
                    "a `contains` query has no key order; drop `order by`",
                ));
            }
            // The search reads its term once, as it opens: before any
            // row of its source, and with no place to resume an
            // `exists` inside it.
            if !self.outer(right, reg)? {
                return Err(self.term_error(right)?);
            }
            let column = self.column_of(left, id)?.ok_or(self.bad(at))?;
            let mut found = false;
            let mut chosen = None;
            for ix in t.indexes.ids() {
                let index = self.s.indexes().get(ix as usize).ok_or(self.bad(at))?;
                if index.kind != IndexKind::Trigram || index.indexed.column != column {
                    continue;
                }
                found = true;
                let mut n = 0usize;
                let mut all = true;
                for p in index.parts.ids() {
                    let part = self.s.parts().get(p as usize).ok_or(self.bad(at))?;
                    let mut hit = None;
                    for i in from..to {
                        let c = self.conj(i)?;
                        if c.reg != reg || c.used {
                            continue;
                        }
                        if let Some(Fix::One(v)) = self.fixes(c.expr, id, part.column, reg)? {
                            hit = Some((i, v));
                            break;
                        }
                    }
                    match hit {
                        Some((i, v)) => {
                            let col = self
                                .s
                                .columns()
                                .get(part.column as usize)
                                .ok_or(self.bad(at))?;
                            *cols.get_mut(n).ok_or(self.bad(at))? = PathColumn {
                                column: part.column,
                                desc: false,
                                nullable: col.nullable,
                                width: col.ty.key_width(col.nullable) as u64,
                            };
                            *fixes.get_mut(n).ok_or(self.bad(at))? = (i, Fix::One(v));
                            n += 1;
                        }
                        None => all = false,
                    }
                }
                if all {
                    chosen = Some(ix);
                    nfix = n;
                    break;
                }
            }
            let ix = match (found, chosen) {
                (false, _) => {
                    return Err(self.err(
                        ErrorKind::Contains,
                        at,
                        "`contains` needs a trigram index on its column",
                    ))
                }
                (true, None) => {
                    return Err(self.err(
                        ErrorKind::Contains,
                        at,
                        "`contains` needs its trigram index's scope fixed by equality",
                    ))
                }
                (true, Some(ix)) => ix,
            };
            if own.scan == 0 {
                return Err(self.err(ErrorKind::Contains, at, "`contains` needs `scan M`"));
            }
            for &(i, _) in fixes.iter().take(nfix) {
                if let Some(c) = self.x.conj.get_mut(i) {
                    c.used = true;
                }
            }
            if let Some(c) = self.x.conj.get_mut(ci) {
                c.used = true;
            }
            term = Some((ix, right));
        } else {
            let (ncols, unique_len) = self.path_columns(&t, src.index, &mut cols)?;
            // The conjunct holding a partial index's predicate may also
            // fix a column, as `k = 3` under `where k = 3`.
            let mut predicate = None;
            if src.index != PRIMARY_PATH {
                l.path = Path::Index(src.index);
                let ix = self
                    .s
                    .indexes()
                    .get(src.index as usize)
                    .ok_or(self.bad(t.at))?;
                if let Some(filter) = ix.filter {
                    let mut hit = None;
                    for i in from..to {
                        let c = self.conj(i)?;
                        if c.reg == reg && !c.used && self.same(c.expr, filter, id)? {
                            hit = Some(i);
                            break;
                        }
                    }
                    let at = src.path.map_or(src.table_name.at, |n| n.at);
                    let i = hit.ok_or(self.err(
                        ErrorKind::Partial,
                        at,
                        "a partial index is a path only when the `where` holds its predicate",
                    ))?;
                    if let Some(c) = self.x.conj.get_mut(i) {
                        c.used = true;
                        l.partial = c.expr;
                    }
                    predicate = Some(i);
                }
            }
            let mut row = [0u32; KEY_COLUMNS];
            // The fixed prefix.
            while nfix < ncols {
                let col = cols.get(nfix).copied().ok_or(self.bad(t.at))?;
                let rest = cols.get(nfix..ncols).unwrap_or_default();
                let mut hit = None;
                for i in from..to {
                    let c = self.conj(i)?;
                    if c.reg != reg || (c.used && predicate != Some(i)) {
                        continue;
                    }
                    if let Some(f) = self.fixes(c.expr, id, col.column, reg)? {
                        hit = Some((i, f, 0));
                        break;
                    }
                    let k = self.row_fixes(c.expr, id, rest, reg, &mut row)?;
                    if k > 0 {
                        hit = Some((i, Fix::One(NONE), k));
                        break;
                    }
                }
                let Some((i, f, k)) = hit else { break };
                if let Some(c) = self.x.conj.get_mut(i) {
                    c.used = true;
                }
                if k > 0 {
                    // A row `=`: one value a column, as many equalities.
                    for &v in row.iter().take(k) {
                        *fixes.get_mut(nfix).ok_or(self.bad(t.at))? = (i, Fix::One(v));
                        nfix += 1;
                    }
                    continue;
                }
                let n = match f {
                    Fix::One(_) => 1,
                    Fix::List(r) => u64::from(r.len),
                    Fix::Array(p) => self.array_len(p)?,
                };
                l.probes = l.probes.saturating_mul(n);
                if l.probes > PROBES_MAX {
                    return Err(self.err(
                        ErrorKind::Bounds,
                        self.expr(self.conj(i)?.expr)?.at,
                        "a lookup makes at most 1,024 probes, its `in` lists multiplied",
                    ));
                }
                *fixes.get_mut(nfix).ok_or(self.bad(t.at))? = (i, f);
                nfix += 1;
            }
            unique = nfix >= unique_len && l.probes == 1;
            // A range on the next columns.
            if nfix < ncols {
                let rest = cols.get(nfix..ncols).unwrap_or_default();
                range_col = rest.first().copied().unwrap_or_default();
                for i in from..to {
                    let c = self.conj(i)?;
                    if c.reg != reg || c.used {
                        continue;
                    }
                    let Some((side, inclusive, values, single)) =
                        self.range_of(c.expr, id, rest, reg)?
                    else {
                        continue;
                    };
                    let found = Side {
                        conj: i,
                        values,
                        single,
                        inclusive,
                    };
                    let slot = if side { &mut lo } else { &mut hi };
                    if slot.is_some() {
                        continue;
                    }
                    *slot = Some(found);
                    if let Some(c) = self.x.conj.get_mut(i) {
                        c.used = true;
                    }
                }
            }
        }

        // Held while its register is, from its open, so beneath the
        // `exists` its residuals run: its sorted probe keys, and a
        // search's term trigrams, pending part and scope with a number.
        let probe_keys = if l.probes > 1 {
            let width = cols
                .iter()
                .take(nfix)
                .fold(0u64, |w, c| w.saturating_add(c.width));
            l.probes.saturating_mul(width)
        } else {
            0
        };
        let search = match term {
            Some((_, e)) => trigram_term_max(self.expr(e)?.ty)
                .saturating_mul(TRIGRAM_BYTES)
                .saturating_add(TRIGRAM_PART)
                .saturating_add(TRIGRAM_SCOPE),
            None => 0,
        };
        self.hold(probe_keys.saturating_add(search), src.table_name.at)?;

        // Residuals: every conjunct of this lookup the path left.
        let mut first_residual = None;
        for i in from..to {
            let c = self.conj(i)?;
            if c.reg == reg && !c.used {
                first_residual.get_or_insert(i);
                self.prepare(c.expr)?;
            }
        }

        // Rules 3 and 4, and `require`/`exists` taking the first row.
        let residual = first_residual.is_some();
        let factor: u64 = if matches!(l.path, Path::Index(_)) {
            2
        } else {
            1
        };
        let at = src.table_name.at;
        let need_scan = |planner: &Self, i: usize| -> Result<Error, Error> {
            let c = planner.conj(i)?;
            let message = planner.residual_reason(c.expr, id, &cols, nfix)?;
            Ok(planner.err(ErrorKind::Residual, planner.expr(c.expr)?.at, message))
        };
        let (rows, visits) = if term.is_some() {
            if own.limit == 0 {
                return Err(self.err(
                    ErrorKind::Unbounded,
                    at,
                    "a `contains` query needs `limit N`",
                ));
            }
            // First a count's get per distinct term trigram and the
            // overflow list's. Then the scan charges each posting
            // block, pending part and map entry read, a cursor's end
            // included, and each candidate, whose number's get is its
            // visit: a unit is a visit. A candidate found mapped then
            // reads its row, another, before a residual judges it, so
            // with residuals every candidate the scan finds costs it.
            let term_max = match term {
                Some((_, e)) => trigram_term_max(self.expr(e)?.ty),
                None => 0,
            };
            let rank = term_max.saturating_sub(2).min(TRIGRAM_RANK_MAX) + TRIGRAM_RANK_EXTRA;
            let scan = u64::from(own.scan);
            let rows = u64::from(own.limit).min(scan);
            let candidates = if residual { scan } else { rows };
            (rows, rank.saturating_add(scan).saturating_add(candidates))
        } else if unique {
            // A get, or an index entry's and then its row's.
            (1, factor)
        } else {
            // Each row yielded is a visit, two through an index; each
            // probe of several is a cursor with its own end, and the
            // last probe's end falls within the rows a limit stops at.
            let natural = |n: u64| {
                factor
                    .saturating_mul(n)
                    .saturating_add(l.probes.saturating_sub(1))
            };
            match mode {
                Mode::First => {
                    if joined || residual {
                        if own.scan == 0 {
                            if let Some(i) = first_residual {
                                return Err(need_scan(self, i)?);
                            }
                            return Err(self.err(
                                ErrorKind::Residual,
                                at,
                                "an `exists` over a join reads its first source with `scan M`",
                            ));
                        }
                        let scan = u64::from(own.scan);
                        (if joined { scan } else { 1 }, scan)
                    } else {
                        (1, natural(1))
                    }
                }
                Mode::Rows => {
                    if own.limit == 0 {
                        let message = if reg > 0 && self.select_join(id)? {
                            "a join that is not a full unique key needs its own `limit N`"
                        } else {
                            "a lookup that is not a full unique key needs `limit N`"
                        };
                        return Err(self.err(ErrorKind::Unbounded, at, message));
                    }
                    let limit = u64::from(own.limit);
                    if residual {
                        if own.scan == 0 {
                            if let Some(i) = first_residual {
                                return Err(need_scan(self, i)?);
                            }
                        }
                        let scan = u64::from(own.scan);
                        (limit.min(scan), scan)
                    } else if own.scan > 0 {
                        let scan = u64::from(own.scan);
                        (limit.min(scan), natural(limit).min(scan))
                    } else {
                        (limit, natural(limit))
                    }
                }
            }
        };
        // A cursor passes the deletes the statement makes in its tree,
        // each hiding a row it reads (DESIGN.md §12): two visits each.
        let visits = if term.is_none() && !unique {
            let tree = self.tree_slot(src.table, src.index);
            visits.saturating_add(self.own_deletes(tree).saturating_mul(2))
        } else {
            visits
        };
        l.unique = unique;
        l.rows = rows;
        l.visits = visits;
        // Its residual's `exists`, prepared above, took places first.
        l.place = NO_PLACE;
        if !unique && self.query() {
            l.place = u8::try_from(self.places)
                .ok()
                .filter(|&n| usize::from(n) < PLACES)
                .unwrap_or(NO_PLACE);
            self.places = self.places.saturating_add(1);
        }

        // Key parts: the fixed prefix, then the range sides.
        let mut values = [KeyValue::Array(0); KEY_COLUMNS];
        for (k, &(_, f)) in fixes.iter().take(nfix).enumerate() {
            let v = match f {
                Fix::One(e) => KeyValue::One(self.compile(e)?),
                Fix::Array(p) => KeyValue::Array(p),
                Fix::List(list) => {
                    // A value known before the lookup has no `exists`,
                    // so compiling it adds no condition between these.
                    let start = u32::try_from(self.p.conds.len()).map_err(|_| self.bad(at))?;
                    for i in list.ids() {
                        let prog = self.compile(self.list(i)?)?;
                        put(&mut self.p.conds, prog)?;
                    }
                    KeyValue::List(Run {
                        start,
                        len: list.len,
                    })
                }
            };
            *values.get_mut(k).ok_or(self.bad(at))? = v;
        }
        let fstart = u32::try_from(self.p.keys.len()).map_err(|_| self.bad(at))?;
        for (k, &(i, _)) in fixes.iter().take(nfix).enumerate() {
            let col = cols.get(k).copied().ok_or(self.bad(at))?;
            let value = values.get(k).copied().ok_or(self.bad(at))?;
            let expr = self.conj(i)?.expr;
            put(
                &mut self.p.keys,
                KeyPart {
                    column: col.column,
                    desc: col.desc,
                    value,
                    expr,
                },
            )?;
        }
        l.fixed = Run {
            start: fstart,
            len: nfix as u32,
        };
        let mut lo_bound = self.bound(lo, &cols, nfix)?;
        let mut hi_bound = self.bound(hi, &cols, nfix)?;
        let ranged = lo_bound.expr != NONE || hi_bound.expr != NONE;
        // Bounds are on encoded keys: a descending column swaps them.
        if range_col.desc {
            core::mem::swap(&mut lo_bound, &mut hi_bound);
        }
        // A comparison never matches null: keep nulls out of a range on
        // a nullable column, which sort first ascending, last
        // descending.
        if range_col.nullable && ranged {
            let side = if range_col.desc {
                &mut hi_bound
            } else {
                &mut lo_bound
            };
            if side.kind == BoundKind::Open {
                side.kind = BoundKind::NotNull;
            }
        }
        l.lo = lo_bound;
        l.hi = hi_bound;

        // The term, which holds no `exists` to prepare, and the
        // residual programs.
        if let Some((index, term)) = term {
            l.path = Path::Trigram {
                index,
                term: self.compile(term)?,
            };
        }
        let rstart = u32::try_from(self.p.conds.len()).map_err(|_| self.bad(at))?;
        for i in from..to {
            let c = self.conj(i)?;
            if c.reg == reg && !c.used {
                let prog = self.compile(c.expr)?;
                put(&mut self.p.conds, prog)?;
            }
        }
        let rend = u32::try_from(self.p.conds.len()).map_err(|_| self.bad(at))?;
        l.residual = Run {
            start: rstart,
            len: rend.saturating_sub(rstart),
        };
        set(&mut self.p.lookups, id, l)?;
        Ok(())
    }

    /// Whether `id` is a join's source (not the first of its select).
    fn select_join(&self, id: u32) -> Result<bool, Error> {
        Ok(self.source_node(id)?.on.is_some())
    }

    fn array_len(&self, p: u16) -> Result<u64, Error> {
        let param = self
            .s
            .params()
            .get(self.params.start as usize + usize::from(p))
            .ok_or(self.bad(0))?;
        match param.ty {
            Ty::Array { len, .. } => Ok(u64::from(len)),
            _ => Err(self.bad(0)),
        }
    }

    /// Compile one side of a range into key parts.
    fn bound(
        &mut self,
        side: Option<Side>,
        cols: &[PathColumn],
        nfix: usize,
    ) -> Result<KeyBound, Error> {
        let Some(side) = side else {
            return Ok(KeyBound {
                expr: NONE,
                ..KeyBound::default()
            });
        };
        let expr = self.conj(side.conj)?.expr;
        let start = u32::try_from(self.p.keys.len()).map_err(|_| self.bad(0))?;
        let n = match side.single {
            Some(_) => 1,
            None => side.values.len as usize,
        };
        for k in 0..n {
            let v = match side.single {
                Some(v) => v,
                None => self.list(side.values.start.saturating_add(k as u32))?,
            };
            // Compiling adds programs, not key parts, so the parts
            // stay consecutive.
            let prog = self.compile(v)?;
            let col = cols.get(nfix + k).copied().ok_or(self.bad(0))?;
            put(
                &mut self.p.keys,
                KeyPart {
                    column: col.column,
                    desc: col.desc,
                    value: KeyValue::One(prog),
                    expr,
                },
            )?;
        }
        Ok(KeyBound {
            kind: if side.inclusive {
                BoundKind::Inclusive
            } else {
                BoundKind::Exclusive
            },
            parts: Run {
                start,
                len: n as u32,
            },
            expr,
        })
    }

    /// Why a residual is one, for its refusal without `scan`.
    fn residual_reason(
        &self,
        id: u32,
        source: u32,
        cols: &[PathColumn; KEY_COLUMNS],
        nfix: usize,
    ) -> Result<&'static str, Error> {
        let e = self.expr(id)?;
        if let ExprKind::Binary { op, left, right } = e.kind {
            for side in [left, right] {
                let Some(column) = self.column_of(side, source)? else {
                    continue;
                };
                let Some(pos) = cols.iter().position(|c| c.column == column && c.width > 0) else {
                    continue;
                };
                if op == BinOp::Eq && pos > nfix {
                    return Ok("an equality on a path column whose earlier columns are not fixed is a residual; it needs `scan M`");
                }
                if matches!(op, BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge) && pos > nfix {
                    return Ok("a range not on the path column after the fixed prefix is a residual; it needs `scan M`");
                }
            }
        }
        Ok("a predicate beyond the access path is a residual filter; it needs `scan M`")
    }
}
