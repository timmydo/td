//! Statements: a query's select, or a command's steps in order, with
//! their bounds summed, multiplied through `for`, and held to section
//! 18's limits at the construct that crosses one.

use super::path::Clauses;
use super::*;
use td_db_client::schema::{Body as SchemaBody, Conflict, Order, Over as SchemaOver, StepKind, Ty};

impl Planner<'_, '_> {
    pub(super) fn statement_plan(&mut self, i: u16) -> Result<Plan, Error> {
        let st = self
            .s
            .statements()
            .get(usize::from(i))
            .copied()
            .ok_or(self.bad(0))?;
        self.params = st.params;
        self.nregs = 0;
        self.registers = 0;
        self.nlets = 0;
        self.nloops = 0;
        self.live = 0;
        self.peak = 0;
        self.let_base = u32::try_from(self.p.lets.len()).map_err(|_| self.bad(st.at))?;
        let (body, mut bounds) = match st.body {
            SchemaBody::Query(sel) => {
                self.select(sel, Mode::Rows)?;
                let plan = self
                    .p
                    .selects
                    .get(sel as usize)
                    .copied()
                    .ok_or(self.bad(st.at))?;
                let at = self.select_node(sel)?.at;
                self.check(&plan.bounds, at)?;
                if plan.width > FRAME_BODY {
                    return Err(self.err(
                        ErrorKind::Bounds,
                        at,
                        "a query's result row is at most one frame, 256 KiB",
                    ));
                }
                (Body::Query(sel), plan.bounds)
            }
            SchemaBody::Command(run) => {
                let bounds = self.block(run)?;
                (Body::Command(run), bounds)
            }
        };
        bounds.work_bytes = self.peak;
        let lets_end = u32::try_from(self.p.lets.len()).map_err(|_| self.bad(st.at))?;
        Ok(Plan {
            body,
            lets: Run {
                start: self.let_base,
                len: lets_end.saturating_sub(self.let_base),
            },
            loops: self.nloops,
            registers: self.registers,
            bounds,
        })
    }

    /// Hold bounds to section 18's limits, refusing at `at`.
    fn check(&self, b: &Bounds, at: u32) -> Result<(), Error> {
        let over = if b.visits > VISITS_MAX {
            "over 65,536 row visits"
        } else if b.row_writes > ROW_WRITES_MAX {
            "over 4,096 row writes"
        } else if b.tree_ops > TREE_OPS_MAX {
            "over 32,768 tree operations"
        } else if b.log_bytes > LOG_MAX {
            "over 4 MiB of log"
        } else if b.blob_changes > BLOB_CHANGES_MAX {
            "over 64 blob changes"
        } else if b.result_bytes > RESULT_MAX && self.command() {
            "a command's result over 16 KiB"
        } else {
            return Ok(());
        };
        Err(self.err(ErrorKind::Bounds, at, over))
    }

    fn command(&self) -> bool {
        self.statement
            .and_then(|i| self.s.statements().get(usize::from(i)))
            .is_some_and(|st| matches!(st.body, SchemaBody::Command(_)))
    }

    /// A block of steps: their bounds summed, each sum held to the
    /// limits at the step that reaches it.
    fn block(&mut self, run: Run) -> Result<Bounds, Error> {
        let mut total = Bounds::default();
        let end = run.start.saturating_add(run.len);
        let mut i = run.start;
        while i < end {
            let step = self.s.steps().get(i as usize).copied().ok_or(self.bad(0))?;
            let b = self.step(i)?;
            total = total.plus(b);
            self.check(&total, step.at)?;
            if step.end <= i {
                return Err(self.bad(step.at));
            }
            i = step.end;
        }
        Ok(total)
    }

    fn set_node(&mut self, id: u32, kind: NodeKind, bounds: Bounds) -> Result<(), Error> {
        let step = self
            .s
            .steps()
            .get(id as usize)
            .copied()
            .ok_or(self.bad(0))?;
        let node = Node {
            kind,
            at: step.at,
            end: step.end,
            bounds,
        };
        set(&mut self.p.nodes, id, node)
    }

