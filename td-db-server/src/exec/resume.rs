//! A query's continuation (DESIGN.md §13, "Execution"; §16): a
//! partial `count`'s running count, then a position for each place,
//! a lookup the query can cut, joins and `exists` alike. A walk open
//! above the cut restarts at its row, the cut walk resumes past the
//! last key it read (or at a probe's end), an `exists` decided under
//! the rows restarted keeps its verdict, a given position not yet
//! reached is kept, and a place with none of these holds none. The
//! executor's tag closes it: a client returns it or is refused, and
//! its shape is still checked against the query.

use super::{ArgRef, Args, Ctx, ExecError, Executor, Fail};
use td_db::key::{self, KEY_MAX};
use td_db::types::Value;
use td_db_client::schema::{IndexKind, Run, LOOKUP_DEPTH};
use td_db_plan::{Instr, Lookup, Path, NO_PLACE, PLACES};
use td_primitives::sha::{Digest, Sha256};
use td_primitives::{ct, hmac};

/// The running count before the positions.
pub(crate) const HEAD: usize = 4;
/// A position's mode, lookup, rows and key length before its key.
pub(crate) const LEVEL_HEAD: usize = 9;
/// Restart at a row's key; resume past a whole key; no position at this
/// place; restart at a probe's end; resume below a probe's prefix; an
/// `exists` decided false, or true, under the rows restarted.
pub(crate) const AT: u8 = 0;
pub(crate) const PAST: u8 = 1;
pub(crate) const NONE: u8 = 2;
pub(crate) const AT_END: u8 = 3;
pub(crate) const PAST_PREFIX: u8 = 4;
pub(crate) const DECIDED_NO: u8 = 5;
pub(crate) const DECIDED_YES: u8 = 6;
/// The tag's bytes after the payload, and the format it authenticates.
pub(crate) const TAG: usize = 16;
const FORMAT: u8 = 1;

const FORGED: ExecError = ExecError::Invalid("a continuation this server did not give this call");

/// SHA-256 of the arguments, each value tagged by kind and a variable
/// one by its length, so distinct arguments never encode alike.
fn args_digest(args: &Args<'_>) -> [u8; 32] {
    let mut h = Sha256::new();
    let value = |h: &mut Sha256, v: &Value<'_>| match *v {
        Value::Null => h.update(&[0]),
        Value::Bool(b) => h.update(&[1, u8::from(b)]),
        Value::Uint(x) => {
            h.update(&[2]);
            h.update(&x.to_le_bytes());
        }
        Value::Int(x) => {
            h.update(&[3]);
            h.update(&x.to_le_bytes());
        }
        Value::Time(x) => {
            h.update(&[4]);
            h.update(&x.to_le_bytes());
        }
        Value::Bytes(b) => {
            h.update(&[5]);
            h.update(&(b.len() as u64).to_le_bytes());
            h.update(b);
        }
        Value::Text(t) => {
            h.update(&[6]);
            h.update(&(t.len() as u64).to_le_bytes());
            h.update(t.as_bytes());
        }
        Value::Blob(id) => {
            h.update(&[7]);
            h.update(id);
        }
    };
    h.update(&(args.len() as u64).to_le_bytes());
    for a in args.iter() {
        match a {
            ArgRef::Value(v) => {
                h.update(&[0]);
                value(&mut h, &v);
            }
            ArgRef::Array(vs) => {
                h.update(&[1]);
                h.update(&(vs.len() as u64).to_le_bytes());
                for v in vs.iter() {
                    value(&mut h, &v);
                }
            }
        }
    }
    h.finalize()
}

/// Whether a position's key is itself in the range resumed.
pub(crate) fn inclusive(mode: u8) -> bool {
    mode == AT || mode == AT_END
}

/// One place of the given continuation; its key is at `off`, `len`
/// bytes, in the continuation.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Resume {
    pub mode: u8,
    pub src: u32,
    /// The rows its lookup yielded before the position, so that its
    /// `limit` holds across pages.
    pub rows: u64,
    pub off: usize,
    pub len: usize,
}

