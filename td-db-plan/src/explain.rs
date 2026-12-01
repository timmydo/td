//! `explain`: a statement's plan as text — each lookup's path, fixed
//! prefix, probes, range and residuals, an `exists`'s own lookups
//! under the expression holding it, each write's duties, and the
//! bounds the executor enforces. It writes to the caller's sink and
//! allocates nothing.

use super::*;
use core::fmt::Write;
use td_db_client::schema::{Expr, IndexKind, StepKind};

struct Explain<'a, 's> {
    s: &'a Schema<'s>,
    p: &'a Plans,
    out: &'a mut dyn Write,
    /// The statement's first let, in [`Plans::lets`].
    lets: u32,
}

fn op_text(op: BinOp) -> &'static str {
    match op {
        BinOp::And => "and",
        BinOp::Or => "or",
        BinOp::Eq => "=",
        BinOp::Ne => "!=",
        BinOp::Lt => "<",
        BinOp::Le => "<=",
        BinOp::Gt => ">",
        BinOp::Ge => ">=",
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Contains => "contains",
    }
}

impl Plans {
    /// Write statement `i`'s plan as text.
    pub fn explain(&self, s: &Schema<'_>, i: u16, out: &mut dyn Write) -> fmt::Result {
        let mut e = Explain {
            s,
            p: self,
            out,
            lets: 0,
        };
        e.statement(i)
    }
}

fn step_name<'s>(s: &Schema<'s>, id: u32) -> &'s str {
    match s.steps().get(id as usize).map(|s| s.kind) {
        Some(StepKind::Let { name, .. }) => s.text(name),
        Some(StepKind::For { var, .. }) => s.text(var),
        _ => "?",
    }
}

impl Explain<'_, '_> {
    /// A bounds line; working memory is the statement's peak, so only
    /// the statement's line shows it.
    fn bounds(&mut self, depth: usize, b: &Bounds) -> fmt::Result {
        self.indent(depth)?;
        write!(
            self.out,
            "bounds: visits {}, row writes {}, tree ops {}, log {} B, blob changes {}, fk checks {}, result {} rows {} B",
            b.visits,
            b.row_writes,
            b.tree_ops,
            b.log_bytes,
            b.blob_changes,
            b.fk_checks,
            b.result_rows,
            b.result_bytes,
        )?;
        if depth == 1 {
            write!(self.out, ", memory {} B", b.work_bytes)?;
        }
        writeln!(self.out)
    }

    fn indent(&mut self, depth: usize) -> fmt::Result {
        for _ in 0..depth {
            self.out.write_str("  ")?;
        }
        Ok(())
    }

    fn statement(&mut self, i: u16) -> fmt::Result {
        let (Some(st), Some(plan)) = (
            self.s.statements().get(usize::from(i)).copied(),
            self.p.plans.get(usize::from(i)).copied(),
        ) else {
            return writeln!(self.out, "no statement {i}");
        };
        let kind = match plan.body {
            Body::Query(_) => "query",
            Body::Command(_) => "command",
        };
        self.lets = plan.lets.start;
        writeln!(self.out, "{kind} {}", self.s.text(st.name))?;
        self.bounds(1, &plan.bounds)?;
        match plan.body {
            Body::Query(sel) => self.select(1, sel),
            Body::Command(run) => self.block(1, run),
        }
    }

    fn select(&mut self, depth: usize, sel: u32) -> fmt::Result {
        let Some(sp) = self.p.selects.get(sel as usize).copied() else {
            return Ok(());
        };
        self.indent(depth)?;
        let what = if sp.count { "count" } else { "select" };
        let mode = match sp.mode {
            Mode::Rows => "",
            Mode::First => ", first row",
        };
        writeln!(
            self.out,
            "{what} ({} items{mode}): rows {}, visits {}",
            sp.items.len, sp.bounds.result_rows, sp.bounds.visits
        )?;
        self.conds(depth + 1, "guard", sp.guard)?;
        for src in sp.sources.ids() {
            self.lookup(depth + 1, src)?;
        }
        self.items(depth + 1, sp.items)
    }

