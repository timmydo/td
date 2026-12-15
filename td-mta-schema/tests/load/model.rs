//! The soak's model of committed transactions: a reference store of
//! the same schema, never crashed, that replays every transaction the
//! server acknowledged or a `Resolve` proved, in commit order, each at
//! the store clock it committed at, in td-db's executor. Its state
//! digest is what the recovered store's must equal. Its file lives
//! beside the store, so it scales with the store, not with memory; it
//! is never synced, since it never crashes.

use crate::conn::{arrays, encode_args, Committed, BUDGET_RETRIES};
use std::fs::File;
use std::path::Path;
use td_alloc::Budget;
use td_db::cache::Cache;
use td_db::db::{Db, DbConfig};
use td_db::engine::{Abort, Engine, Outcome, Request, TxnRequest};
use td_db::io::{Clock, FileStorage, IoError, Storage};
use td_db::sim::SimClock;
use td_db::store::CreateOptions;
use td_db_client::schema::{IndexKind, Schema};
use td_db_client::wire::{encode_args as wire_args, Args, BUF};
use td_db_plan::Plans;
use td_db_server::catalog::{Activation, Catalog, Prepared, ADMIN_ROLE};
use td_db_server::exec::{Call, Executor, Upload, MERGE_SLICE};

/// A model commit or merge step answered `Busy` at most this often in
/// a row, a checkpoint run after each.
const BUSY_TRIES: u32 = 16;

/// File storage whose syncs do nothing.
pub struct Unsynced(FileStorage);

impl Storage for Unsynced {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), IoError> {
        self.0.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), IoError> {
        self.0.write_at(buf, offset)
    }
    fn sync(&self) -> Result<(), IoError> {
        Ok(())
    }
    fn size(&self) -> Result<u64, IoError> {
        self.0.size()
    }
    fn extend_to(&self, new_size: u64) -> Result<(), IoError> {
        self.0.extend_to(new_size)
    }
}

type MDb<'a> = Db<&'a Unsynced, &'a SimClock>;
type MEngine<'a> = Engine<'a, &'a Unsynced, &'a SimClock>;

pub struct Model<'a> {
    s: &'a Schema<'a>,
    cat: &'a Catalog,
    ex: Executor<'a>,
    db: &'a MDb<'a>,
    e: MEngine<'a>,
    clock: &'a SimClock,
    budget: &'a Budget,
    pub applied: u64,
    last_seq: u64,
    buf: Vec<u8>,
}

