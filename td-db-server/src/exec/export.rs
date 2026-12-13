//! Logical export (DESIGN.md §17), the schema's part: the stream of one
//! snapshot in `td_db::export`'s framing. The state digest is taken
//! first, for the header; then the source, the ledger, each table in
//! name order with its row formats and its rows in primary key order as
//! the digest encodes them, each blob in id order with its bytes, and
//! the index of the
//! blobs' frames. The tables and blobs are digested again as they are
//! written, and an export whose bytes are not the state the header
//! names is refused: the same state yields the same bytes.
//!
//! The framing, the packing of rows and blob data into frames, the
//! index's offsets and the check against the header's digest are
//! `td_db::export::Encoder`'s, which a converter from another store
//! shares.
//!
//! Memory: the state digest's, then a frame's body, a row's canonical
//! bytes and a key and a row, from the caller's budget; the executor's
//! own. Nothing grows with the store.

use super::access::{Access, SnapAccess};
use super::audit::{by_name, empty_state, ALIVE_ROWS, STOPPED};
use super::{Args, Ctx, ExecError, Executor, Fail};
use td_alloc::{Budget, BudgetVec};
use td_db::blob::{self, Head as BlobHead, BLOBS};
use td_db::btree::{Budget as Rows, Direction, Start, Step};
use td_db::db::Snapshot;
use td_db::digest;
use td_db::engine::SCHEMA_LEDGER;
use td_db::error::Error;
use td_db::export::{Counts, Encoder, Header, BODY_MAX, STATE_MISMATCH};
use td_db::io::{Clock, Storage};
use td_db::key::KEY_MAX;
use td_db::row::ROW_MAX;
use td_db::types::TABLE_COLUMNS;
use td_db_client::schema::Schema;
use td_db_plan::{Body, Bounds, Plan, ROW_REGISTER, WORK_MAX};

const ROW: usize = ROW_REGISTER as usize;
/// A row's canonical bytes at most (DESIGN.md §9, §17): its marker; per
/// column a marker and, for a variable value, a four-byte length (a row
/// value spends two on its end offset, so three more than its bound);
/// the key columns' values, within the key's encoded bound, which no
/// value's bytes pass; and the other columns' values, within a row
/// value's bound, which counts a column whose rows read its default.
pub const CANON_ROW: usize = 1 + TABLE_COLUMNS * 5 + KEY_MAX + ROW_MAX;
/// The bytes an export takes from its budget past its executor and the
/// state digest's audit.
pub const EXPORT_EXTRA: usize = BODY_MAX + CANON_ROW + KEY_MAX + ROW_MAX + 4096;

/// What an export said of its store beside the snapshot's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExportOf {
    pub store_id: [u8; 16],
    pub store_epoch: [u8; 16],
}

/// What an export wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exported {
    pub header: Header,
    /// Frames, the trailer included, and bytes.
    pub frames: u64,
    pub bytes: u64,
    pub counts: Counts,
    pub sha256: [u8; 32],
}

/// The schema's tables in the order an export writes them.
pub fn tables_in_order(s: &Schema<'_>, budget: &Budget) -> Result<BudgetVec<u32>, ExecError> {
    by_name(s, budget)
}

/// Table `t`'s frame body in `out` (DESIGN.md §17): `01`, its name,
/// its live columns' names and types, the state digest's own bytes.
/// Its length, or `None` if `out` is too short.
pub fn table_frame(s: &Schema<'_>, t: u32, out: &mut [u8]) -> Option<usize> {
    let tbl = *s.tables().get(t as usize)?;
    let mut o = Out {
        buf: out,
        len: 0,
        over: false,
    };
    o.put(&[1]);
    let name = s.text(tbl.name).as_bytes();
    o.put(&u16::try_from(name.len()).ok()?.to_be_bytes());
    o.put(name);
    o.put(&u16::try_from(tbl.columns.len).ok()?.to_be_bytes());
    for col in tbl.columns.ids() {
        let col = s.columns().get(col as usize)?;
        let n = s.text(col.name).as_bytes();
        o.put(&u16::try_from(n.len()).ok()?.to_be_bytes());
        o.put(n);
        let (code, bound) = digest::type_code(col.ty);
        o.put(&[code]);
        o.put(&bound.to_be_bytes());
        o.put(&[u8::from(col.nullable)]);
    }
    (!o.over).then_some(o.len)
}

fn store(e: Error) -> ExecError {
    ExecError::Store(e)
}