const OTHER: ExecError = ExecError::Invalid("a continuation of another query");

fn bad() -> Fail {
    Fail::Invalid("a continuation the executor did not write")
}

fn le16(b: &[u8], at: usize) -> Result<u16, ExecError> {
    let x = b.get(at..at + 2).ok_or(OTHER)?;
    Ok(u16::from_le_bytes([
        *x.first().ok_or(OTHER)?,
        *x.get(1).ok_or(OTHER)?,
    ]))
}

fn le32(b: &[u8], at: usize) -> Result<u32, ExecError> {
    let x = b.get(at..at + 4).ok_or(OTHER)?;
    let a = <[u8; 4]>::try_from(x).map_err(|_| OTHER)?;
    Ok(u32::from_le_bytes(a))
}

/// One position at `at` in `cont`; where the next goes.
fn put_level(
    cont: &mut [u8],
    at: usize,
    mode: u8,
    src: u32,
    rows: u64,
    key: &[u8],
) -> Result<usize, Fail> {
    let len = u16::try_from(key.len()).map_err(|_| bad())?;
    // A lookup's `limit` is at most 4,096 and its probes 1,024.
    let rows = u16::try_from(rows).map_err(|_| bad())?;
    let end = at
        .checked_add(LEVEL_HEAD)
        .and_then(|x| x.checked_add(key.len()))
        .ok_or_else(bad)?;
    let dst = cont.get_mut(at..end).ok_or_else(bad)?;
    let (head, body) = dst.split_at_mut(LEVEL_HEAD);
    let [s0, s1, s2, s3] = src.to_le_bytes();
    let [r0, r1] = rows.to_le_bytes();
    let [l0, l1] = len.to_le_bytes();
    head.copy_from_slice(&[mode, s0, s1, s2, s3, r0, r1, l0, l1]);
    body.copy_from_slice(key);
    Ok(end)
}

