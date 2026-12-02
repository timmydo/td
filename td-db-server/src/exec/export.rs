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
use td_db::digest::{self, Canon, STATE_TAG};
use td_db::engine::SCHEMA_LEDGER;
use td_db::error::Error;
use td_db::export::{
    blob_body, blob_frames_len, index_entry, Counts, Header, Writer, BODY_MAX, DATA_MAX, END,
    ENTRY, INDEX_ENTRIES, KIND_BLOB, KIND_DATA, KIND_END, KIND_FORMATS, KIND_HEADER, KIND_INDEX,
    KIND_LEDGER, KIND_ROWS, KIND_SOURCE, KIND_TABLE,
};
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

/// A bug guard: the bytes written are not the state digested.
const ANOTHER_STATE: ExecError =
    ExecError::Invalid("an export's tables are not the state it digested");

fn store(e: Error) -> ExecError {
    ExecError::Store(e)
}

/// Write the export of `snap` to `sink` (DESIGN.md §17). `exec` is the
/// store's schema's executor, none for a store without one; `of` names
/// the store. `alive` is asked every [`ALIVE_ROWS`] rows and before each
/// blob's piece and index entry; false ends it, refused. A row that
/// does not decode refuses the export, as it refuses the state digest.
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
    let mut w = Writer::new(sink);
    w.frame(KIND_HEADER, &header.encode()).map_err(store)?;
    for piece in source.chunks(BODY_MAX) {
        w.frame(KIND_SOURCE, piece).map_err(store)?;
    }
    if exec.is_some() {
        digest::each_row(snap, SCHEMA_LEDGER, |k, v| {
            let n = k.len() + v.len();
            let body = fb.get_mut(..n).ok_or(Error::Invalid("a ledger row"))?;
            let (dk, dv) = body.split_at_mut(k.len());
            dk.copy_from_slice(k);
            dv.copy_from_slice(v);
            w.frame(KIND_LEDGER, body)
        })
        .map_err(store)?;
    }
    let mut check = Canon::new(STATE_TAG);
    check.u64(version);
    check.bytes(&schema_digest);
    let mut c = Counts::default();
    if let Some(ex) = exec {
        let (tables, rows) = ex.export_tables(snap, budget, alive, &mut w, &mut fb, &mut check)?;
        c.tables = tables;
        c.rows = rows;
    }
    w.frame(KIND_END, END).map_err(store)?;
    check.bytes(END);
    let blob_start = w.offset();
    let (blobs, bytes) = export_blobs(snap, alive, &mut w, &mut fb, &mut check)?;
    c.blobs = blobs;
    c.blob_bytes = bytes;
    w.frame(KIND_END, END).map_err(store)?;
    check.bytes(END);
    if check.finish() != state {
        return Err(ANOTHER_STATE);
    }
    c.index_at = w.offset();
    export_index(snap, blob_start, alive, &mut w, &mut fb)?;
    let sha256 = w.trailer(&c).map_err(store)?;
    Ok(Exported {
        header,
        frames: w.frames(),
        bytes: w.offset(),
        counts: c,
        sha256,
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

/// Each blob's frame and data, in id order: their count and bytes.
fn export_blobs<S: Storage, C: Clock>(
    snap: &Snapshot<'_, S, C>,
    alive: &dyn Fn() -> bool,
    w: &mut Writer<'_>,
    fb: &mut [u8],
    check: &mut Canon,
) -> Result<(u64, u64), ExecError> {
    let (mut n, mut bytes) = (0u64, 0u64);
    each_blob(snap, |id, length, refs| {
        let body = blob_body(id, length, refs);
        w.frame(KIND_BLOB, &body).map_err(store)?;
        check.bytes(&body);
        let reader = snap
            .blob(id)
            .map_err(store)?
            .ok_or(ExecError::Invalid("a blob its head names is gone"))?;
        let mut at = 0u64;
        while at < length {
            if !alive() {
                return Err(STOPPED);
            }
            let want = usize::try_from((length - at).min(DATA_MAX as u64)).unwrap_or(DATA_MAX);
            let piece = fb.get_mut(..want).ok_or(super::ALLOC)?;
            let got = reader.read(at, piece).map_err(store)?;
            if got != want {
                return Err(ExecError::Invalid("a blob shorter than its head"));
            }
            w.frame(KIND_DATA, piece).map_err(store)?;
            at += want as u64;
        }
        n += 1;
        bytes = bytes.saturating_add(length);
        Ok(())
    })?;
    Ok((n, bytes))
}

/// The index: each blob's id and the offset of its frame, which a blob
/// of a given length places exactly, from `start`. `alive` is asked
/// before each entry, as the blobs' pass asks it before each piece.
fn export_index<S: Storage, C: Clock>(
    snap: &Snapshot<'_, S, C>,
    start: u64,
    alive: &dyn Fn() -> bool,
    w: &mut Writer<'_>,
    fb: &mut [u8],
) -> Result<(), ExecError> {
    let mut at = start;
    let mut used = 0usize;
    each_blob(snap, |id, length, _| {
        if !alive() {
            return Err(STOPPED);
        }
        let e = index_entry(id, at);
        fb.get_mut(used..used + ENTRY)
            .ok_or(super::ALLOC)?
            .copy_from_slice(&e);
        used += ENTRY;
        at = at.saturating_add(blob_frames_len(length));
        if used == INDEX_ENTRIES * ENTRY {
            w.frame(KIND_INDEX, fb.get(..used).unwrap_or_default())
                .map_err(store)?;
            used = 0;
        }
        Ok(())
    })?;
    if used > 0 {
        w.frame(KIND_INDEX, fb.get(..used).unwrap_or_default())
            .map_err(store)?;
    }
    Ok(())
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
    /// Each table in name order: its frame, its rows in primary key
    /// order, a rows frame at a time in `fb`, and its end; digested into
    /// `check` as written. The tables and rows.
    fn export_tables<S: Storage, C: Clock>(
        &mut self,
        snap: &Snapshot<'_, S, C>,
        budget: &Budget,
        alive: &dyn Fn() -> bool,
        w: &mut Writer<'_>,
        fb: &mut [u8],
        check: &mut Canon,
    ) -> Result<(u64, u64), ExecError> {
        let s = self.s;
        let order = by_name(s, budget)?;
        let mut key = BudgetVec::filled(budget, KEY_MAX, 0u8).map_err(|_| super::ALLOC)?;
        let mut row = BudgetVec::filled(budget, ROW_MAX, 0u8).map_err(|_| super::ALLOC)?;
        let mut canon = BudgetVec::filled(budget, CANON_ROW, 0u8).map_err(|_| super::ALLOC)?;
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
        let mut a = SnapAccess {
            snap,
            visits: 0,
            pages: u64::MAX,
            heights: [(0, 0); super::access::HEIGHTS],
        };
        let fail = |f: Fail| match f {
            Fail::Stop(td_db::txn::Stop::Error(e)) => ExecError::Store(e),
            Fail::Invalid(m) => ExecError::Invalid(m),
            Fail::Sink(e) => e,
            _ => ExecError::Invalid("an export's read"),
        };
        let (mut tables, mut rows) = (0u64, 0u64);
        for &t in order.iter() {
            let tbl = *s.tables().get(t as usize).ok_or(super::BAD)?;
            let tm = self.meta.table(t).map_err(fail)?;
            // The table frame: the digest's own bytes.
            let n = table_frame(s, t, fb).ok_or(super::BAD)?;
            let body = fb.get(..n).ok_or(super::BAD)?;
            w.frame(KIND_TABLE, body).map_err(store)?;
            check.bytes(body);
            tables += 1;
            // Its row formats: the catalog's, not the digest's.
            let format = *self.c.formats().get(t as usize).ok_or(super::BAD)?;
            let mut o = Out {
                buf: &mut *fb,
                len: 0,
                over: false,
            };
            o.put(&format.to_be_bytes());
            for col in tbl.columns.ids() {
                let since = *self.c.since().get(col as usize).ok_or(super::BAD)?;
                o.put(&since.to_be_bytes());
            }
            if o.over {
                return Err(super::BAD);
            }
            let n = o.len;
            w.frame(KIND_FORMATS, fb.get(..n).ok_or(super::BAD)?)
                .map_err(store)?;
            let mut used = 0usize;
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
                if used + n > BODY_MAX {
                    let body = fb.get(..used).ok_or(super::BAD)?;
                    w.frame(KIND_ROWS, body).map_err(store)?;
                    check.bytes(body);
                    used = 0;
                }
                fb.get_mut(used..used + n)
                    .ok_or(super::BAD)?
                    .copy_from_slice(canon.get(..n).ok_or(super::BAD)?);
                used += n;
            }
            a.close(cur);
            if used > 0 {
                let body = fb.get(..used).ok_or(super::BAD)?;
                w.frame(KIND_ROWS, body).map_err(store)?;
                check.bytes(body);
            }
            w.frame(KIND_END, END).map_err(store)?;
            check.bytes(END);
        }
        self.st.top = 0;
        Ok((tables, rows))
    }
}