    /// The `exists` lookups of a run of items or assignments.
    fn items(&mut self, depth: usize, run: Run) -> fmt::Result {
        for i in run.ids() {
            if let Some(item) = self.s.items().get(i as usize).copied() {
                self.nested(depth, item.expr)?;
            }
        }
        Ok(())
    }

    fn assigns(&mut self, depth: usize, run: Run) -> fmt::Result {
        for i in run.ids() {
            if let Some(a) = self.s.assigns().get(i as usize).copied() {
                self.nested(depth, a.value)?;
            }
        }
        Ok(())
    }

    /// Each `exists` in expression `id`, with its plan below it. The
    /// tree's height is at most 64, so this recursion is bounded.
    fn nested(&mut self, depth: usize, id: u32) -> fmt::Result {
        let Some(e) = self.s.exprs().get(id as usize).copied() else {
            return Ok(());
        };
        let each = |this: &mut Self, x: u32| this.nested(depth, x);
        match e.kind {
            ExprKind::Exists(sel) => {
                self.indent(depth)?;
                writeln!(self.out, "exists")?;
                self.select(depth + 1, sel)
            }
            ExprKind::Not(x) | ExprKind::Len(x) => each(self, x),
            ExprKind::IsNull { operand, .. } => each(self, operand),
            ExprKind::Binary { left, right, .. } => {
                each(self, left)?;
                each(self, right)
            }
            ExprKind::InParam { operand, array, .. } => {
                each(self, operand)?;
                each(self, array)
            }
            ExprKind::InList { operand, list, .. } => {
                each(self, operand)?;
                self.nested_list(depth, list)
            }
            ExprKind::Row(list) | ExprKind::Coalesce(list) => self.nested_list(depth, list),
            ExprKind::Case { arms, otherwise } => {
                self.nested_list(depth, arms)?;
                match otherwise {
                    Some(o) => each(self, o),
                    None => Ok(()),
                }
            }
            _ => Ok(()),
        }
    }

    fn nested_list(&mut self, depth: usize, list: Run) -> fmt::Result {
        for i in list.ids() {
            if let Some(x) = self.s.lists().get(i as usize).copied() {
                self.nested(depth, x)?;
            }
        }
        Ok(())
    }

    fn conds(&mut self, depth: usize, label: &str, run: Run) -> fmt::Result {
        for k in run.ids() {
            let Some(prog) = self.p.conds.get(k as usize).copied() else {
                continue;
            };
            let Some(program) = self.p.programs.get(prog as usize).copied() else {
                continue;
            };
            self.indent(depth)?;
            write!(self.out, "{label} ")?;
            self.expr(program.expr)?;
            writeln!(self.out)?;
            self.nested(depth + 1, program.expr)?;
        }
        Ok(())
    }

    fn column(&mut self, column: u32) -> fmt::Result {
        match self.s.columns().get(column as usize) {
            Some(c) => self.out.write_str(self.s.text(c.name)),
            None => self.out.write_str("?"),
        }
    }

