//! Expressions: what they read, structural identity for partial index
//! predicates, and compilation into [`Instr`] programs. Every walk
//! follows the expression's height, which validation holds to 64
//! (subselects included), so recursion is bounded.

use super::*;
use td_db_client::schema::{Expr, Res, Select, Ty};

/// What an expression reads, relative to the registers bound now.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Deps {
    /// The highest lookup register a column reference reads.
    pub max: Option<u8>,
    /// Holds an `exists`.
    pub exists: bool,
    /// Holds a `contains`.
    pub contains: bool,
}

impl Deps {
    fn reg(&mut self, r: u8) {
        self.max = Some(self.max.map_or(r, |m| m.max(r)));
    }
}

/// A program being emitted.
struct Emit {
    start: u32,
    depth: u16,
    max: u16,
    visits: u64,
}

/// The stack change of an instruction on its fall-through path.
fn effect(i: Instr) -> i32 {
    match i {
        Instr::Param(_)
        | Instr::Column { .. }
        | Instr::Let { .. }
        | Instr::LoopRow { .. }
        | Instr::LoopElement { .. }
        | Instr::Ordinal { .. }
        | Instr::Int { .. }
        | Instr::NegInt { .. }
        | Instr::Bool(_)
        | Instr::Null(_)
        | Instr::Literal { .. }
        | Instr::Now
        | Instr::Caller
        | Instr::ArrayLen(_)
        | Instr::Exists(_) => 1,
        Instr::Not
        | Instr::IsNull { .. }
        | Instr::Len
        | Instr::InArray { .. }
        | Instr::Jump(_)
        | Instr::JumpIfFalse(_)
        | Instr::JumpIfTrue(_) => 0,
        Instr::And
        | Instr::Or
        | Instr::Compare(_)
        | Instr::Add(_)
        | Instr::Sub(_)
        | Instr::JumpUnlessTrue(_)
        | Instr::JumpIfNotNull(_) => -1,
        Instr::RowCompare { n, .. } => 1 - 2 * i32::from(n),
        Instr::InList { n, .. } => -i32::from(n),
    }
}

impl Planner<'_, '_> {
    pub(super) fn expr(&self, id: u32) -> Result<Expr, Error> {
        self.s.exprs().get(id as usize).copied().ok_or(self.bad(0))
    }

    pub(super) fn list(&self, i: u32) -> Result<u32, Error> {
        self.s.lists().get(i as usize).copied().ok_or(self.bad(0))
    }

    pub(super) fn select_node(&self, id: u32) -> Result<Select, Error> {
        self.s
            .selects()
            .get(id as usize)
            .copied()
            .ok_or(self.bad(0))
    }

    /// The column of `source` an expression is, if it is one.
    pub(super) fn column_of(&self, id: u32, source: u32) -> Result<Option<u32>, Error> {
        Ok(match self.expr(id)?.res {
            Res::Column { source: s, column } if s == source => Some(column),
            _ => None,
        })
    }

    /// Children of an expression node, as up to two direct operands and
    /// a list run.
    fn children(&self, e: &Expr) -> (Option<u32>, Option<u32>, Run) {
        match e.kind {
            ExprKind::Not(x) | ExprKind::Len(x) => (Some(x), None, Run::default()),
            ExprKind::IsNull { operand, .. } => (Some(operand), None, Run::default()),
            ExprKind::Binary { left, right, .. } => (Some(left), Some(right), Run::default()),
            ExprKind::InList { operand, list, .. } => (Some(operand), None, list),
            ExprKind::InParam { operand, array, .. } => {
                (Some(operand), Some(array), Run::default())
            }
            ExprKind::Row(list) | ExprKind::Coalesce(list) => (None, None, list),
            ExprKind::Case { arms, otherwise } => (otherwise, None, arms),
            _ => (None, None, Run::default()),
        }
    }

    pub(super) fn deps(&self, id: u32) -> Result<Deps, Error> {
        let mut d = Deps::default();
        self.deps_into(id, &mut d)?;
        Ok(d)
    }