impl Executor<'_> {
    /// Call `f` on every lookup query select `sel` can run: its sources
    /// and, through `exists`, theirs; with whether it holds its
    /// `exists`'s verdict.
    fn each_lookup(
        &self,
        sel: u32,
        depth: usize,
        f: &mut dyn FnMut(u32, &Lookup, bool) -> Result<(), ExecError>,
    ) -> Result<(), ExecError> {
        const PLAN: ExecError = ExecError::Invalid("a plan the planner did not make");
        if depth > LOOKUP_DEPTH {
            return Err(PLAN);
        }
        let sp = *self.p.selects().get(sel as usize).ok_or(PLAN)?;
        let verdict = if depth > 0 {
            self.verdict_place(sel)?
        } else {
            None
        };
        self.exists_in(sp.guard, false, depth, f)?;
        self.exists_in(sp.items, true, depth, f)?;
        for src in sp.sources.ids() {
            let l = *self.p.lookups().get(src as usize).ok_or(PLAN)?;
            f(src, &l, verdict == Some((usize::from(l.place), src)))?;
            self.exists_in(l.residual, false, depth, f)?;
        }
        Ok(())
    }

    /// The place an `exists` over select `sel` keeps its verdict at,
    /// its first source's with one, and that source. One with none
    /// makes only gets.
    pub(crate) fn verdict_place(&self, sel: u32) -> Result<Option<(usize, u32)>, ExecError> {
        const PLAN: ExecError = ExecError::Invalid("a plan the planner did not make");
        let sp = self.p.selects().get(sel as usize).ok_or(PLAN)?;
        for src in sp.sources.ids() {
            let l = self.p.lookups().get(src as usize).ok_or(PLAN)?;
            if l.place != NO_PLACE {
                return Ok(Some((usize::from(l.place), src)));
            }
        }
        Ok(None)
    }

    /// A given verdict at place `v` not yet spent: taken, and kept for
    /// this page's continuation.
    pub(crate) fn given_verdict(&mut self, v: usize) -> Result<Option<bool>, Fail> {
        if v >= self.st.nres || *self.st.res_used.get(v).ok_or_else(bad)? {
            return Ok(None);
        }
        let r = *self.st.res.get(v).ok_or_else(bad)?;
        let found = match r.mode {
            DECIDED_NO => false,
            DECIDED_YES => true,
            _ => return Ok(None),
        };
        *self.st.res_used.get_mut(v).ok_or_else(bad)? = true;
        *self.st.verdict.get_mut(v).ok_or_else(bad)? = Some((found, r.src));
        Ok(Some(found))
    }

    /// The lookups of the `exists` in a run of conditions or items.
    fn exists_in(
        &self,
        run: Run,
        items: bool,
        depth: usize,
        f: &mut dyn FnMut(u32, &Lookup, bool) -> Result<(), ExecError>,
    ) -> Result<(), ExecError> {
        const PLAN: ExecError = ExecError::Invalid("a plan the planner did not make");
        for k in run.ids() {
            let prog = if items {
                self.p.items().get(k as usize)
            } else {
                self.p.conds().get(k as usize)
            };
            let prog = self
                .p
                .programs()
                .get(*prog.ok_or(PLAN)? as usize)
                .ok_or(PLAN)?;
            for i in prog.code.ids() {
                if let Some(Instr::Exists(inner)) = self.p.instrs().get(i as usize) {
                    self.each_lookup(*inner, depth + 1, f)?;
                }
            }
        }
        Ok(())
    }

    /// Whether `key` is a whole row key of lookup `l`'s path, or, for a
    /// cut walk's position (a probe's end), within its key's bound.
    fn key_fits(&self, l: &Lookup, key: &[u8], row: bool) -> bool {
        let skip = |cols: &[td_db::types::Column], k: &[u8]| key::skip(cols, k).ok();
        match l.path {
            Path::Trigram { .. } => key.len() == 4,
            Path::Index(i) => {
                let (Ok(ix), Some(sx)) = (self.meta.index(i), self.s.indexes().get(i as usize))
                else {
                    return false;
                };
                if key.len() > sx.key_max as usize {
                    return false;
                }
                if !row {
                    return true;
                }
                // A plain entry's key is its parts and the suffix after
                // them; a unique one's its parts, the suffix only after
                // a null part.
                let Some(p) = skip(self.meta.cols(ix.parts), key) else {
                    return false;
                };
                (p == key.len() && ix.kind == IndexKind::Unique)
                    || key
                        .get(p..)
                        .and_then(|rest| skip(self.meta.cols(ix.suffix), rest))
                        .is_some_and(|q| p + q == key.len())
            }
            _ => {
                let (Ok(tm), Some(t)) = (
                    self.meta.table(l.table),
                    self.s.tables().get(l.table as usize),
                ) else {
                    return false;
                };
                if key.len() > t.key_max as usize {
                    return false;
                }
                !row || skip(self.meta.cols(tm.key), key) == Some(key.len())
            }
        }
    }

    /// Parse and check the continuation `cx.resume` given to query
    /// select `sel`, into `st.res`.
    pub(crate) fn resume(&mut self, cx: &Ctx<'_>, sel: u32) -> Result<(), ExecError> {
        let c = cx.resume;
        self.st.nres = 0;
        self.st.count_base = 0;
        if c.is_empty() {
            return Ok(());
        }
        // A walk is cut at its `scan` or at the query's storage reads.
        // Only one with a place reaches a `scan`, and one in a query
        // without places never reaches the reads: planning holds its
        // gets to 512, each at most a tree's height, 8 pages.
        let mut places = 0usize;
        self.each_lookup(sel, 0, &mut |_, l, _| {
            if l.place != NO_PLACE {
                places = places.max(usize::from(l.place) + 1);
            }
            Ok(())
        })?;
        if places == 0 {
            return Err(ExecError::Invalid("a continuation for a query never cut"));
        }
        let sp = *self.p.selects().get(sel as usize).ok_or(OTHER)?;
        let count = le32(c, 0)?;
        if count != 0 && !sp.count {
            return Err(OTHER);
        }
        let mut res = [Resume::default(); PLACES];
        let mut n = 0usize;
        let mut i = HEAD;
        while i < c.len() {
            let mode = *c.get(i).ok_or(OTHER)?;
            let src = le32(c, i + 1)?;
            let rows = u64::from(le16(c, i + 5)?);
            let len = usize::from(le16(c, i + 7)?);
            let off = i + LEVEL_HEAD;
            if mode > DECIDED_YES || n >= places || len > KEY_MAX || off + len > c.len() {
                return Err(OTHER);
            }
            *res.get_mut(n).ok_or(OTHER)? = Resume {
                mode,
                src,
                rows,
                off,
                len,
            };
            n += 1;
            i = off + len;
        }
        // A place may hold no position but the last, which holds one.
        for (d, r) in res.iter().take(n).enumerate() {
            let last = d + 1 == n;
            if r.mode == NONE && (last || r.src != 0 || r.rows != 0 || r.len != 0) {
                return Err(OTHER);
            }
            if r.mode == NONE {
                continue;
            }
            let key = c.get(r.off..r.off + r.len).ok_or(OTHER)?;
            let mut found = None;
            self.each_lookup(sel, 0, &mut |src, l, verdict| {
                if src == r.src && usize::from(l.place) == d {
                    found = Some((*l, verdict));
                }
                Ok(())
            })?;
            let (l, verdict) = found.ok_or(OTHER)?;
            // A verdict is an `exists`'s, at its place, and no more.
            if r.mode == DECIDED_NO || r.mode == DECIDED_YES {
                if !verdict || r.rows != 0 || r.len != 0 {
                    return Err(OTHER);
                }
                continue;
            }
            let most = if l.limit > 0 {
                u64::from(l.limit)
            } else {
                l.probes.max(1)
            };
            // A row's position is a whole key of its path; a probe's,
            // within its bound.
            let row = r.mode == AT || r.mode == PAST;
            if r.rows > most || !self.key_fits(&l, key, row) {
                return Err(OTHER);
            }
        }
        self.st.res = res;
        self.st.nres = n;
        self.st.count_base = u64::from(count);
        Ok(())
    }

    /// Whether the continuation written is `given`, or with none given
    /// holds nothing: the next page, from it, would be this one again.
    pub(crate) fn stalled(&self, given: &[u8]) -> bool {
        let out = self.st.cont.get(..self.st.cont_len).unwrap_or_default();
        out == given || (given.is_empty() && out == [0; HEAD])
    }

    /// The continuation's tag (DESIGN.md §16): HMAC-SHA-256 under the
    /// executor's key over the format, the catalog's schema digest, the
    /// statement, the caller, the arguments' digest and `payload`, its
    /// first [`TAG`] bytes. The digest makes another schema's token,
    /// whose statement of the same index may read otherwise, forged.
    pub(crate) fn tag(
        &self,
        statement: u16,
        caller: &str,
        args: &Args<'_>,
        payload: &[u8],
    ) -> Result<[u8; TAG], ExecError> {
        let role = u16::try_from(caller.len())
            .map_err(|_| ExecError::Invalid("a caller's name past 65,535 bytes"))?
            .to_le_bytes();
        let sum = args_digest(args);
        let mac = hmac::mac::<Sha256>(
            &self.st.cont_key,
            &[
                &[FORMAT],
                self.c.digest(),
                &statement.to_le_bytes(),
                &role,
                caller.as_bytes(),
                &sum,
                payload,
            ],
        );
        let mut t = [0; TAG];
        for (d, s) in t.iter_mut().zip(mac.iter()) {
            *d = *s;
        }
        Ok(t)
    }

    /// The payload of a continuation whose tag holds for this call, or
    /// refused.
    pub(crate) fn verified<'c>(
        &self,
        statement: u16,
        caller: &str,
        args: &Args<'_>,
        c: &'c [u8],
    ) -> Result<&'c [u8], ExecError> {
        let n = c.len().checked_sub(TAG).ok_or(FORGED)?;
        let (payload, tag) = c.split_at(n);
        if !ct::eq(&self.tag(statement, caller, args, payload)?, tag) {
            return Err(FORGED);
        }
        Ok(payload)
    }

    /// Write the continuation of a query cut in its walk at place `k`
    /// (none for a walk of one full unique key), whose own count is
    /// `rows`, whose given position was `given` and whose rows the
    /// places `under` run beneath: each other walk open restarts at
    /// its row, the cut walk goes from its position, or from its given
    /// one if it has read nothing since, an `exists` decided under the
    /// rows restarted keeps its verdict, and a given position not yet
    /// reached and not left behind is kept, so an outer row's `exists`
    /// is not judged again nor loses another lookup's place.
    pub(crate) fn cut(
        &mut self,
        cx: &Ctx<'_>,
        k: Option<usize>,
        rows: u64,
        given: Option<Resume>,
        under: (u8, u8),
    ) -> Result<(), Fail> {
        self.st
            .cont
            .get_mut(..HEAD)
            .ok_or_else(bad)?
            .copy_from_slice(&[0; HEAD]);
        // Under a cut walk with a position of its own, verdicts were of
        // a row it is past; one that has read nothing is on none.
        let moved = match k {
            Some(j) => self.st.pos_len.get(j).ok_or_else(bad)?.is_some(),
            None => false,
        };
        let mut out = HEAD;
        // Positions written, NONE ones awaiting a later one.
        let mut m = 0usize;
        for i in 0..PLACES {
            let open = *self.st.open_at.get(i).ok_or_else(bad)?;
            let own = *self.st.pos_len.get(i).ok_or_else(bad)?;
            let src = *self.st.pos_src.get(i).ok_or_else(bad)?;
            let mine = match own {
                Some(len) if k == Some(i) => {
                    Some((*self.st.pos_mode.get(i).ok_or_else(bad)?, rows, len))
                }
                Some(len) if open => Some((AT, *self.st.pos_rows.get(i).ok_or_else(bad)?, len)),
                _ => None,
            };
            let past = moved && (usize::from(under.0)..usize::from(under.1)).contains(&i);
            let decided = match *self.st.verdict.get(i).ok_or_else(bad)? {
                Some((yes, s)) if !open && !past && k != Some(i) => Some((yes, s)),
                _ => None,
            };
            let kept = if k == Some(i) {
                given.filter(|_| own.is_none())
            } else if open || i >= self.st.nres || *self.st.res_used.get(i).ok_or_else(bad)? {
                None
            } else {
                self.st.res.get(i).copied().filter(|r| r.mode != NONE)
            };
            if mine.is_none() && decided.is_none() && kept.is_none() {
                continue;
            }
            for _ in m..i {
                out = put_level(&mut self.st.cont, out, NONE, 0, 0, &[])?;
            }
            match (mine, decided, kept) {
                (Some((mode, n, len)), _, _) => {
                    let at = i.checked_mul(KEY_MAX).ok_or_else(bad)?;
                    let key = self.st.pos.get(at..at + len).ok_or_else(bad)?;
                    out = put_level(&mut self.st.cont, out, mode, src, n, key)?;
                }
                (None, Some((yes, s)), _) => {
                    let mode = if yes { DECIDED_YES } else { DECIDED_NO };
                    out = put_level(&mut self.st.cont, out, mode, s, 0, &[])?;
                }
                (None, None, Some(rp)) => {
                    let key = cx.resume.get(rp.off..rp.off + rp.len).ok_or_else(bad)?;
                    out = put_level(&mut self.st.cont, out, rp.mode, rp.src, rp.rows, key)?;
                }
                (None, None, None) => {}
            }
            m = i + 1;
        }
        self.st.cont_len = out;
        Ok(())
    }
}