    fn step(&mut self, id: u32) -> Result<Bounds, Error> {
        let step = self
            .s
            .steps()
            .get(id as usize)
            .copied()
            .ok_or(self.bad(0))?;
        let (kind, bounds) = match step.kind {
            StepKind::Require {
                one,
                source,
                filter,
                scan,
                code,
                ..
            } => {
                let clauses = Clauses {
                    filter,
                    order: Order::None,
                    limit: 0,
                    scan,
                };
                let run = Run {
                    start: source,
                    len: 1,
                };
                let chain = self.chain(run, clauses, Mode::First, step.at)?;
                self.pop_regs(chain.base);
                (
                    NodeKind::Require {
                        one,
                        source,
                        guard: chain.guard,
                        code,
                    },
                    chain.bounds,
                )
            }
            StepKind::Let { select, .. } => self.let_step(id, select)?,
            StepKind::For { over, .. } => self.for_step(id, over, step.end)?,
            StepKind::Insert { returning, .. }
            | StepKind::Update { returning, .. }
            | StepKind::Delete { returning, .. } => {
                if returning.len > 0 {
                    return Err(self.err(
                        ErrorKind::Let,
                        step.at,
                        "a write's `returning` is read through a let: `let name = ...`",
                    ));
                }
                let w = self.write(id, None)?;
                let b = self
                    .p
                    .writes
                    .get(w as usize)
                    .map(|w| w.bounds)
                    .unwrap_or_default();
                (NodeKind::Write(w), b)
            }
            StepKind::Return { items, rows } => self.return_step(items, rows, step.at)?,
        };
        self.set_node(id, kind, bounds)?;
        Ok(bounds)
    }

    fn next_slot(&self, n: u16, at: u32) -> Result<u16, Error> {
        n.checked_add(1).map(|_| n).ok_or(self.bad(at))
    }

    fn let_step(&mut self, id: u32, select: Option<u32>) -> Result<(NodeKind, Bounds), Error> {
        let step = self
            .s
            .steps()
            .get(id as usize)
            .copied()
            .ok_or(self.bad(0))?;
        let slot = self.next_slot(self.nlets, step.at)?;
        self.nlets += 1;
        set(&mut self.p.slots, id, slot)?;
        let (kind, bounds, rows, width) = match select {
            Some(sel) => {
                self.select(sel, Mode::Rows)?;
                let plan = self
                    .p
                    .selects
                    .get(sel as usize)
                    .copied()
                    .ok_or(self.bad(step.at))?;
                let mut b = plan.bounds;
                let rows = b.result_rows;
                b.result_rows = 0;
                b.result_bytes = 0;
                (
                    NodeKind::LetSelect { slot, select: sel },
                    b,
                    rows,
                    plan.width,
                )
            }
            None => {
                let dml = id + 1;
                let w = self.write(dml, Some(slot))?;
                let wp = self
                    .p
                    .writes
                    .get(w as usize)
                    .copied()
                    .ok_or(self.bad(step.at))?;
                let mut width = 0u64;
                for i in wp.returning.ids() {
                    let item = self
                        .s
                        .items()
                        .get(i as usize)
                        .copied()
                        .ok_or(self.bad(step.at))?;
                    width += self.item_width(item.expr)?;
                }
                width += u64::from(wp.returning.len).div_ceil(8);
                self.set_node(dml, NodeKind::Write(w), wp.bounds)?;
                (NodeKind::LetWrite { slot }, wp.bounds, wp.rows, width)
            }
        };
        if rows > LET_ROWS {
            return Err(self.err(ErrorKind::Let, step.at, "a let holds at most 1,024 rows"));
        }
        // A let's rows are held for the rest of the statement.
        self.hold(rows.saturating_mul(width), step.at)?;
        put(
            &mut self.p.lets,
            LetPlan {
                step: id,
                rows,
                width,
            },
        )?;
        Ok((kind, bounds))
    }

