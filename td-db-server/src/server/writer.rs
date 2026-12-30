//! The writer thread (DESIGN.md §12, §16): it takes the queued requests
//! of up to 64 connections, runs them as one engine call through its own
//! executor, answers each into its connection's buffer and posts it;
//! between groups it runs one maintenance step, in the order §12, §14
//! and §15 give: a checkpoint when due, the pending migration's next
//! work, receipts past their horizon, then each trigram index's merge
//! before its vacuum. A step aborted `Budget`, `ReadBudget` or `Footprint`
//! runs again with half its slice. A failure at the smallest slice
//! backs off. Admin requests run
//! here one at a time: a checkpoint, the last `Prepare` frame,
//! `Activate`'s begin, cancel and activation, and `Grow`. Before each
//! maintenance step it calls the engine's growth step and logs what
//! the growth did (DESIGN.md §16, "Growth"); each pass ends by telling
//! the requests held for room whether to ask again (`room.rs`).

use super::admin::{self as adm, Body};
use super::answer;
use super::growlog::{left, pack, unpack, Left, Say, Seen};
use super::serve::SCHEMA_BYTES;
use super::{
    encode, lock, End, Gen, Hold, HoldKind, Hub, Posted, SEngine, Slot, GROW_AT_MAX, GROW_FILLING,
    GROW_IDLE, GROW_OFF, GROW_WAITING, TICK,
};
use crate::catalog::{Activation, Begin, Cancel, Pending, Prepared, SourceError, ADMIN_ROLE};
use crate::exec::{
    Builder, Call, Executor, Maintain, Upload, Work, BUILD_SLICE, MERGE_SLICE, VACUUM_SLICE,
};
use crate::file;
use std::cell::RefCell;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use td_alloc::{Budget, BudgetVec};
use td_db::blob::MAX_UPLOADS;
use td_db::engine::{
    Abort, Grow, GrowState, Lacked, Outcome, Request, ResolveRequest, TxnRequest, Why,
};
use td_db::error::Error;
use td_db::io::Clock;
use td_db::layout::BLOCK64;
use td_db::superblock::FLAG_BARRIER;
use td_db::txn::{Program, Stop, Tx};
use td_db_client::schema::{IndexKind, Schema};
use td_db_client::wire::{
    Admin, Answer, ArgRef, Args, Calls, Head, Kind, Request as WRequest, CALLS_MAX, HEAD,
};
use td_db_plan::Plans;

const GROUP: usize = 64;
/// Receipts are looked at for maintenance at most this often when idle.
const RECEIPTS_EVERY: Duration = Duration::from_secs(1);
/// A maintenance kind that cannot progress waits this long to try again.
const BACKOFF: Duration = Duration::from_secs(1);
/// Dead role ids passed to one receipt maintenance step.
const DEAD_ROLES: usize = 64;
/// An admin transaction's expiry, from now.
const ADMIN_EXPIRY_MS: u64 = 3_600_000;
/// What one executor of a schema may take: a `Prepare` whose executor
/// does not fit is refused, so that no activation leaves a server that
/// cannot start its pool (DESIGN.md §10).
pub(crate) const EXEC_BYTES: usize = 8 << 20;

/// Set by a test to make the next `Builder::new` fail.
#[cfg(test)]
pub(crate) static FAIL_BUILDER: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Set by a test to fail the generation at the writer's next pass, the
/// server failing a while after the generation ends: so a connection
/// sees it ending, not failed, and leaves its slot's state to the end.
#[cfg(test)]
pub(crate) static FAIL_GENERATION: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Set by a test to fail the generation once a request is queued, as the
/// store failing before that one runs would: reset when the writer,
/// between two passes, waits for it.
#[cfg(test)]
pub(crate) static FAIL_QUEUED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// What a pass of the writer's loop ended with.
enum Step {
    End(End),
    /// A `Prepare`'s last frame from this slot: parse its source.
    Prepare(u16),
    /// The prepared migration is gone: cancelled or failed.
    Cleared,
}

/// A prepared migration: its schema, plans and catalog, and its builder
/// once begun.
struct Pend<'p> {
    s2: &'p Schema<'p>,
    p2: &'p Plans,
    next: &'p Prepared,
    builder: Option<Builder<'p>>,
}

pub(crate) struct Writer<'a, 'c, 'd, 's> {
    hub: &'a Hub<'d>,
    engine: &'a mut SEngine<'d>,
    gen: &'a Gen<'s>,
    slots: &'a [Mutex<Slot<'c, 'd>>],
    /// The writer's executor: every group's commands and trigram
    /// maintenance run on it in turn.
    exec: Option<Executor<'s>>,
    budget: &'a Budget,
    /// The digest of the migration the store has pending, whatever is
    /// prepared here.
    pending: Option<[u8; 32]>,
    merge_slice: u32,
    vacuum_slice: u32,
    build_slice: u32,
    /// Maintenance may have work: set by a commit, cleared by a pass
    /// that found none.
    due: bool,
    receipts_at: Instant,
    /// Dead roles' receipts were found gone: not looked for again this
    /// generation.
    dead_done: bool,
    /// Migration work, and trigram work, that could not progress.
    build_backoff: Option<Instant>,
    trigram_backoff: Option<Instant>,
}

/// The growth as `Stats` names it: its state and target, in blocks.
fn growth_state(hub: &Hub<'_>, engine: &SEngine<'_>) -> (u8, u64) {
    let published = engine.superblock().block_count;
    match engine.grow_state() {
        _ if hub.cfg.max_size == 0 => (GROW_OFF, 0),
        GrowState::Filling { target } => (GROW_FILLING, target),
        GrowState::Waiting { target, .. } => (GROW_WAITING, target.unwrap_or(0)),
        GrowState::Idle
            if published.saturating_add(engine.least_growth()) > engine.max_blocks() =>
        {
            (GROW_AT_MAX, 0)
        }
        GrowState::Idle => (GROW_IDLE, 0),
    }
}

/// Publish the growth's figures for `Stats`: the maximum, the state,
/// the target and the bytes filled, from which `Stats` takes what is
/// past its own reading of the size.
pub(super) fn observe(hub: &Hub<'_>, engine: &SEngine<'_>) {
    let o = &hub.engine;
    let r = Ordering::Relaxed;
    let (state, target) = growth_state(hub, engine);
    let filled = engine
        .superblock()
        .block_count
        .saturating_add(engine.unpublished().unwrap_or(0));
    o.size_max
        .store(engine.max_blocks().saturating_mul(BLOCK64), r);
    // Release: a reading of this state finds `grows` counted before it.
    o.growth.store(pack(state, target), Ordering::Release);
    o.grow_filled.store(filled.saturating_mul(BLOCK64), r);
}

/// The decoded request of a queued slot.
fn request<'x>(gen: &'x Gen<'_>, buf: &'x [u8]) -> Option<WRequest<'x>> {
    let head = Head::parse(buf.get(..HEAD)?).ok()?;
    let body = buf.get(HEAD..HEAD.checked_add(head.body)?)?;
    WRequest::decode(head, body, gen.s).ok()
}

/// A connection's answer, encoded into its buffer.
fn reply(slot: &mut Slot<'_, '_>, a: &Answer<'_>) {
    let c = &mut slot.conn.st;
    c.out_len = encode(&mut c.out, a);
}

fn status(slot: &mut Slot<'_, '_>, body: &[u8]) {
    reply(slot, &Answer::Status(body));
}

fn refuse(slot: &mut Slot<'_, '_>, message: &str) {
    let mut b = [0u8; 260];
    let n = adm::refused(&mut b, message);
    status(slot, b.get(..n).unwrap_or_default());
}

/// Why an admin transaction did not commit, as a refusal's message.
fn outcome_message(o: &Outcome) -> &'static str {
    match o {
        Outcome::Committed(_) => "committed",
        Outcome::Aborted(Abort::SchemaChanged) => "the schema changed",
        Outcome::Aborted(Abort::Budget { .. }) => "a bound",
        Outcome::Aborted(Abort::ReadBudget { .. }) => "storage read budget",
        Outcome::Aborted(Abort::Footprint { .. }) => "transaction exceeds read or write limits",
        Outcome::Aborted(Abort::Constraint { .. }) => "a constraint",
        Outcome::Aborted(_) => "aborted",
        Outcome::Rejected(Error::Invalid(m)) => m,
        Outcome::Rejected(Error::Busy(m)) => m,
        Outcome::Rejected(Error::Space) => "no space",
        Outcome::Rejected(_) => "the store refused it",
        Outcome::Absent | Outcome::Forgotten => "no outcome",
    }
}