/// Write the export of `snap` to `sink` (DESIGN.md §17), through
/// `td_db::export::Encoder`, which packs the frames and holds what it
/// writes to the header's state digest. `exec` is the store's schema's
/// executor, none for a store without one; `of` names the store.
/// `alive` is asked every [`ALIVE_ROWS`] rows and before each blob's
/// piece and index entry; false ends it, refused. A row that does not
/// decode refuses the export, as it refuses the state digest.
pub fn export<S: Storage, C: Clock>(
    mut exec: Option<&mut Executor<'_>>,
    snap: &Snapshot<'_, S, C>,
    of: &ExportOf,
    budget: &Budget,
    alive: &dyn Fn() -> bool,
    sink: &mut dyn FnMut(&[u8]) -> Result<(), Error>,
) -> Result<Exported, ExecError> {
    let state = match exec.as_deref_mut() {
        Some(ex) => ex.state_digest_while(snap, budget, alive)?,
        None => empty_state(),
    };
    if !alive() {
        return Err(STOPPED);
    }
    let mut ledger_rows = 0u32;
    if exec.is_some() {
        let mut stopped = false;
        let r = digest::each_row(snap, SCHEMA_LEDGER, |_, _| {
            ledger_rows = ledger_rows.saturating_add(1);
            if u64::from(ledger_rows).is_multiple_of(ALIVE_ROWS) && !alive() {
                stopped = true;
                return Err(Error::Invalid("stopped"));
            }
            Ok(())
        });
        if stopped {
            return Err(STOPPED);
        }
        r.map_err(store)?;
    }
    let (version, schema_digest, source) = match exec.as_deref() {
        Some(ex) => (ex.c.version(), *ex.c.digest(), ex.s.source()),
        None => (0, [0; 32], &[][..]),
    };
    let header = Header {
        store_id: of.store_id,
        store_epoch: of.store_epoch,
        commit_seq: snap.commit_seq(),
        now_ms: snap.now_ms(),
        version,
        digest: schema_digest,
        state,
        source_len: u32::try_from(source.len()).map_err(|_| super::BAD)?,
        ledger_rows,
    };
    let mut fb = BudgetVec::filled(budget, BODY_MAX, 0u8).map_err(|_| super::ALLOC)?;
    let mut w = Encoder::new(sink, &mut fb, &header, source).map_err(store)?;
    if exec.is_some() {
        digest::each_row(snap, SCHEMA_LEDGER, |k, v| w.ledger(k, v)).map_err(store)?;
    }
    if let Some(ex) = exec {
        ex.export_tables(snap, budget, alive, &mut w)?;
    }
    w.tables_end().map_err(store)?;
    export_blobs(snap, alive, &mut w)?;
    w.blobs_end().map_err(|e| match e {
        // A bug guard: the bytes written are not the state digested.
        Error::Invalid(m) if m == STATE_MISMATCH => {
            ExecError::Invalid("an export's tables are not the state it digested")
        }
        e => store(e),
    })?;
    each_blob(snap, |id, length, _| {
        if !alive() {
            return Err(STOPPED);
        }
        w.index(id, length).map_err(store)
    })?;
    let e = w.finish().map_err(store)?;
    Ok(Exported {
        header,
        frames: e.frames,
        bytes: e.bytes,
        counts: e.counts,
        sha256: e.sha256,
    })
}

/// A blob's id, length and references.
type BlobOf = ([u8; 32], u64, u64);

/// A cursor over the blobs tree's heads, a row at a time: each blob's
/// id, length and references, in id order.
fn each_blob<S: Storage, C: Clock>(
    snap: &Snapshot<'_, S, C>,
    mut f: impl FnMut(&[u8; 32], u64, u64) -> Result<(), ExecError>,
) -> Result<(), ExecError> {
    if snap.tree_info(BLOBS).map_err(store)?.is_none() {
        return Ok(());
    }
    let mut cur = snap
        .cursor(BLOBS, Direction::Forward, Start::Edge)
        .map_err(store)?;
    loop {
        let mut got: Option<Result<BlobOf, Error>> = None;
        let mut rows = Rows {
            rows: 1,
            pages: u64::MAX,
        };
        let step = cur
            .next(&mut rows, |k, v| {
                if k.len() == blob::KEY_LEN && k.last() == Some(&0) {
                    let mut id = [0u8; 32];
                    if let Some(s) = k.get(..32) {
                        id.copy_from_slice(s);
                    }
                    got = Some(BlobHead::decode(v).map(|h| (id, h.length, h.refs)));
                }
                false
            })
            .map_err(store)?;
        if let Some(g) = got {
            let (id, length, refs) = g.map_err(store)?;
            f(&id, length, refs)?;
        }
        if step == Step::Done {
            return Ok(());
        }
    }
}

/// Each blob's frame and data, in id order, a frame's piece read at a
/// time into the encoder's scratch.
fn export_blobs<S: Storage, C: Clock>(
    snap: &Snapshot<'_, S, C>,
    alive: &dyn Fn() -> bool,
    w: &mut Encoder<'_, '_>,
) -> Result<(), ExecError> {
    each_blob(snap, |id, length, refs| {
        w.blob(id, length, refs).map_err(store)?;
        let reader = snap
            .blob(id)
            .map_err(store)?
            .ok_or(ExecError::Invalid("a blob its head names is gone"))?;
        let mut at = 0u64;
        while at < length {
            if !alive() {
                return Err(STOPPED);
            }
            let piece = w.piece().map_err(store)?;
            let want = piece.len();
            let got = reader.read(at, piece).map_err(store)?;
            if got != want {
                return Err(ExecError::Invalid("a blob shorter than its head"));
            }
            w.commit().map_err(store)?;
            at += want as u64;
        }
        Ok(())
    })
}