    fn for_step(
        &mut self,
        id: u32,
        over: SchemaOver,
        end: u32,
    ) -> Result<(NodeKind, Bounds), Error> {
        let step = self
            .s
            .steps()
            .get(id as usize)
            .copied()
            .ok_or(self.bad(0))?;
        let slot = self.next_slot(self.nloops, step.at)?;
        self.nloops += 1;
        set(&mut self.p.slots, id, slot)?;
        let (over, iterations) = match over {
            SchemaOver::Param(p) => {
                let param = self
                    .s
                    .params()
                    .get(self.params.start as usize + usize::from(p))
                    .ok_or(self.bad(step.at))?;
                match param.ty {
                    Ty::Array { len, .. } => (Over::Array(p), u64::from(len)),
                    _ => return Err(self.bad(step.at)),
                }
            }
            SchemaOver::Let(l) => {
                let let_slot = self
                    .p
                    .slots
                    .get(l as usize)
                    .copied()
                    .ok_or(self.bad(step.at))?;
                let rows = self
                    .p
                    .lets
                    .get(self.let_base as usize + usize::from(let_slot))
                    .ok_or(self.bad(step.at))?
                    .rows;
                (Over::Let(let_slot), rows)
            }
            SchemaOver::Unresolved => return Err(self.bad(step.at)),
        };
        let body = Run {
            start: id + 1,
            len: end.saturating_sub(id + 1),
        };
        let once = self.block(body)?;
        let bounds = once.times(iterations);
        self.check(&bounds, step.at)?;
        Ok((
            NodeKind::For {
                slot,
                over,
                iterations,
            },
            bounds,
        ))
    }

    fn return_step(
        &mut self,
        items: Run,
        rows: bool,
        at: u32,
    ) -> Result<(NodeKind, Bounds), Error> {
        if rows {
            let item = self
                .s
                .items()
                .get(items.start as usize)
                .copied()
                .ok_or(self.bad(at))?;
            let step = match self.expr(item.expr)?.res {
                td_db_client::schema::Res::Rows { step } => step,
                _ => return Err(self.bad(at)),
            };
            let slot = self
                .p
                .slots
                .get(step as usize)
                .copied()
                .ok_or(self.bad(at))?;
            let l = self
                .p
                .lets
                .get(self.let_base as usize + usize::from(slot))
                .copied()
                .ok_or(self.bad(at))?;
            let b = Bounds {
                result_rows: l.rows,
                result_bytes: l.rows.saturating_mul(l.width),
                ..Bounds::default()
            };
            self.check(&b, at)?;
            return Ok((NodeKind::ReturnRows { slot }, b));
        }
        let visits = self.items(items)?;
        let mut width = u64::from(items.len).div_ceil(8);
        for i in items.ids() {
            let item = self
                .s
                .items()
                .get(i as usize)
                .copied()
                .ok_or(self.bad(at))?;
            width += self.item_width(item.expr)?;
        }
        let b = Bounds {
            visits,
            result_rows: 1,
            result_bytes: width,
            ..Bounds::default()
        };
        self.check(&b, at)?;
        Ok((NodeKind::Return { items }, b))
    }

    /// Plan an insert, update or delete step into [`Plans::writes`].
    fn write(&mut self, id: u32, into: Option<u16>) -> Result<u32, Error> {
        let step = self
            .s
            .steps()
            .get(id as usize)
            .copied()
            .ok_or(self.bad(0))?;
        let plan = match step.kind {
            StepKind::Insert {
                source,
                values,
                conflict,
                returning,
            } => self.insert_step(source, values, conflict, returning, into, step.at)?,
            StepKind::Update {
                source,
                set,
                bounds,
                returning,
            } => {
                let clauses = Clauses {
                    filter: bounds.filter,
                    order: bounds.order,
                    limit: bounds.limit,
                    scan: bounds.scan,
                };
                self.update(source, set, clauses, returning, into, step.at)?
            }
            StepKind::Delete {
                source,
                bounds,
                returning,
            } => {
                let clauses = Clauses {
                    filter: bounds.filter,
                    order: bounds.order,
                    limit: bounds.limit,
                    scan: bounds.scan,
                };
                self.delete(source, clauses, returning, into, step.at)?
            }
            _ => return Err(self.bad(step.at)),
        };
        put(&mut self.p.writes, plan)
    }

    fn changed(&self, table: u32, run: Run) -> Result<u64, Error> {
        let t = self.s.tables().get(table as usize).ok_or(self.bad(0))?;
        let mut mask = 0u64;
        for i in run.ids() {
            let a = self.s.assigns().get(i as usize).ok_or(self.bad(0))?;
            let bit = a.column.wrapping_sub(t.columns.start);
            mask |= 1u64.checked_shl(bit).unwrap_or(0);
        }
        Ok(mask)
    }