    fn lookup(&mut self, depth: usize, src: u32) -> fmt::Result {
        let (Some(source), Some(l)) = (
            self.s.sources().get(src as usize).copied(),
            self.p.lookups.get(src as usize).copied(),
        ) else {
            return Ok(());
        };
        self.indent(depth)?;
        write!(self.out, "lookup {}", self.s.text(source.table_name))?;
        if source.alias != source.table_name {
            write!(self.out, " as {}", self.s.text(source.alias))?;
        }
        match l.path {
            Path::Primary => self.out.write_str(" by primary key")?,
            Path::Index(i) => {
                let name = self.s.indexes().get(i as usize).map(|x| x.name);
                write!(
                    self.out,
                    " by index {}",
                    name.map_or("?", |n| self.s.text(n))
                )?;
            }
            Path::Trigram { index, .. } => {
                let name = self.s.indexes().get(index as usize).map(|x| x.name);
                write!(
                    self.out,
                    " by trigram index {}",
                    name.map_or("?", |n| self.s.text(n))
                )?;
            }
        }
        if l.reverse {
            self.out.write_str(", reverse")?;
        }
        if l.unique {
            self.out.write_str(", unique")?;
        }
        if l.probes > 1 {
            write!(self.out, ", {} probes", l.probes)?;
        }
        if l.limit > 0 {
            write!(self.out, ", limit {}", l.limit)?;
        }
        if l.scan > 0 {
            write!(self.out, ", scan {}", l.scan)?;
        }
        writeln!(self.out, ": rows {}, visits {}", l.rows, l.visits)?;
        if l.partial != NONE {
            self.indent(depth + 1)?;
            self.out.write_str("partial ")?;
            self.expr(l.partial)?;
            writeln!(self.out)?;
        }
        for k in l.fixed.ids() {
            let Some(part) = self.p.keys.get(k as usize).copied() else {
                continue;
            };
            self.indent(depth + 1)?;
            self.out.write_str("fix ")?;
            // One column's value, so a row `=` shows a line a column;
            // a list or an array shows its conjunct.
            match part.value {
                KeyValue::One(p) => {
                    self.column(part.column)?;
                    self.out.write_str(" = ")?;
                    let value = self.p.programs.get(p as usize).map_or(NONE, |x| x.expr);
                    self.expr(value)?;
                }
                KeyValue::List(_) | KeyValue::Array(_) => self.expr(part.expr)?,
            }
            writeln!(self.out)?;
        }
        if let Path::Trigram { term, .. } = l.path {
            if let Some(p) = self.p.programs.get(term as usize).copied() {
                self.indent(depth + 1)?;
                self.out.write_str("term ")?;
                self.expr(p.expr)?;
                writeln!(self.out)?;
            }
        }
        for (label, b) in [("from", l.lo), ("to", l.hi)] {
            let kind = match b.kind {
                BoundKind::Open => continue,
                BoundKind::NotNull => "past nulls",
                BoundKind::Inclusive => "inclusive",
                BoundKind::Exclusive => "exclusive",
            };
            self.indent(depth + 1)?;
            write!(self.out, "{label} {kind}")?;
            if b.expr != NONE {
                self.out.write_str(": ")?;
                self.expr(b.expr)?;
            }
            writeln!(self.out)?;
        }
        self.conds(depth + 1, "residual", l.residual)
    }

    fn block(&mut self, depth: usize, run: Run) -> fmt::Result {
        let end = run.start.saturating_add(run.len);
        let mut i = run.start;
        while i < end {
            let Some(node) = self.p.nodes.get(i as usize).copied() else {
                return Ok(());
            };
            self.node(depth, i, &node)?;
            if node.end <= i {
                return Ok(());
            }
            i = node.end;
        }
        Ok(())
    }

    fn node(&mut self, depth: usize, id: u32, node: &Node) -> fmt::Result {
        match node.kind {
            NodeKind::None => Ok(()),
            NodeKind::Require {
                one, source, guard, ..
            } => {
                self.indent(depth)?;
                let code = match self.s.steps().get(id as usize).map(|s| s.kind) {
                    Some(StepKind::Require { code_name, .. }) => self.s.text(code_name),
                    _ => "?",
                };
                writeln!(
                    self.out,
                    "require {} else {code}",
                    if one { "one" } else { "none" }
                )?;
                self.bounds(depth + 1, &node.bounds)?;
                self.conds(depth + 1, "guard", guard)?;
                self.lookup(depth + 1, source)
            }
            NodeKind::LetSelect { select, .. } => {
                self.indent(depth)?;
                writeln!(self.out, "let {} =", step_name(self.s, id))?;
                self.bounds(depth + 1, &node.bounds)?;
                self.select(depth + 1, select)
            }
            NodeKind::LetWrite { .. } => {
                self.indent(depth)?;
                writeln!(self.out, "let {} =", step_name(self.s, id))?;
                match self.p.nodes.get(id as usize + 1).copied() {
                    Some(next) => self.node(depth + 1, id + 1, &next),
                    None => Ok(()),
                }
            }
            NodeKind::For { iterations, .. } => {
                self.indent(depth)?;
                writeln!(
                    self.out,
                    "for {} ({iterations} iterations)",
                    step_name(self.s, id)
                )?;
                self.bounds(depth + 1, &node.bounds)?;
                self.block(
                    depth + 1,
                    Run {
                        start: id + 1,
                        len: node.end.saturating_sub(id + 1),
                    },
                )
            }
            NodeKind::Write(w) => self.write(depth, w, node),
            NodeKind::Return { items } => {
                self.indent(depth)?;
                writeln!(self.out, "return {} items", items.len)?;
                self.items(depth + 1, items)
            }
            NodeKind::ReturnRows { slot } => {
                let step = self
                    .p
                    .lets
                    .get(self.lets as usize + usize::from(slot))
                    .map_or(u32::MAX, |l| l.step);
                self.indent(depth)?;
                writeln!(self.out, "return {}", step_name(self.s, step))
            }
        }
    }