/// A canonical row being written into a buffer.
struct Out<'b> {
    buf: &'b mut [u8],
    len: usize,
    over: bool,
}

impl Out<'_> {
    fn put(&mut self, b: &[u8]) {
        match self.buf.get_mut(self.len..self.len + b.len()) {
            Some(d) => {
                d.copy_from_slice(b);
                self.len += b.len();
            }
            None => self.over = true,
        }
    }
}

impl Executor<'_> {
    /// Each table in name order to `w`: its frame and formats, its rows
    /// in primary key order, and its end.
    fn export_tables<S: Storage, C: Clock>(
        &mut self,
        snap: &Snapshot<'_, S, C>,
        budget: &Budget,
        alive: &dyn Fn() -> bool,
        w: &mut Encoder<'_, '_>,
    ) -> Result<(), ExecError> {
        let s = self.s;
        let order = by_name(s, budget)?;
        let mut canon = BudgetVec::filled(budget, CANON_ROW, 0u8).map_err(|_| super::ALLOC)?;
        let mut key = BudgetVec::filled(budget, KEY_MAX, 0u8).map_err(|_| super::ALLOC)?;
        let mut row = BudgetVec::filled(budget, ROW_MAX, 0u8).map_err(|_| super::ALLOC)?;
        let cx = Ctx {
            args: &Args::EMPTY,
            uploads: &[],
            caller: "",
            call: 0,
            plan: Plan {
                body: Body::Command(td_db_client::schema::Run::default()),
                lets: td_db_client::schema::Run::default(),
                loops: 0,
                registers: 0,
                bounds: Bounds {
                    work_bytes: WORK_MAX,
                    ..Bounds::default()
                },
            },
            query: false,
            resume: &[],
        };
        let mut a = SnapAccess::new(snap.reader(), u64::MAX);
        let fail = |f: Fail| match f {
            Fail::Stop(td_db::txn::Stop::Error(e)) => ExecError::Store(e),
            Fail::Invalid(m) => ExecError::Invalid(m),
            Fail::Sink(e) => e,
            _ => ExecError::Invalid("an export's read"),
        };
        let mut rows = 0u64;
        for &t in order.iter() {
            let tbl = *s.tables().get(t as usize).ok_or(super::BAD)?;
            let tm = self.meta.table(t).map_err(fail)?;
            // The table frame, the digest's own bytes, and its row
            // formats: the catalog's, not the digest's.
            let n = table_frame(s, t, &mut canon).ok_or(super::BAD)?;
            let format = *self.c.formats().get(t as usize).ok_or(super::BAD)?;
            let since = self.c.since();
            if tbl.columns.ids().any(|c| since.get(c as usize).is_none()) {
                return Err(super::BAD);
            }
            let since = tbl
                .columns
                .ids()
                .map(|c| since.get(c as usize).copied().unwrap_or(0));
            w.table(canon.get(..n).ok_or(super::BAD)?, format, since)
                .map_err(store)?;
            let mut cur = a
                .open(tm.tree, Direction::Forward, Start::Edge, Start::Edge)
                .map_err(fail)?;
            loop {
                let got = a.next(&mut cur, &mut key, &mut row).map_err(fail)?;
                let Some((kl, vl)) = got else { break };
                rows += 1;
                if rows.is_multiple_of(ALIVE_ROWS) && !alive() {
                    return Err(STOPPED);
                }
                let k = key.get(..kl).ok_or(super::BAD)?;
                let v = row.get(..vl).ok_or(super::BAD)?;
                self.st.top = 0;
                self.st.work_limit = self.st.arena.len();
                self.load_row(t, k, v)
                    .map_err(|_| super::audit::UNDECODABLE)?;
                let cells = self.st.regs.get(ROW).ok_or(super::BAD)?.cells;
                let mut o = Out {
                    buf: &mut canon,
                    len: 0,
                    over: false,
                };
                o.put(&[1]);
                for (j, col) in tbl.columns.ids().enumerate() {
                    let col = s.columns().get(col as usize).ok_or(super::BAD)?;
                    let cell = *cells.get(j).ok_or(super::BAD)?;
                    let value = self.mem(&cx).value(cell).map_err(fail)?;
                    digest::put_value(col.ty, col.nullable, value, &mut |b| o.put(b))
                        .map_err(|_| super::audit::UNDECODABLE)?;
                }
                if o.over {
                    return Err(ExecError::Invalid("a row past its canonical bound"));
                }
                let n = o.len;
                w.row(canon.get(..n).ok_or(super::BAD)?).map_err(store)?;
            }
            a.close(cur);
            w.table_end().map_err(store)?;
        }
        self.st.top = 0;
        Ok(())
    }
}