fn work_name(w: &Work) -> &'static str {
    match w {
        Work::Merge(_) => "a trigram merge is due",
        Work::Build => "its builds are not done",
        Work::Program => "its program has not run",
        Work::Ready => "ready",
        Work::Failed(_) => "it failed: cancel it",
    }
}

fn builder<'p>(
    s2: &'p Schema<'p>,
    p2: &'p Plans,
    next: &'p Prepared,
    key: &[u8; 32],
    budget: &Budget,
) -> Option<Builder<'p>> {
    #[cfg(test)]
    if FAIL_BUILDER.swap(false, Ordering::SeqCst) {
        return None;
    }
    Builder::new(s2, p2, next, key, budget).ok()
}

/// One member's commands on the writer's one executor, borrowed in turn
/// as the engine runs the group's programs one after another.
struct Shared<'x, 's> {
    exec: &'x RefCell<&'x mut Executor<'s>>,
    hook: &'x RefCell<Option<&'x mut dyn Maintain>>,
    caller: &'x str,
    calls: &'x Calls<'x>,
    uploads: &'x [Upload<'x>],
    /// The group's one table of calls, which each member fills as it
    /// runs: members run one at a time, and a table each would put
    /// 64 × 520 calls, 5.8 MiB, on the writer's stack.
    table: &'x RefCell<[Call<'x>; CALLS_MAX]>,
}

impl Program for Shared<'_, '_> {
    fn run(&self, tx: &mut Tx<'_>) -> Result<(), Stop> {
        let running = || Stop::Error(Error::Invalid("the executor is running"));
        let mut e = self.exec.try_borrow_mut().map_err(|_| running())?;
        let mut h = self.hook.try_borrow_mut().map_err(|_| running())?;
        let mut table = self.table.try_borrow_mut().map_err(|_| running())?;
        let mut n = 0;
        for (d, c) in table.iter_mut().zip(self.calls.iter()) {
            *d = Call {
                statement: c.statement,
                args: c.args,
                uploads: self.uploads,
            };
            n += 1;
        }
        // The request decoded whole when it was read.
        if n != self.calls.len() {
            return Err(Stop::Error(Error::Invalid("a call that does not decode")));
        }
        let calls = table.get(..n).unwrap_or_default();
        match h.as_deref_mut() {
            Some(hook) => e.command_building(self.caller, calls, hook).run(tx),
            None => e.command(self.caller, calls).run(tx),
        }
    }
}

impl<'a, 'c, 'd, 's> Writer<'a, 'c, 'd, 's> {
    pub(crate) fn new(
        hub: &'a Hub<'d>,
        engine: &'a mut SEngine<'d>,
        gen: &'a Gen<'s>,
        slots: &'a [Mutex<Slot<'c, 'd>>],
        exec: Option<Executor<'s>>,
        budget: &'a Budget,
    ) -> Self {
        Self {
            hub,
            engine,
            gen,
            slots,
            exec,
            budget,
            pending: None,
            merge_slice: MERGE_SLICE,
            vacuum_slice: VACUUM_SLICE,
            build_slice: BUILD_SLICE,
            due: true,
            receipts_at: Instant::now(),
            dead_done: false,
            build_backoff: None,
            trigram_backoff: None,
        }
    }