    fn deps_into(&self, id: u32, d: &mut Deps) -> Result<(), Error> {
        let e = self.expr(id)?;
        match e.kind {
            ExprKind::Ref { .. } => {
                if let Res::Column { source, .. } = e.res {
                    if let Some(r) = self.reg_of(source) {
                        if r != ROW_REGISTER {
                            d.reg(r);
                        }
                    }
                }
            }
            ExprKind::Exists(sel) => {
                d.exists = true;
                self.deps_select(sel, d)?;
            }
            ExprKind::Binary {
                op: BinOp::Contains,
                left,
                right,
            } => {
                d.contains = true;
                self.deps_into(left, d)?;
                self.deps_into(right, d)?;
            }
            _ => {
                let (a, b, list) = self.children(&e);
                for x in [a, b].into_iter().flatten() {
                    self.deps_into(x, d)?;
                }
                for i in list.ids() {
                    self.deps_into(self.list(i)?, d)?;
                }
            }
        }
        Ok(())
    }

    /// A subselect's references to the registers bound outside it; its
    /// own sources are not bound, so they count for nothing.
    fn deps_select(&self, sel: u32, d: &mut Deps) -> Result<(), Error> {
        let s = self.select_node(sel)?;
        for src in s.sources.ids() {
            let source = self.s.sources().get(src as usize).ok_or(self.bad(s.at))?;
            if let Some(on) = source.on {
                self.deps_into(on, d)?;
            }
        }
        for i in s.items.ids() {
            let item = self.s.items().get(i as usize).ok_or(self.bad(s.at))?;
            self.deps_into(item.expr, d)?;
        }
        if let Some(f) = s.bounds.filter {
            self.deps_into(f, d)?;
        }
        Ok(())
    }

    /// The columns of `table` an expression reads, a bit per column of
    /// the table's run.
    pub(super) fn column_mask(&self, id: u32, first_column: u32) -> Result<u64, Error> {
        let e = self.expr(id)?;
        let mut mask = 0u64;
        if let Res::Column { column, .. } = e.res {
            let bit = column.wrapping_sub(first_column);
            mask |= 1u64.checked_shl(bit).unwrap_or(0);
        }
        let (a, b, list) = self.children(&e);
        for x in [a, b].into_iter().flatten() {
            mask |= self.column_mask(x, first_column)?;
        }
        for i in list.ids() {
            mask |= self.column_mask(self.list(i)?, first_column)?;
        }
        Ok(mask)
    }

    /// Whether a conjunct of a statement is a partial index's predicate
    /// written again: the same shape, operators, literals and columns,
    /// those of `source` on one side and of the predicate's row on the
    /// other.
    pub(super) fn same(&self, a: u32, b: u32, source: u32) -> Result<bool, Error> {
        let (x, y) = (self.expr(a)?, self.expr(b)?);
        let text = |n: schema::Name| self.s.text(n);
        Ok(match (x.kind, y.kind) {
            (ExprKind::Int(p), ExprKind::Int(q)) | (ExprKind::NegInt(p), ExprKind::NegInt(q)) => {
                p == q
            }
            (ExprKind::Str(p), ExprKind::Str(q)) | (ExprKind::Bytes(p), ExprKind::Bytes(q)) => {
                text(p) == text(q)
            }
            (ExprKind::Bool(p), ExprKind::Bool(q)) => p == q,
            (ExprKind::Null, ExprKind::Null) => true,
            (ExprKind::Ref { .. }, ExprKind::Ref { .. }) => match (x.res, y.res) {
                (
                    Res::Column {
                        source: sx,
                        column: cx,
                    },
                    Res::Column { column: cy, .. },
                ) => sx == source && cx == cy,
                _ => false,
            },
            (ExprKind::Not(p), ExprKind::Not(q)) | (ExprKind::Len(p), ExprKind::Len(q)) => {
                self.same(p, q, source)?
            }
            (
                ExprKind::Binary {
                    op: o1,
                    left: l1,
                    right: r1,
                },
                ExprKind::Binary {
                    op: o2,
                    left: l2,
                    right: r2,
                },
            ) => o1 == o2 && self.same(l1, l2, source)? && self.same(r1, r2, source)?,
            (
                ExprKind::IsNull {
                    operand: p,
                    negated: n1,
                },
                ExprKind::IsNull {
                    operand: q,
                    negated: n2,
                },
            ) => n1 == n2 && self.same(p, q, source)?,
            (
                ExprKind::InList {
                    operand: p,
                    list: l1,
                    negated: n1,
                },
                ExprKind::InList {
                    operand: q,
                    list: l2,
                    negated: n2,
                },
            ) => n1 == n2 && self.same(p, q, source)? && self.same_list(l1, l2, source)?,
            (ExprKind::Row(l1), ExprKind::Row(l2))
            | (ExprKind::Coalesce(l1), ExprKind::Coalesce(l2)) => self.same_list(l1, l2, source)?,
            (
                ExprKind::Case {
                    arms: a1,
                    otherwise: o1,
                },
                ExprKind::Case {
                    arms: a2,
                    otherwise: o2,
                },
            ) => {
                let other = match (o1, o2) {
                    (None, None) => true,
                    (Some(p), Some(q)) => self.same(p, q, source)?,
                    _ => false,
                };
                other && self.same_list(a1, a2, source)?
            }
            _ => false,
        })
    }