    fn write(&mut self, depth: usize, w: u32, node: &Node) -> fmt::Result {
        let Some(wp) = self.p.writes.get(w as usize).copied() else {
            return Ok(());
        };
        let table = self.s.tables().get(wp.table as usize).map(|t| t.name);
        let kind = match wp.kind {
            WriteKind::Insert => "insert",
            WriteKind::Update => "update",
            WriteKind::Delete => "delete",
        };
        self.indent(depth)?;
        write!(self.out, "{kind} {}", table.map_or("?", |n| self.s.text(n)))?;
        match wp.conflict {
            OnConflict::Abort => {}
            OnConflict::Ignore => self.out.write_str(" on conflict ignore")?,
            OnConflict::Update(_) => self.out.write_str(" on conflict update")?,
        }
        writeln!(self.out, ": rows {}", wp.rows)?;
        self.bounds(depth + 1, &node.bounds)?;
        if wp.changed != 0 {
            self.indent(depth + 1)?;
            self.out.write_str("sets")?;
            if let Some(t) = self.s.tables().get(wp.table as usize).copied() {
                for (k, c) in t.columns.ids().enumerate() {
                    if wp.changed & 1u64.checked_shl(k as u32).unwrap_or(0) != 0 {
                        self.out.write_str(" ")?;
                        self.column(c)?;
                    }
                }
                self.out.write_str("; maintains")?;
                let mut any = false;
                for (k, i) in t.indexes.ids().enumerate() {
                    if wp.indexes & 1u16.checked_shl(k as u32).unwrap_or(0) != 0 {
                        any = true;
                        let name = self.s.indexes().get(i as usize).map(|x| x.name);
                        write!(self.out, " {}", name.map_or("?", |n| self.s.text(n)))?;
                    }
                }
                if !any {
                    self.out.write_str(" no index")?;
                }
            }
            writeln!(self.out)?;
        }
        if wp.kind == WriteKind::Insert {
            self.insert_duties(depth + 1, wp.table)?;
        }
        self.conds(depth + 1, "guard", wp.guard)?;
        if wp.kind != WriteKind::Insert {
            self.lookup(depth + 1, wp.source)?;
        }
        self.assigns(depth + 1, wp.assigns)?;
        if let OnConflict::Update(set) = wp.conflict {
            self.assigns(depth + 1, set)?;
        }
        self.items(depth + 1, wp.returning)
    }

    /// What every inserted row does: the primary key's conflict probe,
    /// each index's entry (a unique one probed first), its checks, a
    /// parent check per foreign key, a link per blob column.
    fn insert_duties(&mut self, depth: usize, table: u32) -> fmt::Result {
        let (Some(t), Some(tp)) = (
            self.s.tables().get(table as usize).copied(),
            self.p.tables.get(table as usize).copied(),
        ) else {
            return Ok(());
        };
        self.indent(depth)?;
        self.out.write_str("probes primary key; entries")?;
        if t.indexes.len == 0 {
            self.out.write_str(" none")?;
        }
        for i in t.indexes.ids() {
            let Some(ix) = self.s.indexes().get(i as usize).copied() else {
                continue;
            };
            write!(self.out, " {}", self.s.text(ix.name))?;
            match ix.kind {
                IndexKind::Unique => self.out.write_str(" (unique, probed)")?,
                IndexKind::Trigram => self.out.write_str(" (trigram)")?,
                IndexKind::Plain => {}
            }
            if ix.filter.is_some() {
                self.out.write_str(" (partial)")?;
            }
        }
        writeln!(
            self.out,
            "; checks {}; parent checks {}; blob links {}",
            tp.checks.len,
            t.foreign.len,
            tp.blobs.count_ones()
        )
    }