    fn slot(&self, i: u16) -> Option<MutexGuard<'a, Slot<'c, 'd>>> {
        self.slots.get(usize::from(i)).map(lock)
    }

    fn post(&self, i: u16) {
        self.post_as(i, Posted::Answer);
    }

    fn post_as(&self, i: u16, posted: Posted) {
        if let Some(m) = self.hub.mail.get(usize::from(i)) {
            m.post(posted);
        }
    }

    /// Serve until the generation ends. `src` holds a pending
    /// migration's source when `pending` is the store's.
    pub(crate) fn run(mut self, mut src: BudgetVec<u8>, pending: Option<Pending>) -> End {
        self.pending = pending.map(|p| p.digest);
        let mut have = pending.is_some();
        let mut answer_to: Option<u16> = None;
        let mut resumed = pending;
        loop {
            let step = if have {
                self.with_source(src.as_slice(), resumed.take(), answer_to.take())
            } else {
                self.unprepared();
                self.serve(None)
            };
            match step {
                Step::End(e) => return self.finish(e),
                Step::Cleared => have = false,
                Step::Prepare(i) => {
                    have = false;
                    let Some(mut g) = self.slot(i) else {
                        continue;
                    };
                    src.clear();
                    let copied = src.try_extend_from_slice(g.conn.st.source.as_slice());
                    g.conn.st.source.clear();
                    match copied {
                        Ok(()) => {
                            have = true;
                            answer_to = Some(i);
                        }
                        Err(_) => refuse(&mut g, "the server's memory"),
                    }
                    drop(g);
                    if !have {
                        // Before it hears so: it may ask for `Stats` next.
                        self.unprepared();
                        self.post(i);
                    }
                }
            }
        }
    }

    /// End the generation: close the queue and answer what is queued.
    fn finish(self, e: End) -> End {
        self.hub.end_generation();
        #[cfg(test)]
        if e == End::Failed && self.hub.watched() && FAIL_GENERATION.swap(false, Ordering::SeqCst) {
            std::thread::sleep(super::TICK * 4);
        }
        let mut idx = [0u16; GROUP];
        loop {
            let n = self.hub.queue.pop(&mut idx, Duration::ZERO, &|_| 0);
            if n == 0 {
                break;
            }
            for &i in idx.get(..n).unwrap_or_default() {
                if let Some(mut g) = self.slot(i) {
                    let txn = {
                        let c = &*g.conn;
                        c.inbuf
                            .as_slice()
                            .get(..HEAD)
                            .and_then(|h| Head::parse(h).ok())
                            .is_some_and(|h| h.kind == Kind::Txn)
                    };
                    let a = match e {
                        // A transaction is the old schema's; the rest wait
                        // for the next generation.
                        End::Swap if txn => Answer::SchemaChanged,
                        End::Swap => Answer::Busy("the schema is changing"),
                        End::Stop => Answer::Busy("the server is stopping"),
                        End::Failed => Answer::Fatal("store"),
                    };
                    reply(&mut g, &a);
                }
                self.post(i);
            }
        }
        if e == End::Failed {
            self.hub.fail();
        }
        e
    }

    /// Parse a prepared source, answer the admin who sent it, and
    /// serve with it prepared (or begun, resuming `pending`).
    fn with_source(
        &mut self,
        src: &[u8],
        pending: Option<Pending>,
        answer_to: Option<u16>,
    ) -> Step {
        let fail = |w: &mut Self, m: &str| -> Step {
            if let Some(i) = answer_to {
                w.unprepared();
                if let Some(mut g) = w.slot(i) {
                    refuse(&mut g, m);
                }
                w.post(i);
            } else {
                // A pending migration this server cannot resume: the
                // store keeps it, writes are `Busy`, and the admin's
                // cancel ends it from the store's record.
                w.hub.engine.migration.store(4, Ordering::Relaxed);
                w.hub
                    .log
                    .line(format_args!("the pending migration: {m}; cancel it"));
            }
            Step::Cleared
        };
        // Within what the next generation gives a schema, its source,
        // tree, plans and catalog, or it could not start once activated.
        let Ok(sb) = self.budget.child(SCHEMA_BYTES.saturating_sub(src.len())) else {
            return fail(self, "the server's memory");
        };
        // A refusal names the step, kind, place and message.
        let mut text = [0u8; 255];
        let s2 = match Schema::parse(src, &sb) {
            Ok(s) => s,
            Err(e) => {
                let e = SourceError::Parse(e);
                return fail(
                    self,
                    adm::message(&mut text, format_args!("the source {e}")),
                );
            }
        };
        let p2 = match Plans::new(&s2, &sb) {
            Ok(p) => p,
            Err(e) => {
                let e = SourceError::Plan(e);
                return fail(
                    self,
                    adm::message(&mut text, format_args!("the source {e}")),
                );
            }
        };
        let next = match (self.gen.cat, &pending) {
            (None, _) => Prepared::first(&s2, &sb),
            (Some(c), None) => Prepared::next(c, self.gen.s, &s2, &sb),
            (Some(c), Some(p)) => Prepared::resume(c, self.gen.s, &s2, p, &sb),
        };
        let next = match next {
            Ok(n) => n,
            Err(e) => return fail(self, adm::message(&mut text, format_args!("{e}"))),
        };
        // Its executor must fit the pool's share, or the server could
        // not start once it activates.
        let fits =
            self.budget.child(EXEC_BYTES).ok().is_some_and(|b| {
                Executor::new(&s2, &p2, next.catalog(), &self.hub.key, &b).is_ok()
            });
        if !fits {
            return fail(self, "the new schema's executor is past its 8 MiB");
        }
        let built = match pending {
            Some(_) => match builder(&s2, &p2, &next, &self.hub.key, self.budget) {
                Some(b) => Some(b),
                None => return fail(self, "the builder's memory"),
            },
            None => None,
        };
        let begun = built.is_some();
        if begun {
            let left = self.hub.db.snapshot().and_then(|s| next.left(&s2, &s));
            self.began(left.map_or(0, |l| l.rows));
        }
        let state = &self.hub.engine.migration;
        if begun {
            state.store(2, Ordering::Relaxed);
        } else if state.load(Ordering::Relaxed) != 5 {
            // Once refused it stays so until it begins, or whoever asks
            // again and again would read in between that it was not.
            state.store(1, Ordering::Relaxed);
        }
        if let Some(i) = answer_to {
            if let Some(mut g) = self.slot(i) {
                let mut b = [0u8; 128];
                let mut w = Body::ok(&mut b);
                w.u8(u8::from(next.build().is_some()));
                w.u64(next.catalog().version());
                for x in adm::changes_words(&next.changes()) {
                    w.u32(x);
                }
                let n = w.len();
                status(&mut g, b.get(..n).unwrap_or_default());
            }
            self.post(i);
        }
        let mut pend = Pend {
            s2: &s2,
            p2: &p2,
            next: &next,
            builder: built,
        };
        let step = self.serve(Some(&mut pend));
        // One prepared anew takes the place of this one: until it has, or
        // is refused, what is said of this one holds.
        if !matches!(step, Step::Prepare(_)) {
            self.unprepared();
        }
        step
    }

    /// What is prepared was asked to begin, or to activate at once, and did
    /// not.
    fn refused(&self) {
        if self.pending.is_none() {
            self.hub.engine.migration.store(5, Ordering::Relaxed);
        }
    }

    /// Nothing is prepared any more, unless the store has one pending.
    fn unprepared(&self) {
        if self.pending.is_none() {
            self.hub.engine.migration.store(0, Ordering::Relaxed);
            self.hub.engine.migration_short.store(0, Ordering::Relaxed);
        }
    }

    /// A migration began, or this server took it up, with `rows` rows to
    /// read.
    fn began(&self, rows: u64) {
        let e = &self.hub.engine;
        e.migration_rows.store(0, Ordering::Relaxed);
        e.migration_rows_most.store(rows, Ordering::Relaxed);
        self.hub.moved();
    }

    /// The bytes ordinary writes can still take once the store has grown
    /// as far as its maximum and its filesystem allow.
    fn room(&self) -> Result<u64, Error> {
        let s = self.hub.db.space()?;
        let grow = self.engine.max_blocks().saturating_sub(s.size);
        let disk = file::disk_free(self.hub.db.cache().storage().file());
        let usable = s.usable().saturating_mul(BLOCK64);
        Ok(usable.saturating_add(grow.saturating_mul(BLOCK64).min(disk)))
    }

    /// The writer's loop over one prepared migration, or none.
    fn serve(&mut self, mut pend: Option<&mut Pend<'_>>) -> Step {
        let mut idx = [0u16; GROUP];
        let admins = self.hub.cfg.connections as usize;
        loop {
            if self.hub.failed() || self.engine.failed() {
                return Step::End(End::Failed);
            }
            #[cfg(test)]
            if self.hub.watched() && FAIL_GENERATION.load(Ordering::SeqCst) {
                return Step::End(End::Failed);
            }
            #[cfg(test)]
            if self.hub.watched() && FAIL_QUEUED.swap(false, Ordering::SeqCst) {
                while self.hub.queue.is_empty() && self.hub.running() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                return Step::End(End::Failed);
            }
            if self.hub.running() && !self.hub.db.clock().in_step() {
                self.hub
                    .log
                    .line(format_args!("the wall clock jumped ahead: stopping"));
                self.hub.request_stop();
            }
            if self.hub.stopping() {
                return Step::End(self.stop());
            }
            let building = pend.as_ref().is_some_and(|p| p.builder.is_some());
            let room = if building { 1 } else { GROUP };
            let wait = if self.due {
                Duration::ZERO
            } else {
                self.grow_wait()
            };
            let n = self
                .hub
                .queue
                .pop(idx.get_mut(..room).unwrap_or_default(), wait, &|i| {
                    u8::from(usize::from(i) >= admins)
                });
            let members = idx.get(..n).unwrap_or_default();
            match members.first() {
                None => {}
                Some(&i) if usize::from(i) >= admins => {
                    if let Some(step) = self.admin(i, pend.as_deref_mut()) {
                        return step;
                    }
                }
                Some(_) => {
                    let mut ms = [0u16; GROUP];
                    let ms = ms.get_mut(..members.len()).unwrap_or_default();
                    ms.copy_from_slice(members);
                    self.group(ms, pend.as_deref_mut());
                }
            }
            self.grow();
            if let Err(e) = self.maintain(pend.as_deref_mut(), n == 0) {
                self.hub.log.line(format_args!("maintenance: {e}"));
            }
            self.publish();
            // An engine that cannot say has failed, which ends every hold.
            let turn = self.engine.take_turn().unwrap_or(false);
            self.hub.room.passed(turn, self.engine.gives_room());
        }
    }

    /// An orderly stop's last checkpoint. A growth under way is ended
    /// first, at what it filled, so that the checkpoint publishes all of
    /// it rather than keep a remainder short of the least growth to
    /// fill; what it still leaves stays a tail. Either is said.
    fn stop(&mut self) -> End {
        let target = match self.engine.grow_state() {
            GrowState::Filling { target }
            | GrowState::Waiting {
                target: Some(target),
                ..
            } => Some(target),
            _ => None,
        };
        if target.is_some() {
            let filled = self
                .engine
                .superblock()
                .block_count
                .saturating_add(self.engine.unpublished().unwrap_or(0));
            if let Err(e) = self.engine.grow_to(filled) {
                self.hub.log.line(format_args!("growth at the stop: {e}"));
            }
        }
        let r = self.engine.checkpoint();
        self.publish();
        let published = self.engine.superblock().block_count;
        let filled = published.saturating_add(self.engine.unpublished().unwrap_or(0));
        match left(published, filled, target) {
            Some(Left::Short {
                target,
                filled,
                unpublished: 0,
            }) => self.hub.log.line(format_args!(
                "stopping: growth to {} left at {}",
                target.saturating_mul(BLOCK64),
                filled.saturating_mul(BLOCK64)
            )),
            Some(Left::Short {
                target,
                filled,
                unpublished,
            }) => self.hub.log.line(format_args!(
                "stopping: growth to {} left at {}, {} bytes of it past the store's size \
                 unpublished",
                target.saturating_mul(BLOCK64),
                filled.saturating_mul(BLOCK64),
                unpublished.saturating_mul(BLOCK64)
            )),
            Some(Left::Unpublished { blocks }) => self.hub.log.line(format_args!(
                "stopping: {} bytes filled past the store's size left unpublished",
                blocks.saturating_mul(BLOCK64)
            )),
            None => {}
        }
        match r {
            Ok(()) => End::Stop,
            Err(e) => {
                self.hub.log.line(format_args!("the last checkpoint: {e}"));
                End::Failed
            }
        }
    }

    /// How long the loop may wait for work: a tick, cut to when the
    /// growth's step is next due.
    fn grow_wait(&self) -> Duration {
        match self.engine.grow_due_ns() {
            Some(due) => {
                let now = self.hub.db.clock().monotonic_ns();
                TICK.min(Duration::from_nanos(due.saturating_sub(now)))
            }
            None => TICK,
        }
    }

    /// The engine's growth step, between groups, and its line.
    fn grow(&mut self) {
        match self.engine.grow_step() {
            Ok(g) => self.grew(g),
            Err(e) => self.hub.log.line(format_args!("growth: {e}")),
        }
    }

    /// Say what a growth step, or the admin's `Grow`, did (DESIGN.md
    /// §16, "Growth"): a start and why, and a fill the filesystem
    /// refused, at once and then at most once a minute.
    fn grew(&self, g: Grow) {
        let hub = self.hub;
        match g {
            Grow::Started { from, target, why } => {
                lock(&hub.grow).started(target, Instant::now());
                let mut text = [0u8; 64];
                let why = match (why, self.engine.lacked()) {
                    (Why::Threshold, _) => "under grow-below",
                    (Why::Scattered, _) => "an upload found its room in too many pieces",
                    (Why::Admin, _) => "the admin's request",
                    (Why::Need, Some(Lacked { blocks, waited })) => {
                        let bytes = blocks.saturating_mul(BLOCK64);
                        if waited {
                            adm::message(
                                &mut text,
                                format_args!("{bytes} still lacking after a checkpoint"),
                            )
                        } else {
                            adm::message(&mut text, format_args!("a request lacked {bytes}"))
                        }
                    }
                    (Why::Need, None) => "a request lacked room",
                };
                hub.log.line(format_args!(
                    "growing from {} to {} bytes: {why}",
                    from.saturating_mul(BLOCK64),
                    target.saturating_mul(BLOCK64)
                ));
            }
            Grow::NoSpace {
                filled,
                target,
                retry_ns,
            } => {
                hub.engine.grow_failures.fetch_add(1, Ordering::Relaxed);
                if lock(&hub.grow).refused(Instant::now()) {
                    hub.log.line(format_args!(
                        "growth stopped at {} of {} bytes: no space on the filesystem; again \
                         in {} s",
                        filled.saturating_mul(BLOCK64),
                        target.saturating_mul(BLOCK64),
                        retry_ns.div_ceil(1_000_000_000)
                    ));
                }
            }
            Grow::Idle | Grow::Slice | Grow::Filled | Grow::Resumed => {}
        }
    }

    /// What the pass's end sees of the growth, for its lines.
    fn seen(&self) -> Seen {
        let hub = self.hub;
        let (state, target) = growth_state(hub, self.engine);
        let (usable, low) = match hub.db.space() {
            Ok(sp) => {
                // The threshold automatic growth starts under.
                let below = (hub.cfg.grow_below / BLOCK64).min(sp.size / 4);
                (sp.usable(), below.max(self.engine.space_reserve()))
            }
            Err(_) => (u64::MAX, 0),
        };
        Seen {
            published: self.engine.superblock().block_count,
            unpublished: self.engine.unpublished().unwrap_or(0),
            least: self.engine.least_growth(),
            state,
            target,
            max: self.engine.max_blocks(),
            automatic: hub.cfg.grow_step != 0,
            usable,
            low,
            refusals: hub.engine.space_refusals.load(Ordering::Relaxed),
        }
    }

    /// Publish the growth for `Stats` and say what the pass changed
    /// (DESIGN.md §16, "Growth"): a growth published or raised, the
    /// store at its maximum, low space while it cannot grow, or a
    /// refusal for space. `grows` is counted before the state is
    /// published, so a reading that sees a store idle at its new size
    /// counts its growth.
    fn watch(&self) {
        let hub = self.hub;
        let seen = self.seen();
        let says = lock(&hub.grow).seen(&seen, Instant::now());
        if matches!(says.first(), Some(Some(Say::Grew { .. }))) {
            hub.engine.grows.fetch_add(1, Ordering::Relaxed);
        }
        observe(hub, self.engine);
        let b = |blocks: u64| blocks.saturating_mul(BLOCK64);
        for say in says.into_iter().flatten() {
            match say {
                Say::Grew { size, ms: Some(ms) } => hub
                    .log
                    .line(format_args!("grew to {} bytes in {ms} ms", b(size))),
                Say::Grew { size, ms: None } => {
                    hub.log.line(format_args!("grew to {} bytes", b(size)))
                }
                Say::Raised { target } => hub
                    .log
                    .line(format_args!("growth raised to {} bytes", b(target))),
                Say::AtMax { max, size } if size >= max => hub.log.line(format_args!(
                    "at max-size {}: the store will not grow again",
                    b(max)
                )),
                Say::AtMax { max, size } => hub.log.line(format_args!(
                    "within the least growth of max-size {}, at {}: the store will not grow \
                     again",
                    b(max),
                    b(size)
                )),
                Say::Low { usable, size } => hub.log.line(format_args!(
                    "space is low: {} bytes usable of {}; the store cannot grow",
                    b(usable),
                    b(size)
                )),
                Say::Space { refusals } => hub.log.line(format_args!(
                    "a request was refused for space ({refusals} since start)"
                )),
            }
        }
    }

    fn publish(&self) {
        let o = &self.hub.engine;
        o.commit_seq
            .store(self.engine.commit_seq(), Ordering::Relaxed);
        o.log_used.store(self.engine.log_used(), Ordering::Relaxed);
        o.log_capacity
            .store(self.engine.log_capacity(), Ordering::Relaxed);
        o.clock_gap_ms
            .store(self.engine.clock_gap_ms(), Ordering::Relaxed);
        self.watch();
    }

    /// Run one admin transaction under the admin's role.
    fn admin_txn(&mut self, p: &dyn Program, op_id: [u8; 16], request: &[u8]) -> Outcome {
        let o = match run_admin(self.engine, self.hub, self.gen, p, op_id, request) {
            Ok(o) => {
                if matches!(o, Outcome::Committed(_)) {
                    self.due = true;
                }
                o
            }
            Err(e) => Outcome::Rejected(e),
        };
        // The admin is told "no space": a refusal like a client's.
        if o == Outcome::Rejected(Error::Space) {
            self.hub
                .engine
                .space_refusals
                .fetch_add(1, Ordering::Relaxed);
        }
        o
    }

    /// An admin request: answered into its slot and posted. A step the
    /// writer's loop must take is returned, the answer then its.
    fn admin(&mut self, i: u16, pend: Option<&mut Pend<'_>>) -> Option<Step> {
        let mut g = self.slot(i)?;
        let (admin, body) = {
            let c = &*g.conn;
            let buf = c.inbuf.as_slice().get(..c.have).unwrap_or_default();
            match request(self.gen, buf) {
                Some(WRequest::Admin { admin, body }) => {
                    let mut b = [0u8; 17];
                    let n = body.len().min(b.len());
                    if let (Some(d), Some(s)) = (b.get_mut(..n), body.get(..n)) {
                        d.copy_from_slice(s);
                    }
                    (Some(admin), (b, n))
                }
                _ => (None, ([0u8; 17], 0)),
            }
        };
        let body = body.0.get(..body.1).unwrap_or_default();
        let mut step = None;
        match admin {
            Some(Admin::Checkpoint) => match self.engine.checkpoint() {
                Ok(()) => {
                    self.hub.engine.checkpoints.fetch_add(1, Ordering::Relaxed);
                    let mut b = [0u8; 16];
                    let mut w = Body::ok(&mut b);
                    w.u64(self.engine.commit_seq());
                    let n = w.len();
                    status(&mut g, b.get(..n).unwrap_or_default());
                    if body.first() == Some(&adm::STOP) {
                        g.conn.st.stopper = true;
                        self.hub.request_stop();
                    }
                }
                Err(e) => {
                    reply(&mut g, &answer::store_error(&e));
                    if self.engine.failed() {
                        step = Some(Step::End(End::Failed));
                    }
                }
            },
            Some(Admin::Prepare) => {
                if self.pending.is_some() {
                    g.conn.st.source.clear();
                    refuse(&mut g, "a migration is pending: cancel it first");
                } else {
                    // Answered once parsed.
                    drop(g);
                    return Some(Step::Prepare(i));
                }
            }
            Some(Admin::Activate) => step = self.activate(&mut g, body, pend),
            Some(a @ (Admin::Verify | Admin::Backup | Admin::Export)) => {
                // Checkpoint and hold it; the connection streams from
                // the hold while this goes on (DESIGN.md §17).
                match self.engine.hold(u64::from(self.hub.cfg.backup_max_ms)) {
                    Ok((snap, sb)) => {
                        self.hub.engine.checkpoints.fetch_add(1, Ordering::Relaxed);
                        g.conn.st.out_len = 0;
                        g.conn.st.hold = Some(Hold {
                            snap,
                            sb,
                            kind: match a {
                                Admin::Backup => HoldKind::Backup,
                                Admin::Export => HoldKind::Export,
                                _ => HoldKind::Verify,
                            },
                        });
                    }
                    Err(e) => {
                        reply(&mut g, &answer::store_error(&e));
                        if self.engine.failed() {
                            step = Some(Step::End(End::Failed));
                        }
                    }
                }
            }
            Some(Admin::SetBarrier) => {
                let set = body.first() == Some(&1);
                let flags = self.engine.superblock().flags & !FLAG_BARRIER;
                let flags = if set { flags | FLAG_BARRIER } else { flags };
                match self.engine.checkpoint_flags(flags) {
                    Ok(()) => {
                        self.hub.engine.checkpoints.fetch_add(1, Ordering::Relaxed);
                        self.hub.barrier.store(set, Ordering::SeqCst);
                        let mut b = [0u8; 16];
                        let mut w = Body::ok(&mut b);
                        w.u64(self.engine.commit_seq());
                        let n = w.len();
                        status(&mut g, b.get(..n).unwrap_or_default());
                    }
                    Err(e) => {
                        reply(&mut g, &answer::store_error(&e));
                        if self.engine.failed() {
                            step = Some(Step::End(End::Failed));
                        }
                    }
                }
            }
            Some(Admin::Grow) => step = self.grow_to(&mut g, body),
            _ => reply(&mut g, &Answer::Fatal("not the writer's")),
        }
        drop(g);
        if matches!(step, Some(Step::End(_))) {
            // Before the answer: whatever its admin sends next, or a
            // client told of it, the next generation serves.
            self.hub.end_generation();
        }
        self.post(i);
        step
    }

    /// The admin's `Grow` (DESIGN.md §16, "Admin requests"): set the
    /// growth's target, answered at once with the size, the target, the
    /// maximum and whether it ended a growth; progress is `Stats`'.
    fn grow_to(&mut self, g: &mut Slot<'_, '_>, body: &[u8]) -> Option<Step> {
        let Some(to) = body
            .get(..8)
            .and_then(|b| <[u8; 8]>::try_from(b).ok())
            .map(u64::from_le_bytes)
        else {
            refuse(g, "a grow body is to:u64");
            return None;
        };
        if self.hub.cfg.max_size == 0 {
            refuse(g, "growth is off: max-size 0");
            return None;
        }
        if to % BLOCK64 != 0 {
            refuse(g, "a size in whole 8 KiB blocks");
            return None;
        }
        let max = self.engine.max_blocks();
        let mut text = [0u8; 128];
        let under_way = matches!(
            self.engine.grow_state(),
            GrowState::Filling { .. }
                | GrowState::Waiting {
                    target: Some(_),
                    ..
                }
        );
        match self.engine.grow_to(to / BLOCK64) {
            Ok(grow) => {
                let ended = under_way && grow == Grow::Filled;
                if ended {
                    lock(&self.hub.grow).ended();
                    let filled = self
                        .engine
                        .superblock()
                        .block_count
                        .saturating_add(self.engine.unpublished().unwrap_or(0));
                    self.hub.log.line(format_args!(
                        "growth ended at {} bytes by the admin's request",
                        filled.saturating_mul(BLOCK64)
                    ));
                }
                self.grew(grow);
                observe(self.hub, self.engine);
                let o = &self.hub.engine;
                let mut b = [0u8; 32];
                let mut w = Body::ok(&mut b);
                w.u64(self.engine.superblock().block_count.saturating_mul(BLOCK64))
                    .u64(unpack(o.growth.load(Ordering::Relaxed)).1)
                    .u64(max.saturating_mul(BLOCK64))
                    .u8(u8::from(ended));
                let n = w.len();
                status(g, b.get(..n).unwrap_or_default());
                None
            }
            Err(Error::Invalid(_)) if to / BLOCK64 > max => {
                let m = adm::message(
                    &mut text,
                    format_args!("past the maximum, {} bytes", max.saturating_mul(BLOCK64)),
                );
                refuse(g, m);
                None
            }
            Err(Error::Invalid(_)) => {
                let least = self
                    .engine
                    .superblock()
                    .block_count
                    .saturating_add(self.engine.least_growth());
                let m = adm::message(
                    &mut text,
                    format_args!(
                        "less than the least growth: at least {} bytes",
                        least.saturating_mul(BLOCK64)
                    ),
                );
                refuse(g, m);
                None
            }
            Err(e) => {
                reply(g, &answer::store_error(&e));
                self.engine.failed().then_some(Step::End(End::Failed))
            }
        }
    }

    /// Cancel the store's pending migration `digest`. Its `Begin` took
    /// tree ids the generation's catalog does not know, so a committed
    /// cancel ends the generation and the next reads the catalog again:
    /// a migration prepared after it must start from the store's.
    fn cancel(&mut self, digest: [u8; 32], op_id: [u8; 16]) -> Outcome {
        let Some(active) = self.gen.cat else {
            return Outcome::Rejected(Error::Invalid("nothing is pending"));
        };
        let c = Cancel { digest, active };
        let o = self.admin_txn(&c, op_id, &c.request());
        if matches!(o, Outcome::Committed(_)) {
            self.pending = None;
            self.hub.engine.migration.store(0, Ordering::Relaxed);
        }
        o
    }

    /// `Activate`: begin, cancel or activate the prepared migration.
    /// Cancel and the pending state are the store's record's, whatever
    /// is prepared here.
    fn activate(
        &mut self,
        g: &mut Slot<'_, '_>,
        body: &[u8],
        pend: Option<&mut Pend<'_>>,
    ) -> Option<Step> {
        let (Some(&op), Some(id)) = (body.first(), body.get(1..17)) else {
            refuse(g, "an activate body is op:u8 op_id[16]");
            return None;
        };
        let mut op_id = [0u8; 16];
        op_id.copy_from_slice(id);
        let ok = |g: &mut Slot<'_, '_>, seq: u64, version: u64| {
            let mut b = [0u8; 32];
            let mut w = Body::ok(&mut b);
            w.u64(seq).u64(version);
            let n = w.len();
            status(g, b.get(..n).unwrap_or_default());
        };
        if op == adm::CANCEL {
            return match (self.pending, pend) {
                (Some(d), _) => match self.cancel(d, op_id) {
                    Outcome::Committed(seq) => {
                        ok(g, seq, self.gen.version());
                        Some(Step::End(End::Swap))
                    }
                    o => {
                        refuse(g, outcome_message(&o));
                        None
                    }
                },
                // Prepared only: forgotten.
                (None, Some(_)) => {
                    ok(g, self.engine.commit_seq(), self.gen.version());
                    Some(Step::Cleared)
                }
                (None, None) => {
                    refuse(g, "nothing is prepared or pending");
                    None
                }
            };
        }
        let Some(p) = pend else {
            refuse(g, "nothing is prepared");
            return None;
        };
        let version = p.next.catalog().version();
        match op {
            adm::BEGIN => {
                if p.builder.is_some() || self.pending.is_some() {
                    refuse(g, "it is begun");
                    return None;
                }
                if p.next.build().is_none() {
                    refuse(g, "nothing to build: activate it");
                    return None;
                }
                // Refused here, or it would fill the store, and every
                // write would wait until it is cancelled.
                let left = self.hub.db.snapshot().and_then(|s| p.next.left(p.s2, &s));
                let (left, room) = match (left, self.room()) {
                    (Ok(left), Ok(room)) => (left, room),
                    _ => {
                        self.refused();
                        refuse(g, "the store's sizes do not read");
                        return None;
                    }
                };
                let short = left.bytes.saturating_sub(room);
                self.hub
                    .engine
                    .migration_short
                    .store(short, Ordering::Relaxed);
                if short > 0 {
                    self.refused();
                    let mut text = [0u8; 255];
                    refuse(
                        g,
                        adm::message(
                            &mut text,
                            format_args!(
                                "no room: its indexes may take {} bytes, and the store and its \
                                 disk have {room}",
                                left.bytes
                            ),
                        ),
                    );
                    return None;
                }
                let b = Begin {
                    next: p.next,
                    source: p.s2.source(),
                };
                match self.admin_txn(&b, op_id, &b.request()) {
                    Outcome::Committed(seq) => {
                        let digest = *p.next.catalog().digest();
                        self.pending = Some(digest);
                        match builder(p.s2, p.p2, p.next, &self.hub.key, self.budget) {
                            Some(bd) => {
                                p.builder = Some(bd);
                                self.began(left.rows);
                                self.hub.engine.migration.store(2, Ordering::Relaxed);
                                ok(g, seq, version);
                            }
                            None => {
                                // Begun but not maintainable here: end it
                                // at once rather than leave writes `Busy`.
                                let cancelled =
                                    matches!(self.cancel(digest, [0; 16]), Outcome::Committed(_));
                                refuse(
                                    g,
                                    if cancelled {
                                        "the builder's memory: begun and cancelled"
                                    } else {
                                        "the builder's memory: begun; cancel it"
                                    },
                                );
                                return cancelled.then_some(Step::End(End::Swap));
                            }
                        }
                    }
                    o => {
                        self.refused();
                        refuse(g, outcome_message(&o));
                    }
                }
                None
            }
            adm::ACTIVATE => {
                if p.next.build().is_some() {
                    let Some(b) = p.builder.as_ref() else {
                        refuse(g, "begin it first");
                        return None;
                    };
                    let w = match self.hub.db.snapshot() {
                        Ok(snap) => b.work(&snap),
                        Err(e) => Err(crate::exec::ExecError::Store(e)),
                    };
                    match w {
                        Ok(Work::Ready) => {}
                        Ok(w) => {
                            refuse(g, work_name(&w));
                            return None;
                        }
                        Err(_) => {
                            refuse(g, "its state does not read");
                            return None;
                        }
                    }
                }
                let a = Activation {
                    next: p.next,
                    source: p.s2.source(),
                };
                match self.admin_txn(&a, op_id, &a.request()) {
                    Outcome::Committed(seq) => {
                        self.pending = None;
                        self.hub.moved();
                        ok(g, seq, version);
                        self.hub
                            .log
                            .line(format_args!("activated version {version}"));
                        Some(Step::End(End::Swap))
                    }
                    o => {
                        self.refused();
                        refuse(g, outcome_message(&o));
                        None
                    }
                }
            }
            _ => {
                refuse(g, "an activate op is 0, 1 or 2");
                None
            }
        }
    }

    /// One group of clients' `Txn`s and `Resolve`s: one engine call.
    fn group(&mut self, members: &[u16], pend: Option<&mut Pend<'_>>) {
        let gen = self.gen;
        let hub = self.hub;
        let mut guards: [Option<MutexGuard<'a, Slot<'c, 'd>>>; GROUP] =
            std::array::from_fn(|_| None);
        for (g, &i) in guards.iter_mut().zip(members) {
            *g = self.slot(i);
        }
        let mut masks = [0u64; GROUP];
        let mut spent: [TicketBits; GROUP] = [0; GROUP];
        let mut is_txn = [false; GROUP];
        let mut run = [false; GROUP];
        let result = {
            let mut parts: [Option<Part<'_, 'd>>; GROUP] = std::array::from_fn(|_| None);
            for (k, g) in guards.iter().enumerate() {
                let Some(g) = g.as_ref() else { continue };
                let c: &super::Conn<'d> = g.conn;
                let st = &c.st;
                if let Some(p) = parts.get_mut(k) {
                    *p = Some(Part {
                        role: st.role,
                        inbuf: c.inbuf.as_slice().get(..c.have).unwrap_or_default(),
                        canon: st
                            .scratch
                            .as_slice()
                            .get(..st.canon_len)
                            .unwrap_or_default(),
                        ids: st.ids.get(..st.ids_len).unwrap_or_default(),
                        deadline_ns: st.received_ns,
                        tickets: &st.tickets,
                    });
                }
            }
            // Each member's tickets as its calls' uploads, each with the
            // trigram set its connection sorted, borrowed from the slot
            // this group holds (DESIGN.md §14); the filler, any ticket's,
            // is never read past a member's count.
            let filler = parts
                .iter()
                .flatten()
                .flat_map(|p| p.tickets.iter().flatten())
                .next()
                .map(|t| Upload {
                    add: t.ticket.add(),
                    trigrams: None,
                });
            let mut ups = filler.map(|f| [[f; MAX_UPLOADS]; GROUP]);
            let mut ups_len = [0usize; GROUP];
            for (k, p) in parts.iter().enumerate() {
                let (Some(p), Some(dst)) = (p, ups.as_mut().and_then(|u| u.get_mut(k))) else {
                    continue;
                };
                let mut n = 0;
                for t in p.tickets.iter().flatten() {
                    if let Some(d) = dst.get_mut(n) {
                        *d = Upload {
                            add: t.ticket.add(),
                            trigrams: t.trigrams(),
                        };
                        n += 1;
                    }
                }
                if let Some(l) = ups_len.get_mut(k) {
                    *l = n;
                }
            }
            let empty = Call {
                statement: 0,
                args: Args::EMPTY,
                uploads: &[],
            };
            let table = RefCell::new([empty; CALLS_MAX]);
            let mut calls: [Option<Calls<'_>>; GROUP] = [None; GROUP];
            let mut heads = [None; GROUP];
            let mut resolves = [None; GROUP];
            for (k, p) in parts.iter().enumerate() {
                let Some(p) = p else { continue };
                match request(gen, p.inbuf) {
                    Some(WRequest::Txn { head, calls: cs }) => {
                        let mut used = 0;
                        for c in cs.iter() {
                            used |= ticket_bits(c.args, p.tickets);
                        }
                        if let Some(x) = calls.get_mut(k) {
                            *x = Some(cs);
                        }
                        if let Some(x) = masks.get_mut(k) {
                            *x = answer::notified(gen.s, &cs);
                        }
                        if let Some(x) = spent.get_mut(k) {
                            *x = used;
                        }
                        if let Some(x) = heads.get_mut(k) {
                            *x = Some(head);
                        }
                        if let Some(x) = is_txn.get_mut(k) {
                            *x = true;
                        }
                    }
                    Some(WRequest::Resolve(r)) => {
                        if let Some(x) = resolves.get_mut(k) {
                            *x = Some(r);
                        }
                    }
                    _ => {}
                }
            }
            let schema_roles = |role: usize| -> Option<(u8, u16)> {
                let r = gen.role(role)?;
                let id = *gen.cat?.roles().get(usize::from(r))?;
                Some((r, id))
            };
            let holds_of = |r: u8| {
                move |ids: &[u32]| match gen.cat {
                    Some(cat) => answer::holds(gen.s, cat, r, ids),
                    None => false,
                }
            };
            let mut holds = [None; GROUP];
            for (k, p) in parts.iter().enumerate() {
                if let (Some(p), Some(h)) = (p, holds.get_mut(k)) {
                    *h = schema_roles(p.role).map(|(r, _)| holds_of(r));
                }
            }
            let exec = self.exec.as_mut().map(RefCell::new);
            let hook: RefCell<Option<&mut dyn Maintain>> = RefCell::new(
                pend.and_then(|p| p.builder.as_mut())
                    .map(|b| b as &mut dyn Maintain),
            );
            let mut programs: [Option<Shared<'_, 's>>; GROUP] = std::array::from_fn(|_| None);
            if let Some(exec) = exec.as_ref() {
                for (k, p) in parts.iter().enumerate() {
                    let Some(p) = p else { continue };
                    let (Some(Some(_)), Some(Some(cs))) = (heads.get(k), calls.get(k)) else {
                        continue;
                    };
                    let up = ups
                        .as_ref()
                        .and_then(|u| u.get(k))
                        .and_then(|u| u.get(..ups_len.get(k).copied().unwrap_or(0)))
                        .unwrap_or_default();
                    let caller = hub
                        .cfg
                        .roles()
                        .get(p.role)
                        .map_or("", crate::config::Role::name);
                    if let Some(x) = programs.get_mut(k) {
                        *x = Some(Shared {
                            exec,
                            hook: &hook,
                            caller,
                            calls: cs,
                            uploads: up,
                            table: &table,
                        });
                    }
                }
            }
            let dummy = |_: &[u32]| false;
            let mut reqs = [Request::Resolve(ResolveRequest {
                role: 0,
                op_id: [0; 16],
                epoch: [0; 16],
                expires_ms: 0,
                holds: &dummy,
            }); GROUP];
            let mut m = 0;
            for (k, p) in parts.iter().enumerate() {
                let Some(p) = p else { continue };
                let Some((_, role_id)) = schema_roles(p.role) else {
                    continue;
                };
                let r = match (heads.get(k), resolves.get(k), programs.get(k)) {
                    (Some(Some(h)), _, Some(Some(prog))) => {
                        let wait = u64::from(h.deadline_ms.min(10_000)) * 1_000_000;
                        Request::Txn(TxnRequest {
                            role: role_id,
                            op_id: h.op_id,
                            epoch: h.epoch,
                            expires_ms: h.expires_ms,
                            schema_version: gen.version(),
                            statements: p.ids,
                            request: p.canon,
                            deadline_ns: p.deadline_ns.saturating_add(wait),
                            program: prog,
                        })
                    }
                    (_, Some(Some(r)), _) => {
                        let Some(Some(h)) = holds.get(k) else {
                            continue;
                        };
                        Request::Resolve(ResolveRequest {
                            role: role_id,
                            op_id: r.op_id,
                            epoch: r.epoch,
                            expires_ms: r.expires_ms,
                            holds: h,
                        })
                    }
                    _ => continue,
                };
                if let (Some(slot), Some(flag)) = (reqs.get_mut(m), run.get_mut(k)) {
                    *slot = r;
                    *flag = true;
                    m += 1;
                }
            }
            if m == 0 {
                None
            } else {
                Some(self.engine.run_group(reqs.get(..m).unwrap_or_default()))
            }
        };
        hub.engine.groups.fetch_add(1, Ordering::Relaxed);
        let mut posted = [Posted::Answer; GROUP];
        let mut at = 0usize;
        for (k, g) in guards.iter_mut().enumerate() {
            let Some(g) = g.as_mut() else { continue };
            let txn = is_txn.get(k).copied().unwrap_or(false);
            let a = if !run.get(k).copied().unwrap_or(false) {
                if self.exec.is_none() || gen.role(g.conn.st.role).is_none() {
                    Answer::SchemaChanged
                } else {
                    Answer::Fatal("a request the writer does not run")
                }
            } else {
                let r = at;
                at += 1;
                match &result {
                    Some(Ok(o)) => {
                        let out = o
                            .results()
                            .get(r)
                            .copied()
                            .unwrap_or(Outcome::Rejected(Error::Failed));
                        let res = self.engine.answer_result(r);
                        if let Outcome::Committed(_) = out {
                            self.due = true;
                            if txn {
                                hub.wake.notify(masks.get(k).copied().unwrap_or(0));
                                let bits = spent.get(k).copied().unwrap_or(0);
                                for (b, t) in g.conn.st.tickets.iter_mut().enumerate() {
                                    if bits & (1 << b) != 0 {
                                        *t = None;
                                    }
                                }
                            }
                        }
                        if let (Outcome::Rejected(e), Some(p)) = (out, posted.get_mut(k)) {
                            if txn && super::room::short(&e) {
                                *p = Posted::Short(e);
                            }
                        }
                        let a = if txn {
                            answer::txn(&out, res)
                        } else {
                            answer::resolve(&out, res)
                        };
                        let c = &mut g.conn.st;
                        c.out_len = encode(&mut c.out, &a);
                        continue;
                    }
                    Some(Err(e)) => {
                        let c = &mut g.conn.st;
                        c.out_len = encode(&mut c.out, &answer::store_error(e));
                        continue;
                    }
                    None => Answer::Fatal("a request the writer does not run"),
                }
            };
            reply(g, &a);
        }
        if let Some(Err(e)) = &result {
            hub.log.line(format_args!("a group failed: {e}"));
            if self.engine.failed() {
                hub.fail();
            }
        }
        drop(guards);
        for (&i, p) in members.iter().zip(posted) {
            self.post_as(i, p);
        }
    }

    /// A checkpoint when one is due, and one maintenance step when one
    /// is due and the checkpoint, if any, reclaimed nothing: what pins
    /// the releases, a hold most often, would leave the next checkpoint
    /// reclaiming nothing either, and the step must not wait on it. A
    /// checkpoint with many pages to write waits until the checkpoint
    /// thread has written them, and the step goes on meanwhile.
    fn maintain(&mut self, pend: Option<&mut Pend<'_>>, idle: bool) -> Result<(), Error> {
        let due = self.engine.needs_checkpoint();
        let sequence = self.engine.superblock().sequence;
        let may_wait = self.engine.may_write_first();
        if self.hub.early.go_on(sequence, due, may_wait) {
            self.engine.checkpoint()?;
            self.hub.engine.checkpoints.fetch_add(1, Ordering::Relaxed);
            if self.engine.reclaimed() > 0 {
                return Ok(());
            }
        }
        if !self.due && !(idle && self.receipts_at.elapsed() >= RECEIPTS_EVERY) {
            return Ok(());
        }
        let ran = self.step(pend)?;
        self.due = ran;
        if ran {
            self.hub.engine.maintenance.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Whether a step's slice is what to halve: a budget abort or
    /// `Footprint`, whose read or write cost a smaller slice can cut.
    fn over(o: &Outcome) -> bool {
        matches!(
            o,
            Outcome::Aborted(
                Abort::Budget { .. } | Abort::ReadBudget { .. } | Abort::Footprint { .. }
            )
        )
    }

    /// Halve `slice` on `Budget`, `ReadBudget` or `Footprint`, double it
    /// back toward `max` after a commit. A step that aborts at a slice
    /// of 1, or fails, backs its kind off for a while: true then.
    fn pace(slice: &mut u32, ok: bool, budget: bool, max: u32) -> bool {
        if budget {
            let stuck = *slice == 1;
            *slice = (*slice / 2).max(1);
            stuck
        } else if ok {
            *slice = slice.saturating_mul(2).min(max);
            false
        } else {
            true
        }
    }

    fn backed_off(until: Option<Instant>) -> bool {
        until.is_some_and(|t| Instant::now() < t)
    }

    /// The next maintenance step: whether one ran or should run again.
    fn step(&mut self, pend: Option<&mut Pend<'_>>) -> Result<bool, Error> {
        let snap = self.hub.db.snapshot()?;
        let building = pend
            .and_then(|p| p.builder.as_mut())
            .filter(|_| !Self::backed_off(self.build_backoff));
        if let Some(b) = building {
            let w = b.work(&snap);
            let (e, h, g) = (&mut *self.engine, self.hub, self.gen);
            let (kind, done) = match &w {
                Ok(Work::Merge(i)) => {
                    let o = run_admin(e, h, g, &b.merge(*i, self.merge_slice), [0; 16], &[])?;
                    (Some((&mut self.merge_slice, MERGE_SLICE)), o)
                }
                Ok(Work::Build) => {
                    let o = run_admin(e, h, g, &b.build_step(self.build_slice), [0; 16], &[])?;
                    (Some((&mut self.build_slice, BUILD_SLICE)), o)
                }
                Ok(Work::Program) => {
                    let o = run_admin(e, h, g, &b.program_step("admin"), [0; 16], &[])?;
                    (None, o)
                }
                Ok(Work::Ready) => {
                    h.engine.migration.store(3, Ordering::Relaxed);
                    (None, Outcome::Absent)
                }
                Ok(Work::Failed(_)) => {
                    h.engine.migration.store(4, Ordering::Relaxed);
                    (None, Outcome::Absent)
                }
                Err(_) => (None, Outcome::Absent),
            };
            let worked = matches!(w, Ok(Work::Merge(_) | Work::Build | Work::Program));
            if worked {
                let ok = matches!(done, Outcome::Committed(_));
                if ok {
                    if matches!(w, Ok(Work::Build)) {
                        h.engine
                            .migration_rows
                            .fetch_add(b.read(), Ordering::Relaxed);
                    }
                    h.moved();
                }
                let budget = Self::over(&done);
                let stuck = match kind {
                    Some((slice, max)) => Self::pace(slice, ok, budget, max),
                    None => !ok,
                };
                if !stuck {
                    return Ok(true);
                }
                // Not progressing: let receipts and trigrams have the
                // writer, and try again later.
                self.hub
                    .log
                    .line(format_args!("a migration step: {}", outcome_message(&done)));
                self.build_backoff = Instant::now().checked_add(BACKOFF);
            }
        }
        if self.receipts_at.elapsed() >= RECEIPTS_EVERY {
            self.receipts_at = Instant::now();
            let mut dead = [0u16; DEAD_ROLES];
            let n = if self.dead_done {
                0
            } else {
                self.dead_roles(&mut dead)
            };
            let dead = dead.get(..n).unwrap_or_default();
            if !dead.is_empty() || self.engine.needs_maintenance()? {
                drop(snap);
                let m = self.engine.maintain(dead)?;
                if !dead.is_empty() && !m.more {
                    // Their receipts are gone: not looked for again.
                    self.dead_done = true;
                }
                if m.more {
                    if let Some(t) = Instant::now().checked_sub(RECEIPTS_EVERY) {
                        self.receipts_at = t;
                    }
                }
                return Ok(m.deleted > 0 || m.more);
            }
        }
        if Self::backed_off(self.trigram_backoff) {
            return Ok(false);
        }
        let Some(exec) = self.exec.as_mut() else {
            return Ok(false);
        };
        let s = self.gen.s;
        let mut due = None;
        for (i, ix) in s.indexes().iter().enumerate() {
            if ix.kind != IndexKind::Trigram {
                continue;
            }
            let Ok(i) = u32::try_from(i) else { continue };
            match exec.trigram_state(&snap, i) {
                Ok(st) if st.needs_merge() => {
                    due = Some((i, true));
                    break;
                }
                Ok(st) if st.needs_vacuum() && due.is_none() => due = Some((i, false)),
                _ => {}
            }
        }
        drop(snap);
        let Some((i, merge)) = due else {
            return Ok(false);
        };
        let o = if merge {
            let p = exec.trigram_merge(i, self.merge_slice);
            run_admin(self.engine, self.hub, self.gen, &p, [0; 16], &[])
        } else {
            let p = exec.trigram_vacuum(i, self.vacuum_slice);
            run_admin(self.engine, self.hub, self.gen, &p, [0; 16], &[])
        }?;
        let ok = matches!(o, Outcome::Committed(_));
        let budget = Self::over(&o);
        let (slice, max) = if merge {
            (&mut self.merge_slice, MERGE_SLICE)
        } else {
            (&mut self.vacuum_slice, VACUUM_SLICE)
        };
        if Self::pace(slice, ok, budget, max) {
            self.hub
                .log
                .line(format_args!("a trigram step: {}", outcome_message(&o)));
            self.trigram_backoff = Instant::now().checked_add(BACKOFF);
            return Ok(false);
        }
        Ok(true)
    }

    /// Role ids the catalog no longer names, whose receipts go: at most
    /// `out.len()`, the lowest.
    fn dead_roles(&self, out: &mut [u16]) -> usize {
        let Some(cat) = self.gen.cat else {
            return 0;
        };
        let (next, _) = cat.next_ids();
        let mut n = 0;
        for id in 1..next {
            if n >= out.len() {
                break;
            }
            if !cat.roles().contains(&id) {
                if let Some(o) = out.get_mut(n) {
                    *o = id;
                    n += 1;
                }
            }
        }
        n
    }
}

/// Run `p` as the admin's transaction `op_id`: its outcome, or the
/// error that failed the store.
fn run_admin(
    engine: &mut SEngine<'_>,
    hub: &Hub<'_>,
    gen: &Gen<'_>,
    p: &dyn Program,
    op_id: [u8; 16],
    request: &[u8],
) -> Result<Outcome, Error> {
    let now = u64::try_from(hub.db.store_now_ms()?).unwrap_or(0);
    let r = TxnRequest {
        role: ADMIN_ROLE,
        op_id,
        epoch: hub.epoch,
        expires_ms: now.saturating_add(ADMIN_EXPIRY_MS),
        schema_version: gen.version(),
        statements: &[],
        request,
        deadline_ns: u64::MAX,
        program: p,
    };
    match engine.run_group(&[Request::Txn(r)]) {
        Ok(o) => Ok(o
            .results()
            .first()
            .copied()
            .unwrap_or(Outcome::Rejected(Error::Failed))),
        Err(e) if engine.failed() => Err(e),
        Err(e) => Ok(Outcome::Rejected(e)),
    }
}

/// One member's view of its slot while its group is built.
struct Part<'x, 'd> {
    role: usize,
    inbuf: &'x [u8],
    canon: &'x [u8],
    ids: &'x [u32],
    deadline_ns: u64,
    tickets: &'x [Option<super::Held<'d>>; MAX_UPLOADS],
}

/// One bit for each ticket that a connection may hold.
type TicketBits = u32;
const _: () = assert!(MAX_UPLOADS <= TicketBits::BITS as usize);

/// The connection's tickets a call's `blob` arguments name, as bits.
fn ticket_bits(args: Args<'_>, tickets: &[Option<super::Held<'_>>; MAX_UPLOADS]) -> TicketBits {
    let mut bits = 0;
    let mut mark = |id: &[u8; 32]| {
        for (b, t) in tickets.iter().enumerate() {
            if t.as_ref().is_some_and(|t| t.ticket.id() == id) {
                bits |= 1 << b;
            }
        }
    };
    for a in (0..args.len()).filter_map(|i| args.get(i)) {
        match a {
            ArgRef::Value(td_db_types::Value::Blob(id)) => mark(id),
            ArgRef::Array(arr) => {
                for v in arr.iter() {
                    if let td_db_types::Value::Blob(id) = v {
                        mark(id);
                    }
                }
            }
            ArgRef::Value(_) => {}
        }
    }
    bits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_cost_bounds_reduce_a_maintenance_slice() {
        for reason in [
            Abort::Budget { call: 0 },
            Abort::ReadBudget { call: 0 },
            Abort::Footprint { call: 0 },
        ] {
            assert!(Writer::over(&Outcome::Aborted(reason)));
        }
        for reason in [
            Abort::Constraint { call: 0, code: 1 },
            Abort::Deadline { call: 0 },
        ] {
            assert!(!Writer::over(&Outcome::Aborted(reason)));
        }
    }

    #[test]
    fn a_slice_halves_on_budget_and_a_stuck_one_backs_off() {
        let mut s = 8;
        assert!(!Writer::pace(&mut s, false, true, 64));
        assert_eq!(s, 4);
        assert!(!Writer::pace(&mut s, true, false, 64));
        assert_eq!(s, 8);
        s = 1;
        // At its smallest a step still over its bound cannot progress.
        assert!(Writer::pace(&mut s, false, true, 64));
        assert_eq!(s, 1);
        // Nor can one that fails otherwise.
        assert!(Writer::pace(&mut s, false, false, 64));
        s = 40;
        assert!(!Writer::pace(&mut s, true, false, 64));
        assert_eq!(s, 64);
    }
}
