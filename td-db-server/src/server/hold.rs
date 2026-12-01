//! A backup's or verify's stream, on its connection's thread
//! (DESIGN.md §17). The writer has checkpointed and handed the
//! connection a hold on that checkpoint; from here the writer goes on.
//! A backup reads the checkpoint's blocks straight from the store file
//! into the slot's scratch, a frame at a time, and sends each only once
//! the hold is seen valid after the read; a verify sends its report's
//! lines. Either ends with a `Status`, or a refusal when the hold passed
//! `backup-max-ms`, the server stops, or the generation ends; a reader
//! that stops reading loses the connection within the write limit,
//! which drops the hold. The memory is the generation's `Audit`.

use super::admin::{self as adm, Body};
use super::{encode, Gen, Hold, Hub, St, DONE_AT};
use crate::audit::{self, VerifyError};
use std::fmt::Write as _;
use std::sync::{MutexGuard, TryLockError};
use std::time::Instant;
use td_db::backup::Producer;
use td_db_client::wire::{Answer, BODY_MAX};

/// A line past this many bytes of a frame's body flushes it first.
const LINE_ROOM: usize = 1024;

/// Write `out`'s first `n` bytes within the write limit.
fn write(st: &mut St<'_>, n: usize) -> bool {
    let limit = st.write_limit;
    let (Some(s), Some(b)) = (st.stream.as_mut(), st.out.as_slice().get(..n)) else {
        return false;
    };
    let ok = super::conn::write_by(s, b, Instant::now() + limit);
    if ok {
        st.last = Instant::now();
    }
    ok
}

fn send(st: &mut St<'_>, a: &Answer<'_>) -> bool {
    let n = encode(&mut st.out, a);
    write(st, n)
}

fn refuse(st: &mut St<'_>, message: &str) -> bool {
    let mut b = [0u8; 260];
    let n = adm::refused(&mut b, message);
    send(st, &Answer::Status(b.get(..n).unwrap_or_default()))
}

/// Refuse a `what` (backup or verify) whose hold the writer revoked for
/// space (DESIGN.md §17), saying how little is free: grow the store.
fn revoked(hub: &Hub<'_>, st: &mut St<'_>, what: &str) -> bool {
    let mut m = [0u8; 160];
    let mut w = Line::new(&mut m);
    let _ = match hub.db.available() {
        Ok(free) => write!(
            w,
            "the {what} was revoked: space, {free} blocks free; grow the store"
        ),
        Err(_) => write!(w, "the {what} was revoked: space"),
    };
    let n = w.len;
    refuse(
        st,
        std::str::from_utf8(m.get(..n).unwrap_or_default()).unwrap_or("revoked: space"),
    )
}

/// Send `scratch[..n]` as a `Stream` frame.
fn stream(st: &mut St<'_>, n: usize) -> bool {
    let St { out, scratch, .. } = &mut *st;
    let body = scratch.as_slice().get(..n).unwrap_or_default();
    let len = encode(out, &Answer::Stream(body));
    write(st, len)
}

/// The generation's `Audit`, unless a backup or verify holds it. One
/// that panicked holding it left nothing a later one relies on: each
/// starts its executor afresh and its budget is whole again, so the
/// poison is cleared rather than refusing every later one.
pub(crate) fn audit_free<'a, 's>(gen: &'a Gen<'s>) -> Option<MutexGuard<'a, super::Audit<'s>>> {
    match gen.audit.try_lock() {
        Ok(g) => Some(g),
        Err(TryLockError::WouldBlock) => None,
        Err(TryLockError::Poisoned(p)) => {
            gen.audit.clear_poison();
            Some(p.into_inner())
        }
    }
}

/// Serve the hold the writer left in `st`: false closes the connection.
pub(crate) fn serve(hub: &Hub<'_>, gen: &Gen<'_>, st: &mut St<'_>) -> bool {
    let Some(hold) = st.hold.take() else {
        return refuse(st, "no hold");
    };
    let Some(mut audit) = audit_free(gen) else {
        return refuse(st, "a backup or verify is running");
    };
    let super::Audit { exec, budget } = &mut *audit;
    if hold.backup {
        backup(hub, st, &hold, budget)
    } else {
        verify(hub, st, &hold, exec.as_mut(), budget)
    }
}