/// Run `f` with a fresh reference store of `size` bytes at `path`.
pub fn with_model<R>(
    path: &Path,
    src: &str,
    size: u64,
    f: impl FnOnce(&mut Model<'_>) -> R,
) -> Result<R, String> {
    let budget = Budget::new(512 << 20).map_err(|_| "budget".to_string())?;
    let s = Schema::parse(src.as_bytes(), &budget).map_err(|e| format!("schema: {e}"))?;
    let p = Plans::new(&s, &budget).map_err(|e| format!("plans: {e}"))?;
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let storage = Unsynced(FileStorage::with_size(file, 0).map_err(|e| format!("{e}"))?);
    let clock = SimClock::new(1_000);
    let db = Db::new(
        Cache::new(&budget, &storage, 4096).map_err(|e| format!("cache: {e}"))?,
        &clock,
        &DbConfig::default(),
    )
    .map_err(|e| format!("db: {e}"))?;
    let opts = CreateOptions {
        size,
        log_bytes: td_db_server::file::default_log(size),
        store_id: [7; 16],
        store_epoch: [8; 16],
        now_ms: 1_000,
    };
    let mut e = Engine::create(&db, &opts).map_err(|e| format!("create: {e}"))?;
    let cat = bootstrap(&mut e, &s, &budget)?;
    let ex = Executor::new(&s, &p, &cat, &[0; 32], &budget).map_err(|e| format!("{e:?}"))?;
    let mut m = Model {
        s: &s,
        cat: &cat,
        ex,
        db: &db,
        e,
        clock: &clock,
        budget: &budget,
        applied: 0,
        last_seq: 0,
        buf: Vec::new(),
    };
    Ok(f(&mut m))
}

/// The schema activated as the store's first version, as `create`
/// does, and its catalog read back bound.
fn bootstrap(e: &mut MEngine<'_>, s: &Schema<'_>, b: &Budget) -> Result<Catalog, String> {
    let first = Prepared::first(s, b).map_err(|e| format!("{e:?}"))?;
    let act = Activation {
        next: &first,
        source: s.source(),
    };
    let request = act.request();
    let r = TxnRequest {
        role: ADMIN_ROLE,
        op_id: [0; 16],
        epoch: e.superblock().store_epoch,
        expires_ms: 3_600_000,
        schema_version: s.version(),
        statements: &[],
        request: &request,
        deadline_ns: u64::MAX,
        program: &act,
    };
    let o = e
        .run_group(&[Request::Txn(r)])
        .map_err(|e| format!("{e}"))?;
    if !matches!(o.results(), [Outcome::Committed(_)]) {
        return Err(format!("activation: {:?}", o.results()));
    }
    let snap = e.snapshot().map_err(|e| format!("{e}"))?;
    let mut src = td_alloc::BudgetVec::new(b).map_err(|_| "budget".to_string())?;
    let mut cat = Catalog::read(&snap, &mut src, b).map_err(|e| format!("{e:?}"))?;
    cat.bind(s, b).map_err(|e| format!("{e:?}"))?;
    Ok(cat)
}

impl Model<'_> {
    /// Replay one committed transaction: it must commit here too.
    pub fn apply(&mut self, c: &Committed) -> Result<(), String> {
        if c.seq <= self.last_seq {
            return Err(format!(
                "commit {} replayed after commit {}",
                c.seq, self.last_seq
            ));
        }
        self.last_seq = c.seq;
        self.clock.set_wall_ms(c.now_ms);
        // `Busy` asks for a checkpoint, which the model has no thread
        // to run: it runs one and tries again, its uploads made anew.
        let mut busy = 0;
        while !self.attempt(c)? {
            busy += 1;
            if busy > BUSY_TRIES {
                return Err(format!(
                    "the model's commit {} answered Busy {busy} times",
                    c.seq
                ));
            }
            self.e
                .checkpoint()
                .map_err(|e| format!("checkpoint: {e}"))?;
        }
        self.applied += 1;
        if c.txn.calls.iter().any(|(n, _)| *n == "search_put") {
            self.merge()?;
        }
        Ok(())
    }

    /// One try of `c`: true once committed, false on `Busy`, its
    /// tickets dropped on return.
    fn attempt(&mut self, c: &Committed) -> Result<bool, String> {
        if self.e.needs_checkpoint() {
            self.e
                .checkpoint()
                .map_err(|e| format!("checkpoint: {e}"))?;
        }
        let mut ids = Vec::new();
        let mut tickets = Vec::new();
        for b in &c.txn.blobs {
            let mut data = std::mem::take(&mut self.buf);
            b.bytes(&mut data);
            let id = td_db::checksum::sha256(&data);
            let mut up = match self.db.begin_upload(data.len() as u64, &id, 3_600_000) {
                Ok(up) => up,
                Err(td_db::error::Error::Busy(_)) => {
                    self.buf = data;
                    return Ok(false);
                }
                Err(e) => return Err(format!("upload: {e}")),
            };
            for frame in data.chunks(64 << 10) {
                up.write(frame).map_err(|e| format!("upload: {e}"))?;
            }
            tickets.push(up.end().map_err(|e| format!("upload: {e}"))?);
            ids.push(id);
            self.buf = data;
        }
        let uploads: Vec<Upload<'_>> = tickets
            .iter()
            .map(|t| Upload {
                add: t.add(),
                trigrams: None,
            })
            .collect();
        let mut sts = Vec::new();
        let mut bytes = Vec::new();
        for (name, a) in &c.txn.calls {
            let st = self
                .s
                .statement(name)
                .ok_or_else(|| format!("no statement {name}"))?;
            let arr = arrays(a, &ids);
            let args = encode_args(a, &arr, &ids);
            let range = self.s.statements()[usize::from(st)].params.range();
            let mut buf = vec![0u8; BUF];
            let n = wire_args(&mut buf, &self.s.params()[range], &args)
                .map_err(|e| format!("{name}: {e:?}"))?;
            buf.truncate(n);
            sts.push(st);
            bytes.push(buf);
        }
        let mut calls = Vec::new();
        for (st, b) in sts.iter().zip(&bytes) {
            let range = self.s.statements()[usize::from(*st)].params.range();
            calls.push(Call {
                statement: *st,
                args: Args::parse(&self.s.params()[range], b).map_err(|e| format!("{e:?}"))?,
                uploads: &uploads,
            });
        }
        let statements: Vec<u32> = sts
            .iter()
            .map(|st| self.cat.statements()[usize::from(*st)])
            .collect();
        let request = bytes.concat();
        let role = c.txn.role.name();
        let role_id = self.cat.roles()[usize::from(self.s.role(role).unwrap_or(0))];
        let epoch = self.e.superblock().store_epoch;
        let prog = self.ex.command(role, &calls);
        let r = TxnRequest {
            role: role_id,
            op_id: [0; 16],
            epoch,
            expires_ms: c.now_ms as u64 + 3_600_000,
            schema_version: self.s.version(),
            statements: &statements,
            request: &request,
            deadline_ns: u64::MAX,
            program: &prog,
        };
        // Run again after `ReadBudget`, as a client resends it: the pages
        // its cache misses loaded stay (td-db DESIGN.md §12).
        let mut tries = 0;
        loop {
            let o = match self.e.run_group(&[Request::Txn(r)]) {
                Ok(o) => o,
                Err(td_db::error::Error::Busy(_)) => return Ok(false),
                Err(e) => return Err(format!("{e}")),
            };
            match o.results() {
                [Outcome::Committed(_)] => return Ok(true),
                [Outcome::Rejected(td_db::error::Error::Busy(_))] => return Ok(false),
                [Outcome::Aborted(Abort::ReadBudget { .. })] if tries < BUDGET_RETRIES => {
                    tries += 1
                }
                r => {
                    return Err(format!(
                        "the model refused commit {} ({}): {r:?}",
                        c.seq,
                        c.txn.calls.first().map_or("", |c| c.0)
                    ))
                }
            }
        }
    }

    /// Merge trigram rows as the server's writer does between groups,
    /// so the model's inserts are never refused for pending rows. As
    /// the writer paces it, a step's slice halves on `Budget`,
    /// `ReadBudget` or `Footprint` and doubles back after a commit.
    /// A `Busy` step runs again after
    /// a checkpoint. Each step is tried a bounded number of times.
    fn merge(&mut self) -> Result<(), String> {
        let trigram: Vec<u32> = (0..self.s.indexes().len())
            .filter(|i| self.s.indexes()[*i].kind == IndexKind::Trigram)
            .map(|i| i as u32)
            .collect();
        for i in trigram {
            let mut slice = MERGE_SLICE;
            let mut tries = 0;
            loop {
                if self.e.needs_checkpoint() {
                    self.e
                        .checkpoint()
                        .map_err(|e| format!("checkpoint: {e}"))?;
                }
                let snap = self.e.snapshot().map_err(|e| format!("{e}"))?;
                let st = self
                    .ex
                    .trigram_state(&snap, i)
                    .map_err(|e| format!("{e:?}"))?;
                drop(snap);
                if !st.needs_merge() {
                    break;
                }
                let epoch = self.e.superblock().store_epoch;
                let p = self.ex.trigram_merge(i, slice);
                let r = TxnRequest {
                    role: ADMIN_ROLE,
                    op_id: [0; 16],
                    epoch,
                    expires_ms: self.clock.wall_ms() as u64 + 3_600_000,
                    schema_version: self.s.version(),
                    statements: &[],
                    request: &[],
                    deadline_ns: u64::MAX,
                    program: &p,
                };
                let busy = match self.e.run_group(&[Request::Txn(r)]) {
                    Err(td_db::error::Error::Busy(_)) => true,
                    Err(e) => return Err(format!("a model merge: {e}")),
                    Ok(o) => match o.results() {
                        [Outcome::Committed(_)] => {
                            slice = slice.saturating_mul(2).min(MERGE_SLICE);
                            tries = 0;
                            continue;
                        }
                        [Outcome::Rejected(td_db::error::Error::Busy(_))] => true,
                        [Outcome::Aborted(
                            Abort::Budget { .. }
                            | Abort::ReadBudget { .. }
                            | Abort::Footprint { .. },
                        )] => {
                            slice = (slice / 2).max(1);
                            false
                        }
                        r => return Err(format!("a model merge: {r:?}")),
                    },
                };
                tries += 1;
                if tries > BUDGET_RETRIES + BUSY_TRIES {
                    return Err(format!("a model merge step failed {tries} times running"));
                }
                if busy {
                    self.e
                        .checkpoint()
                        .map_err(|e| format!("checkpoint: {e}"))?;
                }
            }
        }
        Ok(())
    }

    /// The model's state digest (td-db DESIGN.md §17).
    pub fn digest(&mut self) -> Result<[u8; 32], String> {
        let snap = self.e.snapshot().map_err(|e| format!("{e}"))?;
        self.ex
            .state_digest(&snap, self.budget)
            .map_err(|e| format!("{e:?}"))
    }
}
