//! Selects as nested loops and a command's nodes in order (DESIGN.md
//! §13, "Plans"): guards, then each lookup under the one outside it,
//! the innermost row yielding the items; `require`, lets, `for`,
//! writes and `return`.

use super::access::Access;
use super::value::{encode_row, V};
use super::{constraint, Buf, Ctx, ExecError, Executor, Fail, LetSlot};
use td_db_client::schema::{Run, ITEMS};
use td_db_plan::{Mode, NodeKind, Over, SelectPlan};

fn bad() -> Fail {
    Fail::Invalid("a node the planner did not plan")
}

/// Where a select's rows go.
pub(crate) enum Out<'o> {
    /// `exists`: the first row is enough.
    First,
    /// A query's result rows.
    Query(&'o mut dyn FnMut(&[u8]) -> Result<(), ExecError>),
    /// A let slot's rows.
    Let(u16),
}

/// Whether a loop goes on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    Go,
    Stop,
}

impl Executor<'_> {
    pub(crate) fn query_rows<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        sel: u32,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), ExecError>,
    ) -> Result<(), Fail> {
        self.select(a, cx, sel, &mut Out::Query(sink))?;
        self.spend(cx, a.visits())
    }

    /// Run select `sel` into `out`; whether it yielded a row.
    pub(crate) fn select<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        sel: u32,
        out: &mut Out<'_>,
    ) -> Result<bool, Fail> {
        let sp = *self.p.selects().get(sel as usize).ok_or_else(bad)?;
        if !sp.planned {
            return Err(bad());
        }
        let mut n = 0u64;
        let mut open = true;
        for k in sp.guard.ids() {
            let g = *self.p.conds().get(k as usize).ok_or_else(bad)?;
            // A guard's `exists` may have cut the query: no other
            // guard is judged.
            if !self.test(a, cx, g)? || (cx.query && self.st.partial) {
                open = false;
                break;
            }
        }
        // A guard's `exists` may have cut the query.
        if open && sp.sources.len > 0 && !(cx.query && self.st.partial) {
            self.nest(a, cx, &sp, 0, out, &mut n)?;
        }
        if sp.count {
            // A query's count runs across its pages: a partial one
            // carries it in the continuation and only the last emits.
            let top = matches!(out, Out::Query(_));
            let total = if top {
                self.st.count_base.checked_add(n).ok_or_else(bad)?
            } else {
                n
            };
            let c = u32::try_from(total).map_err(|_| bad())?.to_le_bytes();
            if top && self.st.partial {
                self.st
                    .cont
                    .get_mut(..super::resume::HEAD)
                    .ok_or_else(bad)?
                    .copy_from_slice(&c);
            } else if !(cx.query && self.st.partial) {
                self.emit_bytes(out, &c)?;
            }
        }
        Ok(n > 0)
    }

    fn nest<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        sp: &SelectPlan,
        level: u32,
        out: &mut Out<'_>,
        n: &mut u64,
    ) -> Result<Flow, Fail> {
        let src = sp.sources.start.checked_add(level).ok_or_else(bad)?;
        let mark = self.st.top;
        let mut w = self.open(a, cx, src)?;
        let r = (|| {
            loop {
                if !self.step(a, cx, &mut w)? {
                    return Ok(Flow::Go);
                }
                let flow = if level + 1 < sp.sources.len {
                    self.nest(a, cx, sp, level + 1, out, n)?
                } else {
                    *n += 1;
                    if sp.mode == Mode::First || matches!(out, Out::First) {
                        Flow::Stop
                    } else if sp.count {
                        Flow::Go
                    } else {
                        self.emit(a, cx, sp.items, out)?;
                        Flow::Go
                    }
                };
                // A query stops at the first scan reached, after the
                // first source's row it reached it under.
                if flow == Flow::Stop || (cx.query && self.st.partial) {
                    return Ok(Flow::Stop);
                }
            }
        })();
        self.end(a, &mut w);
        self.st.top = mark;
        r
    }

    /// The items of the current row into `out`.
    fn emit<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        items: Run,
        out: &mut Out<'_>,
    ) -> Result<(), Fail> {
        let len = self.encode_items(a, cx, items)?;
        // An `exists` an item ran may have cut the query: the row is
        // the continuation's to return.
        if cx.query && self.st.partial {
            return Ok(());
        }
        let row = self.scr.out.get(..len).ok_or_else(bad)?;
        match out {
            Out::First => Ok(()),
            Out::Query(sink) => {
                self.st.rows += 1;
                sink(row).map_err(Fail::Sink)
            }
            Out::Let(slot) => {
                let slot = *slot;
                self.let_push(slot, len)
            }
        }
    }

    /// Bytes of a `count`'s row into `out`.
    fn emit_bytes(&mut self, out: &mut Out<'_>, b: &[u8]) -> Result<(), Fail> {
        self.scr
            .out
            .get_mut(..b.len())
            .ok_or_else(bad)?
            .copy_from_slice(b);
        match out {
            Out::First => Ok(()),
            Out::Query(sink) => {
                self.st.rows += 1;
                sink(b).map_err(Fail::Sink)
            }
            Out::Let(slot) => {
                let slot = *slot;
                self.let_push(slot, b.len())
            }
        }
    }

    /// Evaluate a run of items into `scr.out`; its length.
    pub(crate) fn encode_items<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        items: Run,
    ) -> Result<usize, Fail> {
        let mut vals = [V::Null; ITEMS];
        let n = items.len as usize;
        for (k, i) in items.ids().enumerate() {
            let prog = *self.p.items().get(i as usize).ok_or_else(bad)?;
            let v = self.eval(a, cx, prog)?;
            // An item's `exists` cut the query: the row is the next
            // page's, and no later item runs.
            if cx.query && self.st.partial {
                return Ok(0);
            }
            *vals.get_mut(k).ok_or_else(bad)? = v;
        }
        let types = super::eval::item_types(self.s, items);
        let (m, scr, _) = self.mem_scr(cx);
        encode_row(&m, types, vals.get(..n).ok_or_else(bad)?, &mut scr.out)
    }

    /// Append `scr.out`'s first `len` bytes as a row of let `slot`.
    fn let_push(&mut self, slot: u16, len: usize) -> Result<(), Fail> {
        let l = self.st.lets.get_mut(usize::from(slot)).ok_or_else(bad)?;
        let at = l.buf.end();
        let end = at.saturating_add(len);
        if end > l.buf.at.saturating_add(l.buf.cap) {
            return Err(Fail::Invalid("a let past its planned rows"));
        }
        l.buf.len += len;
        l.rows += 1;
        let src = self.scr.out.get(..len).ok_or_else(bad)?;
        self.st
            .arena
            .get_mut(at..end)
            .ok_or_else(bad)?
            .copy_from_slice(src);
        Ok(())
    }

    /// Allocate let `slot`'s rows, as the planner holds them.
    fn let_open(&mut self, cx: &Ctx<'_>, slot: u16, items: Run, count: bool) -> Result<(), Fail> {
        let lp = *self
            .p
            .lets()
            .get(cx.plan.lets.start as usize + usize::from(slot))
            .ok_or_else(bad)?;
        let bytes = lp.rows.saturating_mul(lp.width);
        let buf = self.carve(usize::try_from(bytes).map_err(|_| bad())?)?;
        *self.st.lets.get_mut(usize::from(slot)).ok_or_else(bad)? = LetSlot {
            buf,
            rows: 0,
            items,
            count,
        };
        Ok(())
    }

    // Commands.

    /// Run a command's steps from `run`.
    pub(crate) fn block<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        run: Run,
    ) -> Result<(), Fail> {
        let end = run.start.saturating_add(run.len);
        let mut i = run.start;
        while i < end {
            let node = *self.p.nodes().get(i as usize).ok_or_else(bad)?;
            self.node(a, cx, i, node.kind, node.end)?;
            self.spend(cx, a.visits())?;
            if node.end <= i {
                return Err(bad());
            }
            i = node.end;
        }
        Ok(())
    }

    fn node<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        id: u32,
        kind: NodeKind,
        end: u32,
    ) -> Result<(), Fail> {
        match kind {
            NodeKind::Require {
                one,
                source,
                guard,
                code,
            } => {
                let found = self.require(a, cx, source, guard)?;
                if found != one {
                    let code = self.s.aborts().get(usize::from(code)).ok_or_else(bad)?.code;
                    return Err(constraint(cx, code));
                }
                Ok(())
            }
            NodeKind::LetSelect { slot, select } => {
                let sel = *self.s.selects().get(select as usize).ok_or_else(bad)?;
                self.let_open(cx, slot, sel.items, sel.count)?;
                self.select(a, cx, select, &mut Out::Let(slot))?;
                Ok(())
            }
            NodeKind::LetWrite { slot } => {
                let dml = id.checked_add(1).ok_or_else(bad)?;
                let node = *self.p.nodes().get(dml as usize).ok_or_else(bad)?;
                let NodeKind::Write(w) = node.kind else {
                    return Err(bad());
                };
                let wp = *self.p.writes().get(w as usize).ok_or_else(bad)?;
                self.let_open(cx, slot, wp.returning, false)?;
                self.write(a, cx, w)
            }
            NodeKind::For { slot, over, .. } => {
                let body = Run {
                    start: id.saturating_add(1),
                    len: end.saturating_sub(id.saturating_add(1)),
                };
                self.for_each(a, cx, slot, over, body)
            }
            NodeKind::Write(w) => self.write(a, cx, w),
            NodeKind::Return { items } => {
                let len = self.encode_items(a, cx, items)?;
                self.result_bytes(a, cx, None, len)
            }
            NodeKind::ReturnRows { slot } => {
                let l = *self.st.lets.get(usize::from(slot)).ok_or_else(bad)?;
                let n = u32::try_from(l.rows).map_err(|_| bad())?;
                self.scr
                    .out
                    .get_mut(..4)
                    .ok_or_else(bad)?
                    .copy_from_slice(&n.to_le_bytes());
                self.result_bytes(a, cx, None, 4)?;
                self.result_bytes(a, cx, Some(l.buf), l.buf.len)
            }
            NodeKind::None => Err(bad()),
        }
    }

    /// Append `len` bytes of `scr.out`, or of an arena span, to the
    /// transaction's result.
    fn result_bytes<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        from: Option<Buf>,
        len: usize,
    ) -> Result<(), Fail> {
        let bytes = match from {
            Some(b) => self.st.arena.get(b.at..b.at.saturating_add(len)),
            None => self.scr.out.get(..len),
        }
        .ok_or_else(bad)?;
        self.st.spent.result_bytes += len as u64;
        self.spend(cx, a.visits())?;
        a.result(bytes)
    }

    /// `require`: whether the source's lookup finds a row.
    fn require<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        source: u32,
        guard: Run,
    ) -> Result<bool, Fail> {
        for k in guard.ids() {
            let g = *self.p.conds().get(k as usize).ok_or_else(bad)?;
            if !self.test(a, cx, g)? {
                return Ok(false);
            }
        }
        let mark = self.st.top;
        let mut w = self.open(a, cx, source)?;
        let r = self.step(a, cx, &mut w);
        self.end(a, &mut w);
        self.st.top = mark;
        r
    }

    fn for_each<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        slot: u16,
        over: Over,
        body: Run,
    ) -> Result<(), Fail> {
        let (param, let_slot, n) = match over {
            Over::Array(p) => match cx.args.get(usize::from(p)) {
                Some(super::ArgRef::Array(x)) => (p, 0, x.len() as u64),
                _ => return Err(bad()),
            },
            Over::Let(l) => {
                let ls = self.st.lets.get(usize::from(l)).ok_or_else(bad)?;
                (u16::MAX, l, ls.rows)
            }
        };
        let mut row = 0usize;
        if param == u16::MAX {
            row = self
                .st
                .lets
                .get(usize::from(let_slot))
                .ok_or_else(bad)?
                .buf
                .at;
        }
        let mark = self.st.top;
        for index in 0..n {
            *self.st.loops.get_mut(usize::from(slot)).ok_or_else(bad)? = super::LoopSlot {
                param,
                let_slot,
                index,
                row,
            };
            // Lets of the body are made again each iteration.
            self.st.top = mark;
            self.block(a, cx, body)?;
            if param == u16::MAX {
                let l = *self.st.lets.get(usize::from(let_slot)).ok_or_else(bad)?;
                row = row.saturating_add(self.let_row_len(l, row)?);
            }
        }
        self.st.top = mark;
        Ok(())
    }

    /// The length of a let's row at `row`.
    pub(crate) fn let_row_len(&self, l: LetSlot, row: usize) -> Result<usize, Fail> {
        if l.count {
            return Ok(4);
        }
        let types = super::eval::item_types(self.s, l.items);
        let n = l.items.len as usize;
        Ok(super::value::decode_item(&self.st.arena, row, types, n, n)?.1)
    }
}