fn backup(hub: &Hub<'_>, st: &mut St<'_>, hold: &Hold<'_>, budget: &td_alloc::Budget) -> bool {
    let storage = *hub.db.cache().storage();
    let mut p = match Producer::new(storage, &hold.sb, budget) {
        Ok(p) => p,
        Err(e) => {
            let mut m = [0u8; 128];
            let mut w = Line::new(&mut m);
            let _ = write!(w, "the backup: {e}");
            let n = w.len;
            return refuse(
                st,
                std::str::from_utf8(m.get(..n).unwrap_or_default()).unwrap_or(""),
            );
        }
    };
    loop {
        if hub.ending() || !hub.running() {
            return refuse(st, "the server is stopping");
        }
        let n = {
            let room = st.scratch.get_mut(..BODY_MAX).unwrap_or_default();
            p.fill(room)
        };
        // Sent only once the hold is seen valid after the read: a read
        // that failed after the hold ended failed for that.
        // Why it ended read once it has: the space mark is set before
        // the revocation, so an invalid hold revoked for space shows it.
        if !hold.snap.valid() {
            if hold.snap.revoked_for_space() {
                return revoked(hub, st, "backup");
            }
            return refuse(st, "the backup passed backup-max-ms");
        }
        let Ok(n) = n else {
            return refuse(st, "the backup's read failed");
        };
        if n == 0 {
            break;
        }
        if !stream(st, n) {
            return false;
        }
    }
    let (frames, _, blocks) = p.counts();
    let mut b = [0u8; 32];
    let mut w = Body::ok(&mut b);
    w.u64(hold.sb.commit_seq).u64(frames).u64(blocks);
    let n = w.len();
    send(st, &Answer::Status(b.get(..n).unwrap_or_default()))
}

/// A fixed buffer `write!` fills, cut at its end.
struct Line<'b> {
    buf: &'b mut [u8],
    len: usize,
}

impl<'b> Line<'b> {
    fn new(buf: &'b mut [u8]) -> Self {
        Self { buf, len: 0 }
    }
}

impl std::fmt::Write for Line<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let end = self.len + s.len();
        let d = self.buf.get_mut(self.len..end).ok_or(std::fmt::Error)?;
        d.copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

fn verify(
    hub: &Hub<'_>,
    st: &mut St<'_>,
    hold: &Hold<'_>,
    exec: Option<&mut crate::exec::Executor<'_>>,
    budget: &td_alloc::Budget,
) -> bool {
    let storage = *hub.db.cache().storage();
    // Lines gather in the scratch, below `DONE_AT`, a frame at a time.
    let cap = BODY_MAX.min(DONE_AT);
    let mut used = 0usize;
    let mut alive = true;
    let r = {
        let mut line = |a: std::fmt::Arguments<'_>| -> bool {
            if !alive || hub.ending() || !hub.running() {
                alive = false;
                return false;
            }
            if used + LINE_ROOM > cap {
                alive = stream(st, used);
                used = 0;
            }
            let room = st.scratch.get_mut(used..cap).unwrap_or_default();
            let mut w = Line::new(room);
            if writeln!(w, "{a}").is_err() {
                // A line past the room: cut.
                w.len = w.len.min(LINE_ROOM);
            }
            used += w.len;
            alive
        };
        let alive = || !hub.ending() && hub.running();
        audit::run(
            storage, &hold.snap, &hold.sb, exec, budget, &alive, &mut line,
        )
    };
    if hub.ending() || !hub.running() || matches!(r, Err(VerifyError::Stopped)) {
        return refuse(st, "the server is stopping");
    }
    if !alive {
        return false;
    }
    if used > 0 && !stream(st, used) {
        return false;
    }
    match r {
        Ok(v) => {
            let mut b = [0u8; 96];
            let mut w = Body::ok(&mut b);
            w.u64(v.findings)
                .u64(v.commit_seq)
                .bytes(&v.state)
                .bytes(&v.receipts);
            let n = w.len();
            send(st, &Answer::Status(b.get(..n).unwrap_or_default()))
        }
        Err(VerifyError::Gone) => false,
        Err(VerifyError::Expired) => refuse(st, "the verify passed backup-max-ms"),
        Err(VerifyError::Revoked) => revoked(hub, st, "verify"),
        Err(e) => {
            let mut m = [0u8; 200];
            let mut w = Line::new(&mut m);
            let _ = write!(w, "{e}");
            let n = w.len;
            refuse(
                st,
                std::str::from_utf8(m.get(..n).unwrap_or_default()).unwrap_or("failed"),
            )
        }
    }
}