    fn same_list(&self, a: Run, b: Run, source: u32) -> Result<bool, Error> {
        if a.len != b.len {
            return Ok(false);
        }
        for (p, q) in a.ids().zip(b.ids()) {
            if !self.same(self.list(p)?, self.list(q)?, source)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Plan every `exists` inside an expression, so that compiling it
    /// next emits one contiguous program.
    pub(super) fn prepare(&mut self, id: u32) -> Result<(), Error> {
        let e = self.expr(id)?;
        if let ExprKind::Exists(sel) = e.kind {
            return self.select(sel, Mode::First);
        }
        let (a, b, list) = self.children(&e);
        for x in [a, b].into_iter().flatten() {
            self.prepare(x)?;
        }
        for i in list.ids() {
            self.prepare(self.list(i)?)?;
        }
        Ok(())
    }

    /// Compile a prepared expression into a program.
    pub(super) fn compile(&mut self, id: u32) -> Result<u32, Error> {
        let start = u32::try_from(self.p.instrs.len()).map_err(|_| self.bad(0))?;
        let mut st = Emit {
            start,
            depth: 0,
            max: 0,
            visits: 0,
        };
        self.emit(id, &mut st)?;
        // Its stack is held over what the registers hold while it runs.
        let at = self.expr(id)?.at;
        self.raise(u64::from(st.max).saturating_mul(VALUE_BYTES), at)?;
        let end = u32::try_from(self.p.instrs.len()).map_err(|_| self.bad(0))?;
        let program = Program {
            expr: id,
            code: Run {
                start,
                len: end.saturating_sub(start),
            },
            stack: st.max,
            visits: st.visits,
        };
        put(&mut self.p.programs, program)
    }

    /// Prepare and compile each of a run of items into its slot.
    pub(super) fn items(&mut self, run: Run) -> Result<u64, Error> {
        for i in run.ids() {
            let item = self.s.items().get(i as usize).copied().ok_or(self.bad(0))?;
            self.prepare(item.expr)?;
        }
        let mut visits = 0u64;
        for i in run.ids() {
            let item = self.s.items().get(i as usize).copied().ok_or(self.bad(0))?;
            let prog = self.compile(item.expr)?;
            visits = visits.saturating_add(self.program_visits(prog));
            set(&mut self.p.items, i, prog)?;
        }
        Ok(visits)
    }

    /// Prepare and compile a run of assignments' values into their
    /// slots.
    pub(super) fn assigns(&mut self, run: Run) -> Result<u64, Error> {
        for i in run.ids() {
            let a = self
                .s
                .assigns()
                .get(i as usize)
                .copied()
                .ok_or(self.bad(0))?;
            self.prepare(a.value)?;
        }
        let mut visits = 0u64;
        for i in run.ids() {
            let a = self
                .s
                .assigns()
                .get(i as usize)
                .copied()
                .ok_or(self.bad(0))?;
            let prog = self.compile(a.value)?;
            visits = visits.saturating_add(self.program_visits(prog));
            set(&mut self.p.assigns, i, prog)?;
        }
        Ok(visits)
    }

    pub(super) fn program_visits(&self, prog: u32) -> u64 {
        self.p.programs.get(prog as usize).map_or(0, |p| p.visits)
    }

    /// The width a value of this type takes in a result row: its row
    /// width (DESIGN.md §9).
    pub(super) fn item_width(&self, id: u32) -> Result<u64, Error> {
        match self.expr(id)?.ty {
            Ty::Scalar { ty, .. } => Ok(ty.row_width() as u64),
            _ => Err(self.bad(0)),
        }
    }

    fn op(&mut self, i: Instr, st: &mut Emit, at: u32) -> Result<(), Error> {
        put(&mut self.p.instrs, i)?;
        let depth = i32::from(st.depth) + effect(i);
        st.depth = u16::try_from(depth.max(0)).unwrap_or(u16::MAX);
        st.max = st.max.max(st.depth);
        if st.max > STACK_MAX {
            return Err(self.err(
                ErrorKind::Limit,
                at,
                "an expression holds at most 128 values at once",
            ));
        }
        Ok(())
    }

    /// The offset the next instruction takes within the program.
    fn here(&self, st: &Emit) -> u32 {
        u32::try_from(self.p.instrs.len())
            .unwrap_or(u32::MAX)
            .saturating_sub(st.start)
    }

    /// Point the jump at `at` (an offset in the program) to `to`.
    fn patch(&mut self, st: &Emit, at: u32, to: u32) -> Result<(), Error> {
        let i = st.start.saturating_add(at) as usize;
        let ins = self.p.instrs.get_mut(i).ok_or(Error::new(
            ErrorKind::Tree,
            self.statement,
            0,
            "a jump outside its program",
        ))?;
        *ins = match *ins {
            Instr::Jump(_) => Instr::Jump(to),
            Instr::JumpUnlessTrue(_) => Instr::JumpUnlessTrue(to),
            Instr::JumpIfNotNull(_) => Instr::JumpIfNotNull(to),
            Instr::JumpIfFalse(_) => Instr::JumpIfFalse(to),
            Instr::JumpIfTrue(_) => Instr::JumpIfTrue(to),
            other => other,
        };
        Ok(())
    }

    /// Emit a jump whose target is not yet known, linking it to the
    /// chain of earlier ones: its target holds the previous link plus
    /// one, 0 ending the chain. Returns the new head.
    fn link(&mut self, jump: Instr, head: u32, st: &mut Emit, at: u32) -> Result<u32, Error> {
        let here = self.here(st);
        let i = match jump {
            Instr::JumpIfNotNull(_) => Instr::JumpIfNotNull(head),
            _ => Instr::Jump(head),
        };
        self.op(i, st, at)?;
        Ok(here.saturating_add(1))
    }

    /// Point every jump of a chain at `to`.
    fn patch_chain(&mut self, st: &Emit, mut head: u32, to: u32) -> Result<(), Error> {
        while head > 0 {
            let at = head - 1;
            let i = st.start.saturating_add(at) as usize;
            head = match self.p.instrs.get(i) {
                Some(Instr::Jump(n) | Instr::JumpIfNotNull(n)) => *n,
                _ => return Err(self.bad(0)),
            };
            self.patch(st, at, to)?;
        }
        Ok(())
    }

    fn scalar_type(&self, e: &Expr) -> Result<Type, Error> {
        match e.ty {
            Ty::Scalar { ty, .. } => Ok(ty),
            _ => Err(self.bad(e.at)),
        }
    }

    fn slot(&self, step: u32) -> Result<u16, Error> {
        self.x.slots.get(step as usize).copied().ok_or(self.bad(0))
    }

    fn literal(&mut self, e: &Expr, span: schema::Name, bytes: bool) -> Result<Instr, Error> {
        let ty = self.scalar_type(e)?;
        let at = self.p.literals.len();
        let room = at.saturating_add(span.len as usize);
        if room > self.p.literals.capacity() {
            return Err(self.bad(e.at));
        }
        while self.p.literals.len() < room {
            self.p
                .literals
                .push_within_capacity(0)
                .map_err(|_| self.bad(e.at))?;
        }
        let bad = self.bad(e.at);
        let out = self.p.literals.get_mut(at..).ok_or(bad)?;
        let n = if bytes {
            self.s.bytes_value(span, out)
        } else {
            self.s.string_value(span, out)
        }
        .ok_or(self.bad(e.at))?;
        self.p.literals.truncate(at.saturating_add(n));
        Ok(Instr::Literal {
            ty,
            at: u32::try_from(at).map_err(|_| self.bad(e.at))?,
            len: u32::try_from(n).map_err(|_| self.bad(e.at))?,
        })
    }

    fn emit(&mut self, id: u32, st: &mut Emit) -> Result<(), Error> {
        let e = self.expr(id)?;
        let at = e.at;
        match e.kind {
            ExprKind::Int(value) => {
                let ty = self.scalar_type(&e)?;
                self.op(Instr::Int { ty, value }, st, at)
            }
            ExprKind::NegInt(magnitude) => {
                let ty = self.scalar_type(&e)?;
                self.op(Instr::NegInt { ty, magnitude }, st, at)
            }
            ExprKind::Str(span) => {
                let i = self.literal(&e, span, false)?;
                self.op(i, st, at)
            }
            ExprKind::Bytes(span) => {
                let i = self.literal(&e, span, true)?;
                self.op(i, st, at)
            }
            ExprKind::Bool(b) => self.op(Instr::Bool(b), st, at),
            ExprKind::Null => {
                let ty = self.scalar_type(&e)?;
                self.op(Instr::Null(ty), st, at)
            }
            ExprKind::Param(_) | ExprKind::Ref { .. } => {
                let i = self.reference(&e)?;
                self.op(i, st, at)
            }
            ExprKind::Now => self.op(Instr::Now, st, at),
            ExprKind::Caller => self.op(Instr::Caller, st, at),
            ExprKind::Not(x) => {
                self.emit(x, st)?;
                self.op(Instr::Not, st, at)
            }
            ExprKind::Binary { op, left, right } => self.binary(op, left, right, st, at),
            ExprKind::IsNull { operand, negated } => {
                self.emit(operand, st)?;
                self.op(Instr::IsNull { negated }, st, at)
            }
            ExprKind::InList {
                operand,
                list,
                negated,
            } => {
                self.emit(operand, st)?;
                for i in list.ids() {
                    self.emit(self.list(i)?, st)?;
                }
                let n = u16::try_from(list.len).map_err(|_| self.bad(at))?;
                self.op(Instr::InList { n, negated }, st, at)
            }
            ExprKind::InParam {
                operand,
                array,
                negated,
            } => {
                self.emit(operand, st)?;
                let param = match self.expr(array)?.res {
                    Res::Param(p) => p,
                    _ => return Err(self.bad(at)),
                };
                self.op(Instr::InArray { param, negated }, st, at)
            }
            ExprKind::Row(_) => Err(self.bad(at)),
            ExprKind::Len(x) => {
                let inner = self.expr(x)?;
                if let (Ty::Array { .. }, Res::Param(p)) = (inner.ty, inner.res) {
                    return self.op(Instr::ArrayLen(p), st, at);
                }
                self.emit(x, st)?;
                self.op(Instr::Len, st, at)
            }
            ExprKind::Coalesce(list) => {
                let mut head = 0;
                for (k, i) in list.ids().enumerate() {
                    self.emit(self.list(i)?, st)?;
                    if k + 1 < list.len as usize {
                        head = self.link(Instr::JumpIfNotNull(0), head, st, at)?;
                    }
                }
                let end = self.here(st);
                self.patch_chain(st, head, end)
            }
            ExprKind::Case { arms, otherwise } => self.case(&e, arms, otherwise, st),
            ExprKind::Exists(sel) => {
                let plan = self
                    .p
                    .selects
                    .get(sel as usize)
                    .copied()
                    .ok_or(self.bad(at))?;
                if !plan.planned {
                    return Err(self.bad(at));
                }
                st.visits = st.visits.saturating_add(plan.bounds.visits);
                self.op(Instr::Exists(sel), st, at)
            }
        }
    }

    fn reference(&self, e: &Expr) -> Result<Instr, Error> {
        Ok(match e.res {
            Res::Param(p) => Instr::Param(p),
            Res::Column { source, column } => Instr::Column {
                reg: self.reg_of(source).ok_or(self.bad(e.at))?,
                column,
            },
            Res::Let { step, item } => {
                let slot = self.slot(step)?;
                let rows = self
                    .p
                    .lets
                    .get(self.let_base as usize + usize::from(slot))
                    .map_or(u64::MAX, |l| l.rows);
                if rows != 1 {
                    return Err(self.err(
                        ErrorKind::Let,
                        e.at,
                        "a let used as a value must be one row: a full unique key, a `count`, `limit 1`, or an insert",
                    ));
                }
                Instr::Let { slot, item }
            }
            Res::Loop {
                step,
                item: Some(item),
            } => Instr::LoopRow {
                slot: self.slot(step)?,
                item,
            },
            Res::Loop { step, item: None } => Instr::LoopElement {
                slot: self.slot(step)?,
            },
            Res::Ordinal { step } => Instr::Ordinal {
                slot: self.slot(step)?,
            },
            Res::None | Res::Rows { .. } => return Err(self.bad(e.at)),
        })
    }

    fn binary(
        &mut self,
        op: BinOp,
        left: u32,
        right: u32,
        st: &mut Emit,
        at: u32,
    ) -> Result<(), Error> {
        let (l, r) = (self.expr(left)?, self.expr(right)?);
        if let (ExprKind::Row(a), ExprKind::Row(b)) = (l.kind, r.kind) {
            for i in a.ids().chain(b.ids()) {
                self.emit(self.list(i)?, st)?;
            }
            let n = u8::try_from(a.len).map_err(|_| self.bad(at))?;
            return self.op(Instr::RowCompare { op, n }, st, at);
        }
        self.emit(left, st)?;
        // `false and x` and `true or x` decide without `x`, under
        // three-valued logic too, so `x` is skipped and cannot abort.
        let skip = match op {
            BinOp::And => Some(Instr::JumpIfFalse(0)),
            BinOp::Or => Some(Instr::JumpIfTrue(0)),
            _ => None,
        };
        let jump = self.here(st);
        if let Some(j) = skip {
            self.op(j, st, at)?;
        }
        self.emit(right, st)?;
        let i = match op {
            BinOp::And => Instr::And,
            BinOp::Or => Instr::Or,
            BinOp::Add => Instr::Add(self.scalar_type(&l).or(self.scalar_type(&r))?),
            BinOp::Sub => Instr::Sub(self.scalar_type(&l).or(self.scalar_type(&r))?),
            // A `contains` is only ever a trigram path, never computed.
            BinOp::Contains => return Err(self.bad(at)),
            cmp => Instr::Compare(cmp),
        };
        self.op(i, st, at)?;
        if skip.is_some() {
            let end = self.here(st);
            self.patch(st, jump, end)?;
        }
        Ok(())
    }

    fn case(
        &mut self,
        e: &Expr,
        arms: Run,
        otherwise: Option<u32>,
        st: &mut Emit,
    ) -> Result<(), Error> {
        let at = e.at;
        let mut ends = 0;
        let mut i = arms.start;
        let last = arms.start.saturating_add(arms.len);
        while i.saturating_add(1) < last {
            let (cond, value) = (self.list(i)?, self.list(i + 1)?);
            self.emit(cond, st)?;
            let skip = self.here(st);
            self.op(Instr::JumpUnlessTrue(0), st, at)?;
            self.emit(value, st)?;
            ends = self.link(Instr::Jump(0), ends, st, at)?;
            // The next arm runs where this one's value was not pushed.
            st.depth = st.depth.saturating_sub(1);
            let next = self.here(st);
            self.patch(st, skip, next)?;
            i += 2;
        }
        match otherwise {
            Some(o) => self.emit(o, st)?,
            None => {
                let ty = self.scalar_type(e)?;
                self.op(Instr::Null(ty), st, at)?;
            }
        }
        let end = self.here(st);
        self.patch_chain(st, ends, end)
    }
}