    fn list(&mut self, run: Run) -> fmt::Result {
        for (k, i) in run.ids().enumerate() {
            if k > 0 {
                self.out.write_str(", ")?;
            }
            match self.s.lists().get(i as usize).copied() {
                Some(e) => self.expr(e)?,
                None => self.out.write_str("?")?,
            }
        }
        Ok(())
    }

    fn operand(&mut self, id: u32) -> fmt::Result {
        let nested = matches!(
            self.s.exprs().get(id as usize).map(|e| e.kind),
            Some(ExprKind::Binary { .. })
        );
        if nested {
            self.out.write_str("(")?;
            self.expr(id)?;
            self.out.write_str(")")
        } else {
            self.expr(id)
        }
    }

    /// An expression as source-like text.
    fn expr(&mut self, id: u32) -> fmt::Result {
        let Some(e): Option<Expr> = self.s.exprs().get(id as usize).copied() else {
            return self.out.write_str("?");
        };
        match e.kind {
            ExprKind::Int(v) => write!(self.out, "{v}"),
            ExprKind::NegInt(v) => write!(self.out, "-{v}"),
            ExprKind::Str(n) | ExprKind::Bytes(n) => self.out.write_str(self.s.text(n)),
            ExprKind::Bool(b) => write!(self.out, "{b}"),
            ExprKind::Null => self.out.write_str("null"),
            ExprKind::Param(n) => write!(self.out, "${}", self.s.text(n).trim_start_matches('$')),
            ExprKind::Ref { qualifier, name } => {
                if let Some(q) = qualifier {
                    write!(self.out, "{}.", self.s.text(q))?;
                }
                self.out.write_str(self.s.text(name))
            }
            ExprKind::Not(x) => {
                self.out.write_str("not ")?;
                self.operand(x)
            }
            ExprKind::Binary { op, left, right } => {
                self.operand(left)?;
                write!(self.out, " {} ", op_text(op))?;
                self.operand(right)
            }
            ExprKind::IsNull { operand, negated } => {
                self.operand(operand)?;
                self.out
                    .write_str(if negated { " is not null" } else { " is null" })
            }
            ExprKind::InList {
                operand,
                list,
                negated,
            } => {
                self.operand(operand)?;
                self.out
                    .write_str(if negated { " not in (" } else { " in (" })?;
                self.list(list)?;
                self.out.write_str(")")
            }
            ExprKind::InParam {
                operand,
                array,
                negated,
            } => {
                self.operand(operand)?;
                self.out
                    .write_str(if negated { " not in " } else { " in " })?;
                self.expr(array)
            }
            ExprKind::Row(list) => {
                self.out.write_str("(")?;
                self.list(list)?;
                self.out.write_str(")")
            }
            ExprKind::Len(x) => {
                self.out.write_str("len(")?;
                self.expr(x)?;
                self.out.write_str(")")
            }
            ExprKind::Coalesce(list) => {
                self.out.write_str("coalesce(")?;
                self.list(list)?;
                self.out.write_str(")")
            }
            ExprKind::Case { arms, otherwise } => {
                self.out.write_str("case")?;
                for (k, i) in arms.ids().enumerate() {
                    self.out
                        .write_str(if k % 2 == 0 { " when " } else { " then " })?;
                    match self.s.lists().get(i as usize).copied() {
                        Some(x) => self.expr(x)?,
                        None => self.out.write_str("?")?,
                    }
                }
                if let Some(o) = otherwise {
                    self.out.write_str(" else ")?;
                    self.expr(o)?;
                }
                self.out.write_str(" end")
            }
            ExprKind::Now => self.out.write_str("now()"),
            ExprKind::Caller => self.out.write_str("caller()"),
            ExprKind::Exists(_) => self.out.write_str("exists(..)"),
        }
    }
}