    fn source_table(&self, source: u32) -> Result<u32, Error> {
        Ok(self
            .s
            .sources()
            .get(source as usize)
            .ok_or(self.bad(0))?
            .table)
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_step(
        &mut self,
        source: u32,
        values: Run,
        conflict: Conflict,
        returning: Run,
        into: Option<u16>,
        at: u32,
    ) -> Result<WritePlan, Error> {
        let table = self.source_table(source)?;
        // The values see no row.
        let value_visits = self.assigns(values)?;
        let reg = self.push_regs(
            Run {
                start: source,
                len: 1,
            },
            at,
        )?;
        let r = (|| {
            // The register holds the new row; one entry is encoded at
            // a time.
            self.raise(self.entry(table), at)?;
            let (conflict, changed, conflict_visits) = match conflict {
                Conflict::Abort => (OnConflict::Abort, 0, 0),
                Conflict::Ignore => (OnConflict::Ignore, 0, 0),
                Conflict::Update(set) => {
                    let v = self.assigns(set)?;
                    (OnConflict::Update(set), self.changed(table, set)?, v)
                }
            };
            let returning_visits = self.items(returning)?;
            Ok((conflict, changed, conflict_visits, returning_visits))
        })();
        self.pop_regs(reg);
        let (conflict_plan, changed, conflict_visits, returning_visits) = r?;
        let insert = self
            .p
            .tables
            .get(table as usize)
            .ok_or(self.bad(at))?
            .insert;
        // A conflict found costs the probe, then the conflict's update.
        let on_conflict = match conflict_plan {
            OnConflict::Abort => Bounds::default(),
            OnConflict::Ignore => Bounds::visits(1),
            OnConflict::Update(_) => {
                Bounds::visits(1 + conflict_visits).plus(self.update_row(table, changed)?)
            }
        };
        let bounds = Bounds::visits(value_visits.saturating_add(returning_visits))
            .plus(insert.max(on_conflict));
        Ok(WritePlan {
            kind: WriteKind::Insert,
            table,
            source,
            reg,
            assigns: values,
            conflict: conflict_plan,
            returning,
            into,
            guard: Run::default(),
            changed,
            indexes: self.maintained(table, changed)?,
            rows: 1,
            bounds,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn update(
        &mut self,
        source: u32,
        set: Run,
        clauses: Clauses,
        returning: Run,
        into: Option<u16>,
        at: u32,
    ) -> Result<WritePlan, Error> {
        let table = self.source_table(source)?;
        let run = Run {
            start: source,
            len: 1,
        };
        let chain = self.chain(run, clauses, Mode::Rows, at)?;
        let r = (|| {
            // The new row beside the old, and the entry being encoded.
            self.raise(self.image(table).saturating_add(self.entry(table)), at)?;
            Ok((self.assigns(set)?, self.items(returning)?))
        })();
        self.pop_regs(chain.base);
        let (set_visits, returning_visits) = r?;
        let changed = self.changed(table, set)?;
        let per_row = self
            .update_row(table, changed)?
            .plus(Bounds::visits(set_visits.saturating_add(returning_visits)));
        Ok(WritePlan {
            kind: WriteKind::Update,
            table,
            source,
            reg: chain.base,
            assigns: set,
            conflict: OnConflict::Abort,
            returning,
            into,
            guard: chain.guard,
            changed,
            indexes: self.maintained(table, changed)?,
            rows: chain.rows,
            bounds: chain.bounds.plus(per_row.times(chain.rows)),
        })
    }

    fn delete(
        &mut self,
        source: u32,
        clauses: Clauses,
        returning: Run,
        into: Option<u16>,
        at: u32,
    ) -> Result<WritePlan, Error> {
        let table = self.source_table(source)?;
        let run = Run {
            start: source,
            len: 1,
        };
        let chain = self.chain(run, clauses, Mode::Rows, at)?;
        let r = (|| {
            let (row, _) = self.delete_row(table)?;
            // The entry being encoded, and the cascades' rows.
            self.raise(self.entry(table).saturating_add(row.work_bytes), at)?;
            Ok((self.items(returning)?, row))
        })();
        self.pop_regs(chain.base);
        let (returning_visits, row) = r?;
        let per_row = row.plus(Bounds::visits(returning_visits));
        Ok(WritePlan {
            kind: WriteKind::Delete,
            table,
            source,
            reg: chain.base,
            assigns: Run::default(),
            conflict: OnConflict::Abort,
            returning,
            into,
            guard: chain.guard,
            changed: 0,
            indexes: 0,
            rows: chain.rows,
            bounds: chain.bounds.plus(per_row.times(chain.rows)),
        })
    }
}

/// Rows a let holds (DESIGN.md §18).
const LET_ROWS: u64 = td_db_client::schema::LET_ROWS as u64;
