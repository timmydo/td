//! Trigram index oracles (DESIGN.md §14, §19): the counter, the cap
//! and the merge threshold; merges in slices with inserts and deletes
//! between them, postings held to the reference's sets, a merge keeping
//! every number and the stale count exactly the deleted rows' numbers
//! until a vacuum drops them; searches over every mix of pending,
//! merged, overflow and deleted rows, whole and paged, held to the
//! reference's candidates; the bounds of a merge step and a search;
//! pending entries of another shape refused alike; deletes of more
//! pending parts than the cache holds, and in each place of a slice;
//! allocation; a seeded random workload.

use super::model::{Ever, Model, O};
use super::*;
use std::collections::BTreeSet;

/// A trigram index's trees from its first.
const BACK: u32 = 1;
const PENDING: u32 = 2;
const POSTINGS: u32 = 3;
const COUNTS: u32 = 4;

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes(b.try_into().unwrap())
}

/// The trigram indexes of the schema, by declaration index.
pub(super) fn trigram_indexes(s: &Schema<'_>) -> Vec<usize> {
    (0..s.indexes().len())
        .filter(|&i| s.indexes()[i].kind == IndexKind::Trigram)
        .collect()
}

/// Index `ii`'s number tree: its mappings exact; the counter's next
/// number exact, its pending exact or, while a slice is under way,
/// short by at most the slice's live rows; its total the numbers the
/// postings hold, and its stale exactly those whose row is gone.
pub(super) fn check_back(
    e: &Eng<'_>,
    m: &Model<'_>,
    base: u32,
    ii: usize,
    want: &BTreeMap<u32, BTreeMap<Vec<u8>, Vec<u8>>>,
) {
    let slice: BTreeSet<u32> = m.st.slice[ii].iter().flatten().copied().collect();
    let in_slice: u32 = m.st.docs[ii]
        .values()
        .filter(|d| slice.contains(&d.num))
        .count() as u32;
    let live: BTreeSet<u32> = m.st.docs[ii].values().map(|d| d.num).collect();
    let nums: Vec<u32> = dump(e, base + POSTINGS)
        .values()
        .flat_map(|v| v.chunks(4).map(be32).collect::<Vec<_>>())
        .collect();
    let gone = nums.iter().filter(|n| !live.contains(n)).count() as u32;
    let got = dump(e, base + BACK);
    let w = &want[&(base + BACK)];
    for (k, v) in w {
        if k.is_empty() {
            let g = &got[k];
            assert_eq!(g.len(), 16);
            assert_eq!(&g[..4], &v[..4], "next number");
            let (p, most) = (be32(&g[4..8]), be32(&v[4..]));
            assert!(p <= most && p + in_slice >= most, "pending {p} of {most}");
            assert_eq!(be32(&g[8..12]), nums.len() as u32, "postings' total");
            assert_eq!(be32(&g[12..]), gone, "counted stale");
        } else {
            assert_eq!(got.get(k), Some(v));
        }
    }
    assert_eq!(got.len(), w.len());
}

/// Index `ii`'s pending parts while a slice is under way: its rows'
/// parts may be partly deleted, from part 0 on.
pub(super) fn check_slice_pending(
    e: &Eng<'_>,
    m: &Model<'_>,
    base: u32,
    ii: usize,
    want: &BTreeMap<u32, BTreeMap<Vec<u8>, Vec<u8>>>,
) {
    let slice: BTreeSet<u32> = m.st.slice[ii].iter().flatten().copied().collect();
    // Pending: a slice row's parts a suffix of its own.
    let got = dump(e, base + PENDING);
    let w = &want[&(base + PENDING)];
    let num = |k: &[u8]| be32(&k[k.len() - 5..k.len() - 1]);
    for (k, v) in &got {
        assert_eq!(w.get(k), Some(v), "a pending part the reference lacks");
    }
    for (k, v) in w {
        if got.contains_key(k) {
            continue;
        }
        let n = num(k);
        assert!(slice.contains(&n), "pending part of {n} missing");
        // A part missing: so is every part before it.
        let later = got
            .keys()
            .any(|g| num(g) == n && g[g.len() - 1] < k[k.len() - 1]);
        assert!(!later, "{n}'s parts deleted out of order");
        let _ = v;
    }
}

/// Index `ii`'s postings and counts held to the reference's sets: each
/// list's blocks ascending, at most 960 numbers, keyed by their first,
/// apart from the next; every number one a slice took with the list's
/// trigram (or overflow); every merged live row in each of its lists;
/// each count the numbers its list's blocks hold; the merge's progress
/// there exactly while the reference has a slice under way.
pub(super) fn check_postings(e: &Eng<'_>, m: &Model<'_>, base: u32, ii: usize) {
    let post = dump(e, base + POSTINGS);
    let counts = dump(e, base + COUNTS);
    let mut lists: BTreeMap<Vec<u8>, Vec<u32>> = BTreeMap::new();
    for (k, v) in &post {
        let prefix = k[..k.len() - 4].to_vec();
        let first = be32(&k[k.len() - 4..]);
        let nums: Vec<u32> = v.chunks(4).map(be32).collect();
        assert!(
            !nums.is_empty() && nums.len() <= 960,
            "a block of {}",
            nums.len()
        );
        assert_eq!(nums[0], first, "a block keyed by its first");
        assert!(nums.windows(2).all(|w| w[0] < w[1]), "a block ascending");
        let l = lists.entry(prefix).or_default();
        if let Some(&last) = l.last() {
            assert!(last < first, "blocks apart and ascending");
        }
        l.extend(nums);
    }
    let ever: &Ever = &m.st.ever[ii];
    for (prefix, nums) in &lists {
        let scope = &prefix[..prefix.len() - 4];
        let list = be32(&prefix[prefix.len() - 4..]);
        for n in nums {
            let (s, set) = ever.get(n).unwrap_or_else(|| panic!("{n} never merged"));
            assert_eq!(&s[..], scope, "{n} in another scope's list");
            let holds = match set {
                None => list == OVERFLOW_LIST,
                Some(set) => set.binary_search(&list).is_ok(),
            };
            assert!(holds, "{n} in list {list:x} it lacks");
        }
        let c = counts.get(prefix).map(|v| be32(v));
        assert_eq!(c, Some(nums.len() as u32), "list {list:x}'s count");
    }
    for k in counts.keys() {
        let progress = k.is_empty() || k == &[0];
        assert!(progress || lists.contains_key(k), "a count with no list");
    }
    assert_eq!(
        counts.contains_key(&vec![]),
        m.st.slice[ii].is_some(),
        "a merge's progress"
    );
    for d in m.st.docs[ii].values().filter(|d| d.merged) {
        let ids: Vec<u32> = match &d.set {
            None => vec![OVERFLOW_LIST],
            Some(set) => set.clone(),
        };
        for id in ids {
            let mut prefix = d.scope.clone();
            prefix.extend(id.to_be_bytes());
            let l = lists.get(&prefix).map(Vec::as_slice).unwrap_or_default();
            assert!(
                l.binary_search(&d.num).is_ok(),
                "{} missing from {id:x}",
                d.num
            );
        }
    }
}

/// Whether statement `st` is a `contains` query.
pub(super) fn is_search(ex: &Executor<'_>, st: u16) -> bool {
    let Some(Body::Query(sel)) = ex.p.statement(st).map(|x| x.body) else {
        return false;
    };
    let src = ex.p.selects()[sel as usize].sources.start;
    matches!(
        ex.p.lookups()[src as usize].path,
        td_db_plan::Path::Trigram { .. }
    )
}

/// A search's rows, all its pages', held to the reference: each a
/// candidate it admits, in ascending document number, none twice; the
/// true matches among them every true match up to the last, all of
/// them unless the `limit` stopped it.
pub(super) fn check_search(m: &Model<'_>, st: u16, a: &[MArg], role: &str, rows: &[Vec<u8>]) {
    let cands = m.search(st, a, role);
    let td_db_client::schema::Body::Query(sel) = m.s.statements()[st as usize].body else {
        panic!()
    };
    let limit = m.s.selects()[sel as usize].bounds.limit as usize;
    let mut at = 0usize;
    let mut got = vec![];
    for r in rows {
        let i = (at..cands.len())
            .find(|&i| &cands[i].0 == r)
            .unwrap_or_else(|| panic!("{r:?}: not a candidate, or out of order"));
        if cands[i].1 {
            got.push(r.clone());
        }
        at = i + 1;
    }
    let reached = if limit > 0 && rows.len() >= limit {
        at
    } else {
        cands.len()
    };
    let want: Vec<Vec<u8>> = cands[..reached]
        .iter()
        .filter(|c| c.1)
        .map(|c| c.0.clone())
        .collect();
    assert_eq!(got, want, "a search's true matches");
}

/// What the reference holds of a merge step: whether one was under way
/// before it, and the postings then, to find the blocks it rewrote.
pub(super) struct Before {
    merging: bool,
    post: BTreeMap<Vec<u8>, Vec<u8>>,
}

pub(super) fn before(e: &Eng<'_>, base: u32) -> Before {
    Before {
        merging: dump(e, base + COUNTS).contains_key(&vec![]),
        post: dump(e, base + POSTINGS),
    }
}

/// Bring the reference along a merge step the store committed: a slice
/// begun, ended or both; and every list keeps each number it held, a
/// deleted row's included, adding only numbers past them.
pub(super) fn after(e: &Eng<'_>, m: &mut Model<'_>, base: u32, ii: usize, b: &Before) {
    let merging = dump(e, base + COUNTS).contains_key(&vec![]);
    if !b.merging && m.pending(ii) > 0 && m.st.slice[ii].is_none() {
        m.merge_start(ii);
    }
    if !merging {
        m.merge_end(ii);
    }
    let lists = |post: &BTreeMap<Vec<u8>, Vec<u8>>| {
        let mut l: BTreeMap<Vec<u8>, Vec<u32>> = BTreeMap::new();
        for (k, v) in post {
            l.entry(k[..k.len() - 4].to_vec())
                .or_default()
                .extend(v.chunks(4).map(be32));
        }
        l
    };
    let now = lists(&dump(e, base + POSTINGS));
    for (prefix, held) in lists(&b.post) {
        let got = now.get(&prefix).map(Vec::as_slice).unwrap_or_default();
        assert!(got.starts_with(&held), "a merge dropped a number");
    }
}

/// Run one merge step of index `ii` with `slice`: its outcome.
pub(super) fn merge(
    e: &mut Eng<'_>,
    ex: &mut Executor<'_>,
    w: &mut World<'_>,
    ii: usize,
    slice: u32,
) -> Outcome {
    let base = w.cat.indexes()[ii];
    let b = before(e, base);
    let prog = ex.trigram_merge(ii as u32, slice);
    let r = req(e, &prog);
    let o = e.run_group(&[Request::Txn(r)]).unwrap().results()[0];
    if matches!(o, Outcome::Committed(_)) {
        after(e, &mut w.m, base, ii, &b);
    }
    check_state(e, &w.m, w.cat);
    o
}

/// The pending rows and merge state as a snapshot reads them.
pub(super) fn state(e: &Eng<'_>, ex: &Executor<'_>, ii: usize) -> TrigramState {
    let snap = e.snapshot().unwrap();
    ex.trigram_state(&snap, ii as u32).unwrap()
}

/// Merge index `ii` until nothing is pending or under way; the steps.
pub(super) fn merge_all(
    e: &mut Eng<'_>,
    ex: &mut Executor<'_>,
    w: &mut World<'_>,
    ii: usize,
    slice: u32,
) -> usize {
    let mut steps = 0;
    loop {
        let s = state(e, ex, ii);
        if s.pending == 0 && !s.merging {
            return steps;
        }
        let o = merge(e, ex, w, ii, slice);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        steps += 1;
        assert!(steps < 100_000, "no end of merging");
    }
}

const TRI: &str = "
store tri version 1;
role r;
table doc { a u32, id u32, w text(300)?, primary key (a, id), trigram index tri (a; w), }
table bd { a u32, id u32, body blob, primary key (a, id), trigram index bdt (a; body), }
command put(a u32, id u32, w text(300)?) for r { insert doc (a, id, w) values ($a, $id, $w); }
command del(a u32, id u32) for r { delete from doc where a = $a and id = $id; }
command edit(a u32, id u32, w text(300)?) for r {
    update doc set w = $w where a = $a and id = $id; }
command put_bd(a u32, id u32, body blob) for r {
    insert bd (a, id, body) values ($a, $id, $body); }
command del_bd(a u32, id u32) for r { delete from bd where a = $a and id = $id; }
query find(a u32, term text(64)) for r {
    select id from doc where a = $a and w contains $term limit 4096 scan 20000 }
query page(a u32, term text(64)) for r {
    select id from doc where a = $a and w contains $term limit 4096 scan 40 }
query first(a u32, term text(64)) for r {
    select id from doc where a = $a and w contains $term limit 3 scan 20000 }
query find_long(a u32, term text(6000)) for r {
    select id from doc where a = $a and w contains $term limit 4096 scan 20000 }
query find_bd(a u32, term text(64)) for r {
    select id from bd where a = $a and body contains $term limit 4096 scan 20000 }
query page_bd(a u32, term text(64)) for r {
    select id from bd where a = $a and body contains $term limit 4096 scan 40 }
query find_bd5(a u32, term bytes(5)) for r {
    select id from bd where a = $a and body contains $term limit 4096 scan 20000 }
";

/// The text index's and the blob index's declaration indexes.
const DOC: usize = 0;
const BD: usize = 1;

fn tri_world<R>(
    f: impl FnOnce(&SDb<'_>, &mut Eng<'_>, &mut Executor<'_>, &mut World<'_>) -> R,
) -> R {
    tri_world_in(&budget(), f)
}

fn tri_world_in<R>(
    memory: &td_alloc::Budget,
    f: impl FnOnce(&SDb<'_>, &mut Eng<'_>, &mut Executor<'_>, &mut World<'_>) -> R,
) -> R {
    let s = schema(TRI);
    let p = plans(&s);
    with_store_in(memory, |db, e| {
        let cat = bootstrap(e, &s);
        let mut ex = Executor::new(&s, &p, &cat, &key(), memory).unwrap();
        let mut w = World {
            s: &s,
            cat: &cat,
            m: Model::new(&s, NOW),
        };
        f(db, e, &mut ex, &mut w)
    })
}

type Rows = Vec<(u64, u64, String)>;

/// Insert text rows, 64 calls a transaction.
fn put_rows(
    e: &mut Eng<'_>,
    ex: &mut Executor<'_>,
    w: &mut World<'_>,
    rows: &[(u64, u64, String)],
) {
    for chunk in rows.chunks(64) {
        let calls: Vec<(&str, Vec<MArg>)> = chunk
            .iter()
            .map(|(a, id, text)| ("put", vec![u(*a), u(*id), t(text)]))
            .collect();
        w.both(e, ex, "r", &calls, &[]).unwrap();
    }
}

fn row(a: u64, id: u64, text: &str) -> (u64, u64, String) {
    (a, id, text.to_string())
}

/// A search, whole and paged, held to the reference, each page's work
/// within the plan's visits; its rows.
fn search(e: &Eng<'_>, ex: &mut Executor<'_>, w: &World<'_>, name: &str, a: &[MArg]) -> usize {
    let st = w.st(name);
    let bound = ex.p.statement(st).unwrap().bounds.visits;
    let mut rows = vec![];
    let mut cont: Option<Vec<u8>> = None;
    for _ in 0..1_000 {
        let (d, page, next) = query(e, ex, "r", st, a, cont.as_deref()).unwrap();
        assert!(d.work <= bound, "{name}: {} past {bound}", d.work);
        rows.extend(page);
        if !d.partial {
            check_search(&w.m, st, a, "r", &rows);
            return rows.len();
        }
        cont = Some(next);
    }
    panic!("{name} {a:?}: no end of pages")
}

const WORDS: &[&str] = &[
    "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india", "juliet",
    "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo",
];

/// Every term worth asking of the rows' words: whole words, their
/// insides, pairs, short terms and ones nothing holds.
fn terms() -> Vec<String> {
    let mut v: Vec<String> = vec!["".into(), "o".into(), "ab".into(), "zzzz".into()];
    for (i, w) in WORDS.iter().enumerate() {
        v.push(w.to_string());
        if w.len() > 4 {
            v.push(w[1..w.len() - 1].to_string());
        }
        let next = WORDS[(i + 1) % WORDS.len()];
        v.push(format!("{w} {next}"));
    }
    v
}

fn text(rng: &mut Rng) -> String {
    let n = 1 + rng.below(5) as usize;
    (0..n)
        .map(|_| *rng.pick(WORDS))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Every term searched in each scope, whole and paged.
fn search_all(e: &Eng<'_>, ex: &mut Executor<'_>, w: &World<'_>, scopes: &[u64]) {
    for term in terms() {
        for &a in scopes {
            let args = [u(a), t(&term)];
            search(e, ex, w, "find", &args);
            search(e, ex, w, "page", &args);
            search(e, ex, w, "first", &args);
        }
    }
}

/// Upload `body` and insert it as a blob row: an overflow one when
/// `over`.
fn put_blob(
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    ex: &mut Executor<'_>,
    w: &mut World<'_>,
    (a, id): (u64, u64),
    body: &[u8],
    over: bool,
) {
    let set = if over { None } else { model::trigrams(body) };
    put_set(db, e, ex, w, (a, id), body, set);
}

/// Upload `body` and insert it as a blob row whose connection gave
/// `set`, `None` for overflow.
fn put_set(
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    ex: &mut Executor<'_>,
    w: &mut World<'_>,
    (a, id): (u64, u64),
    body: &[u8],
    set: Option<Vec<u32>>,
) {
    let tk = upload(db, body);
    let sum = td_db::checksum::sha256(body);
    w.m.blob_sets.insert(sum, set.clone());
    let up = [Upload {
        add: tk.add(),
        trigrams: set.as_deref(),
    }];
    let args = vec![u(a), u(id), MArg::V(O::Blob(sum))];
    w.both(e, ex, "r", &[("put_bd", args)], &up).unwrap();
}

#[test]
fn the_cap_refuses_at_1024_until_a_merge() {
    tri_world(|_, e, ex, w| {
        let rows: Rows = (0..1023u64)
            .map(|i| row(1 + i % 3, i, &format!("row {i} {}", WORDS[i as usize % 18])))
            .collect();
        // 256 pending: no merge due; 257: one.
        put_rows(e, ex, w, &rows[..256]);
        assert_eq!(state(e, ex, DOC).pending, 256);
        assert!(!state(e, ex, DOC).needs_merge());
        put_rows(e, ex, w, &rows[256..257]);
        assert!(state(e, ex, DOC).needs_merge());
        put_rows(e, ex, w, &rows[257..]);
        assert_eq!(state(e, ex, DOC).pending, 1023);
        // At 1,023 an insert commits; at 1,024 it is Busy, retryable,
        // and nothing of it applied.
        let put = |id: u64| vec![u(1), u(id), t("one more")];
        w.both(e, ex, "r", &[("put", put(5000))], &[]).unwrap();
        assert_eq!(state(e, ex, DOC).pending, 1024);
        let st = w.st("put");
        let busy = Outcome::Rejected(td_db::error::Error::Busy(BUSY_TRIGRAM));
        let a = put(5001);
        assert_eq!(command(e, ex, "r", &[(st, &a, &[])]).0, busy);
        check_state(e, &w.m, w.cat);
        // A delete of a pending row frees a place; so does a merge.
        w.both(e, ex, "r", &[("del", vec![u(1), u(0)])], &[])
            .unwrap();
        w.both(e, ex, "r", &[("put", put(5001))], &[]).unwrap();
        let a = put(5002);
        assert_eq!(command(e, ex, "r", &[(st, &a, &[])]).0, busy);
        while state(e, ex, DOC).pending >= 1024 {
            assert!(matches!(merge(e, ex, w, DOC, 64), Outcome::Committed(_)));
        }
        w.both(e, ex, "r", &[("put", put(5002))], &[]).unwrap();
        // The other index's pending rows are its own.
        assert_eq!(state(e, ex, BD).pending, 0);
        merge_all(e, ex, w, DOC, MERGE_SLICE);
        let s = state(e, ex, DOC);
        assert_eq!((s.pending, s.merging), (0, false));
        for term in ["row 1", "one more", "alpha", "row 10 "] {
            for a in 1..=3 {
                search(e, ex, w, "find", &[u(a), t(term)]);
            }
        }
    });
}

/// Even the smallest merge cannot pass a damaged first part. Retrying
/// a write does not free its own slot. Restoring that part lets the
/// same merge and the same blocked insert make progress.
#[test]
fn a_stuck_merge_keeps_a_full_index_busy() {
    tri_world(|_, e, ex, w| {
        let rows: Rows = (0..1024).map(|i| row(1, i, "alpha")).collect();
        put_rows(e, ex, w, &rows);
        let tree = w.cat.indexes()[DOC] + PENDING;
        let clean = dump(e, tree);
        let (key, value) = clean.iter().next().unwrap();
        raw(
            e,
            &[Op::Put {
                tree,
                key,
                value: &[0; 5],
            }],
        );
        let damaged = dump(e, tree);
        let st = w.st("put");
        let args = vec![u(1), u(1024), t("bravo")];
        for slice in [MERGE_SLICE, 1, 1] {
            assert_eq!(
                merge_raw(e, ex, DOC, slice),
                Outcome::Rejected(td_db::error::Error::Invalid(
                    "a pending part of another shape"
                ))
            );
            assert_eq!(
                command(e, ex, "r", &[(st, &args, &[])]).0,
                Outcome::Rejected(td_db::error::Error::Busy(BUSY_TRIGRAM))
            );
            let s = state(e, ex, DOC);
            assert_eq!(s.pending, 1024);
            assert!(s.needs_merge());
            assert_eq!(dump(e, tree), damaged);
            e.checkpoint().unwrap();
        }
        raw(e, &[Op::Put { tree, key, value }]);
        check_state(e, &w.m, w.cat);
        merge_all(e, ex, w, DOC, MERGE_SLICE);
        w.both(e, ex, "r", &[("put", args)], &[]).unwrap();
        search(e, ex, w, "find", &[u(1), t("bravo")]);
    });
}

#[test]
fn sustained_inserts_cross_the_pending_cap_and_drain() {
    tri_world(|_, e, ex, w| {
        let st = w.st("put");
        let mut next = 0;
        for _ in 0..33 {
            let fill = 1024 - u64::from(state(e, ex, DOC).pending);
            let rows: Rows = (next..next + fill).map(|i| row(1, i, "alpha")).collect();
            put_rows(e, ex, w, &rows);
            next += fill;
            let args = vec![u(1), u(next), t("bravo")];
            assert_eq!(
                command(e, ex, "r", &[(st, &args, &[])]).0,
                Outcome::Rejected(td_db::error::Error::Busy(BUSY_TRIGRAM))
            );
            // A 32-unit step frees some of the 64 rows. Retry the
            // blocked insert before the rest of that slice finishes.
            assert!(matches!(merge(e, ex, w, DOC, 32), Outcome::Committed(_)));
            let partial = state(e, ex, DOC);
            assert!(partial.merging && (1..1024).contains(&partial.pending));
            w.both(e, ex, "r", &[("put", args)], &[]).unwrap();
            next += 1;
            assert!(matches!(
                merge(e, ex, w, DOC, MERGE_SLICE),
                Outcome::Committed(_)
            ));
            assert!(!state(e, ex, DOC).merging);
            e.checkpoint().unwrap();
        }
        // Include two full turnovers before stopping the inserts.
        assert!(next >= 3 * 1024);
        assert!(next - u64::from(state(e, ex, DOC).pending) >= 2 * 1024);
        merge_all(e, ex, w, DOC, MERGE_SLICE);
        assert_eq!(state(e, ex, DOC).pending, 0);
        assert_eq!(search(e, ex, w, "find", &[u(1), t("bravo")]), 33);
        assert_eq!(
            search(e, ex, w, "find", &[u(1), t("alpha")]),
            next as usize - 33
        );
    });
}

#[test]
fn merges_in_slices_with_writes_between() {
    tri_world(|_, e, ex, w| {
        let mut rng = Rng(0x5eed);
        let rows: Rows = (0..300u64)
            .map(|i| (1 + i % 3, i, text(&mut rng)))
            .collect();
        put_rows(e, ex, w, &rows);
        search_all(e, ex, w, &[1, 2]);
        let mut steps = 0usize;
        let mut next = 300u64;
        while state(e, ex, DOC).needs_merge() || steps < 40 {
            let slice = [1u32, 3, 16, MERGE_SLICE][steps % 4];
            assert!(matches!(merge(e, ex, w, DOC, slice), Outcome::Committed(_)));
            steps += 1;
            // Between steps: inserts, deletes of pending, in-slice and
            // merged rows, updates.
            match steps % 5 {
                0 => {
                    put_rows(e, ex, w, &[(1 + next % 3, next, text(&mut rng))]);
                    next += 1;
                }
                1 => {
                    let id = rng.below(next);
                    w.both(e, ex, "r", &[("del", vec![u(1 + id % 3), u(id)])], &[])
                        .unwrap();
                }
                2 => {
                    let id = rng.below(next);
                    let s = text(&mut rng);
                    let a = vec![u(1 + id % 3), u(id), t(&s)];
                    w.both(e, ex, "r", &[("edit", a)], &[]).unwrap();
                }
                _ => {}
            }
            if steps.is_multiple_of(7) {
                for term in ["alpha", "lima mike", "echo", "x"] {
                    search(e, ex, w, "page", &[u(1 + steps as u64 % 3), t(term)]);
                }
            }
            assert!(steps < 5_000, "no end of merging");
        }
        merge_all(e, ex, w, DOC, 7);
        let s = state(e, ex, DOC);
        assert_eq!((s.pending, s.merging), (0, false));
        assert!(w.m.st.docs[DOC].values().all(|d| d.merged));
        search_all(e, ex, w, &[1, 2, 3]);
        // Deletes after the merge leave stale numbers, which a search
        // skips and later merges keep, until a vacuum.
        for id in (0..next).step_by(4) {
            w.both(e, ex, "r", &[("del", vec![u(1 + id % 3), u(id)])], &[])
                .unwrap();
        }
        search_all(e, ex, w, &[1, 2, 3]);
        let more = [
            (1, 10_000, text(&mut rng)),
            row(1, 10_001, "alpha bravo charlie"),
        ];
        put_rows(e, ex, w, &more);
        merge_all(e, ex, w, DOC, MERGE_SLICE);
        search_all(e, ex, w, &[1]);
    });
}

#[test]
fn a_long_list_and_a_rare_one() {
    tri_world(|_, e, ex, w| {
        // 2,100 rows hold "common": its lists run past two blocks.
        // Seven hold a rare token as well, its lists far shorter.
        let rows: Rows = (0..2_100u64)
            .map(|i| {
                let rare = if i % 300 == 7 { " qzxv" } else { "" };
                (1, i, format!("common text {}{rare}", i % 97))
            })
            .collect();
        for part in rows.chunks(900) {
            put_rows(e, ex, w, part);
            merge_all(e, ex, w, DOC, MERGE_SLICE);
        }
        let mut per: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
        for k in dump(e, w.cat.indexes()[DOC] + POSTINGS).keys() {
            *per.entry(k[..k.len() - 4].to_vec()).or_default() += 1;
        }
        let most = per.values().copied().max().unwrap_or(0);
        assert!(most >= 3, "{most}");
        // Some pending, some deleted, then the searches.
        let more = [
            row(1, 5_000, "common qzxv pending"),
            row(1, 5_001, "common"),
        ];
        put_rows(e, ex, w, &more);
        for id in [7u64, 8, 1_207] {
            w.both(e, ex, "r", &[("del", vec![u(1), u(id)])], &[])
                .unwrap();
        }
        let tests = [
            "common",
            "qzxv",
            "text 5 qzxv",
            "n text 16 qz",
            "text 9",
            "mon t",
            "n tex",
        ];
        for term in tests {
            let n = search(e, ex, w, "find", &[u(1), t(term)]);
            search(e, ex, w, "page", &[u(1), t(term)]);
            if term == "common" {
                assert_eq!(n, 2_099);
            }
        }
        // The rare term's lists lead; the ones twenty times as long are
        // sought through, not read: far less work than their blocks.
        let st = w.st("find");
        let (d, rows, _) = query(e, ex, "r", st, &[u(1), t("n text 16 qz")], None).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(d.work < 100, "{}", d.work);
    });
}

#[test]
fn searches_over_every_mix_of_rows() {
    tri_world(|db, e, ex, w| {
        let mut rng = Rng(77);
        // Blob rows: some overflow, merged and pending, some deleted.
        for i in 0..90u64 {
            let body = format!("blob {i} {}", text(&mut rng));
            put_blob(db, e, ex, w, (1 + i % 2, i), body.as_bytes(), i % 9 == 0);
            if i == 60 {
                merge_all(e, ex, w, BD, 32);
            }
        }
        for id in [0u64, 4, 61, 70] {
            w.both(e, ex, "r", &[("del_bd", vec![u(1 + id % 2), u(id)])], &[])
                .unwrap();
        }
        // Text rows likewise, and nulls the index never holds.
        for i in 0..200u64 {
            let s = text(&mut rng);
            let v = if i % 17 == 0 { null() } else { t(&s) };
            w.both(e, ex, "r", &[("put", vec![u(1 + i % 2), u(i), v])], &[])
                .unwrap();
            if i == 120 {
                merge_all(e, ex, w, DOC, 16);
            }
        }
        for id in [3u64, 50, 130, 131] {
            w.both(e, ex, "r", &[("del", vec![u(1 + id % 2), u(id)])], &[])
                .unwrap();
        }
        // A merge left part way.
        merge(e, ex, w, DOC, 2);
        assert!(state(e, ex, DOC).merging);
        for round in 0..2 {
            search_all(e, ex, w, &[1, 2]);
            let mut ts = terms();
            ts.push("blob 1".into());
            for term in &ts {
                for a in 1..=2 {
                    search(e, ex, w, "find_bd", &[u(a), t(term)]);
                    search(e, ex, w, "page_bd", &[u(a), t(term)]);
                }
            }
            if round == 0 {
                merge_all(e, ex, w, DOC, 9);
                merge_all(e, ex, w, BD, 9);
            }
        }
    });
}

/// A blob searched by a `bytes(N)` term, a fixed width the planner and
/// the executor bound as any other term's: the body holding its bytes
/// is found, pending and merged, and one holding only a part of them,
/// or a term no body holds, is not.
#[test]
fn a_fixed_bytes_term_finds_its_blob() {
    tri_world(|db, e, ex, w| {
        let term: &[u8] = b"\xfe\x01zq\x80";
        let bodies: [&[u8]; 3] = [
            b"head \xfe\x01zq\x80 tail",
            b"head \xfe\x01z and q\x80 tail",
            b"no such bytes here",
        ];
        for (i, body) in bodies.iter().enumerate() {
            put_blob(db, e, ex, w, (1, i as u64), body, false);
        }
        let bytes = |b: &[u8]| MArg::V(O::Bytes(b.to_vec()));
        for round in 0..2 {
            assert_eq!(search(e, ex, w, "find_bd5", &[u(1), bytes(term)]), 1);
            assert_eq!(search(e, ex, w, "find_bd5", &[u(2), bytes(term)]), 0);
            let absent = b"\x81\x82\x83\x84\x85";
            assert_eq!(search(e, ex, w, "find_bd5", &[u(1), bytes(absent)]), 0);
            if round == 0 {
                merge_all(e, ex, w, BD, 9);
            }
        }
    });
}

/// Count records index `ii` changed between two dumps of its counts.
fn changed(a: &BTreeMap<Vec<u8>, Vec<u8>>, b: &BTreeMap<Vec<u8>, Vec<u8>>) -> usize {
    b.iter()
        .filter(|(k, v)| !k.is_empty() && a.get(*k) != Some(v))
        .count()
}

#[test]
fn a_step_reaches_its_whole_slice() {
    tri_world(|_, e, ex, w| {
        // Some 290 distinct trigrams a row, every row alike, so lists'
        // last blocks fill. A rewrite reads no number's mapping, so the
        // visits never hold a step short: each slice is a step of 256
        // lists, then one of the rest and the slice's parts.
        let mut rng = Rng(11);
        let line: String = (0..300)
            .map(|_| char::from(b'!' + rng.below(94) as u8))
            .collect();
        let distinct = model::trigrams(line.as_bytes()).unwrap().len();
        let rest = distinct - MERGE_SLICE as usize;
        assert!(rest > 0 && rest + 64 <= MERGE_SLICE as usize, "{distinct}");
        let base = w.cat.indexes()[DOC];
        let rows: Rows = (0..900u64).map(|i| row(1, i, &line)).collect();
        put_rows(e, ex, w, &rows);
        let mut steps = 0;
        loop {
            let s = state(e, ex, DOC);
            if s.pending == 0 && !s.merging {
                break;
            }
            // Its rows fill the log: the writer checkpoints between.
            e.checkpoint().unwrap();
            let before = dump(e, base + COUNTS);
            let o = merge(e, ex, w, DOC, MERGE_SLICE);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
            let after = dump(e, base + COUNTS);
            let n = changed(&before, &after);
            let want = if after.contains_key(&vec![]) {
                MERGE_SLICE as usize
            } else {
                rest
            };
            assert_eq!(n, want, "step {steps}");
            steps += 1;
        }
        assert_eq!(steps, 2 * 900usize.div_ceil(64));
        search(e, ex, w, "find", &[u(1), t(&line[10..30])]);
    });
}

#[test]
fn a_step_and_a_search_are_held_to_their_bounds() {
    tri_world(|_, e, ex, w| {
        let mut rng = Rng(3);
        let rows: Rows = (0..400u64).map(|i| (1, i, text(&mut rng))).collect();
        put_rows(e, ex, w, &rows);
        // A step rewrites at most its slice of lists, at least one.
        let base = w.cat.indexes()[DOC];
        for slice in [0u32, 1, 2, MERGE_SLICE, MERGE_SLICE + 1, u32::MAX] {
            let before = dump(e, base + COUNTS);
            assert!(matches!(merge(e, ex, w, DOC, slice), Outcome::Committed(_)));
            let n = changed(&before, &dump(e, base + COUNTS)) as u32;
            assert!(n <= slice.clamp(1, MERGE_SLICE), "{slice}: {n}");
        }
        merge_all(e, ex, w, DOC, MERGE_SLICE);
        let more = [row(1, 900, "alpha bravo"), row(1, 901, "alpha")];
        put_rows(e, ex, w, &more);
        // A search's visits: at what it spent it answers, one under
        // fails.
        let st = w.st("find");
        let plan = ex.p.statement(st).unwrap().bounds;
        for term in ["alpha", "alpha bravo", "lima", "", "zzzz"] {
            let a = [u(1), t(term)];
            let (d, _, _) = query(e, ex, "r", st, &a, None).unwrap();
            assert!(d.work <= plan.visits);
            ex.st.squeeze = Some(td_db_plan::Bounds {
                visits: d.work,
                ..plan
            });
            query(e, ex, "r", st, &a, None).unwrap();
            ex.st.squeeze = Some(td_db_plan::Bounds {
                visits: d.work - 1,
                ..plan
            });
            assert_eq!(
                query(e, ex, "r", st, &a, None).unwrap_err(),
                ExecError::Budget("a bound the plan derived"),
                "{term}"
            );
            ex.st.squeeze = None;
        }
        // A page's scan at a unit each: `page`'s 40 take many pages.
        let a = [u(1), t("a")];
        let (rows, n) = pages(e, ex, w.st("page"), &a);
        assert!(n > 2, "{n}");
        check_search(&w.m, w.st("page"), &a, "r", &rows);
    });
}

#[test]
fn merging_searching_and_vacuuming_allocate_nothing() {
    let memory = setup_budget();
    tri_world_in(&memory, |db, e, ex, w| {
        let used = exhaust_setup(&memory, db);
        let mut rng = Rng(9);
        let rows: Rows = (0..300u64).map(|i| (1, i, text(&mut rng))).collect();
        put_rows(e, ex, w, &rows);
        put_blob(db, e, ex, w, (1, 1), b"an overflow body", true);
        let base = w.cat.indexes()[DOC];
        {
            for slice in [1u32, 5, MERGE_SLICE] {
                let b = before(e, base);
                let prog = ex.trigram_merge(DOC as u32, slice);
                let r = req(e, &prog);
                let o = e.run_group(&[Request::Txn(r)]).unwrap().results()[0];
                assert!(matches!(o, Outcome::Committed(_)));
                after(e, &mut w.m, base, DOC, &b);
            }
            for name in ["find", "page", "first"] {
                pages(e, ex, w.st(name), &[u(1), t("alpha")]);
                pages(e, ex, w.st(name), &[u(1), t("")]);
            }
            pages(e, ex, w.st("find_bd"), &[u(1), t("body")]);
            let snap = e.snapshot().unwrap();
            ex.trigram_state(&snap, DOC as u32).unwrap();
        }
        // A vacuum after deletes of merged rows.
        merge_all(e, ex, w, DOC, MERGE_SLICE);
        delete_most(e, ex, w, &rows, 2);
        let b = dump(e, base + POSTINGS);
        for slice in [1u32, 3, VACUUM_SLICE] {
            let prog = ex.trigram_vacuum(DOC as u32, slice);
            let r = req(e, &prog);
            let o = e.run_group(&[Request::Txn(r)]).unwrap().results()[0];
            assert!(matches!(o, Outcome::Committed(_)));
        }
        assert_ne!(b, dump(e, base + POSTINGS));
        check_state(e, &w.m, w.cat);
        assert_eq!(memory.used(), used);
    });
}

#[test]
fn a_seeded_random_workload_of_writes_merges_and_searches() {
    for seed in [1u64, 0xdead_beef, 0x1234_5678_9abc, 42] {
        tri_world(|db, e, ex, w| {
            let mut rng = Rng(seed);
            let mut next = 0u64;
            let ts = terms();
            for _ in 0..260 {
                match rng.below(13) {
                    0..=3 => {
                        let n = 1 + rng.below(40);
                        let rows: Rows = (0..n)
                            .map(|_| {
                                next += 1;
                                (1 + rng.below(3), next, text(&mut rng))
                            })
                            .collect();
                        let room = 1024 - state(e, ex, DOC).pending as usize;
                        put_rows(e, ex, w, &rows[..rows.len().min(room)]);
                    }
                    4 => {
                        let a = vec![u(1 + rng.below(3)), u(rng.below(next + 1))];
                        w.both(e, ex, "r", &[("del", a)], &[]).unwrap();
                    }
                    5 => {
                        let a = vec![
                            u(1 + rng.below(3)),
                            u(rng.below(next + 1)),
                            t(&text(&mut rng)),
                        ];
                        if state(e, ex, DOC).pending < 1024 {
                            w.both(e, ex, "r", &[("edit", a)], &[]).unwrap();
                        }
                    }
                    6 => {
                        next += 1;
                        let body = format!("b{next} {}", text(&mut rng));
                        let at = (1 + rng.below(2), next);
                        match rng.below(5) {
                            0 => put_blob(db, e, ex, w, at, body.as_bytes(), true),
                            // Sets of two and three parts.
                            1 => {
                                let n = 961 + rng.below(1_540) as usize;
                                let set = random_set(&mut rng, n, 3_000);
                                put_set(db, e, ex, w, at, body.as_bytes(), Some(set));
                            }
                            _ => put_blob(db, e, ex, w, at, body.as_bytes(), false),
                        }
                    }
                    7 => {
                        let a = vec![u(1 + rng.below(2)), u(rng.below(next + 1))];
                        w.both(e, ex, "r", &[("del_bd", a)], &[]).unwrap();
                    }
                    8 | 9 => {
                        // Maintenance as the writer runs it, merges
                        // first, and some it would not yet: a merge
                        // with none due, a vacuum mid-slice.
                        let ii = if rng.below(3) == 0 { BD } else { DOC };
                        let slice = 1 + rng.below(u64::from(MERGE_SLICE)) as u32;
                        let s = state(e, ex, ii);
                        let first = s.needs_merge() && !(s.merging && rng.below(4) == 0);
                        let o = if first || rng.below(3) == 0 {
                            merge(e, ex, w, ii, slice)
                        } else {
                            vacuum(e, ex, w, ii, slice)
                        };
                        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
                    }
                    12 => {
                        // A row of a slice under way deleted.
                        let ii = if rng.below(3) == 0 { BD } else { DOC };
                        if let Some((a, id)) = slice_row(w, ii, &mut rng) {
                            let del = if ii == BD { "del_bd" } else { "del" };
                            w.both(e, ex, "r", &[(del, vec![u(a), u(id)])], &[])
                                .unwrap();
                        }
                    }
                    _ => {
                        let term = rng.pick(&ts).clone();
                        let a = 1 + rng.below(3);
                        let names = ["find", "page", "first", "find_bd", "page_bd"];
                        let name = *rng.pick(&names);
                        search(e, ex, w, name, &[u(a), t(&term)]);
                    }
                }
            }
            merge_all(e, ex, w, DOC, MERGE_SLICE);
            merge_all(e, ex, w, BD, MERGE_SLICE);
            search_all(e, ex, w, &[1, 2, 3]);
            for ii in [DOC, BD] {
                vacuum_pass(e, ex, w, ii, 1 + rng.below(u64::from(VACUUM_SLICE)) as u32);
                check_vacuumed(e, w, ii);
            }
            search_all(e, ex, w, &[1, 2, 3]);
        });
    }
}

/// The key `(a, id)` of a live row in index `ii`'s slice under way.
fn slice_row(w: &World<'_>, ii: usize, rng: &mut Rng) -> Option<(u64, u64)> {
    let slice = w.m.st.slice[ii].as_ref()?;
    let t = w.m.table_of(ii as u32) as usize;
    let rows: Vec<(u64, u64)> = w.m.st.docs[ii]
        .iter()
        .filter(|(_, d)| slice.contains(&d.num))
        .map(|(pk, _)| match &w.m.st.tables[t][pk][..2] {
            [O::Uint(a), O::Uint(id)] => (*a, *id),
            r => panic!("{r:?}"),
        })
        .collect();
    (!rows.is_empty()).then(|| *rng.pick(&rows))
}

/// Run one vacuum step of index `ii` with `slice`: its outcome. No
/// block it rewrote holds a deleted row's number.
fn vacuum(
    e: &mut Eng<'_>,
    ex: &mut Executor<'_>,
    w: &mut World<'_>,
    ii: usize,
    slice: u32,
) -> Outcome {
    let base = w.cat.indexes()[ii];
    // The writer checkpoints between: a pass rewrites much.
    e.checkpoint().unwrap();
    let b = dump(e, base + POSTINGS);
    let prog = ex.trigram_vacuum(ii as u32, slice);
    let r = req(e, &prog);
    let o = e.run_group(&[Request::Txn(r)]).unwrap().results()[0];
    if matches!(o, Outcome::Committed(_)) {
        let live: BTreeSet<u32> = w.m.st.docs[ii].values().map(|d| d.num).collect();
        for (k, v) in dump(e, base + POSTINGS) {
            if b.get(&k) != Some(&v) {
                for n in v.chunks(4).map(be32) {
                    assert!(live.contains(&n), "{n}, deleted, in a vacuumed block");
                }
            }
        }
    }
    check_state(e, &w.m, w.cat);
    o
}

/// Vacuum index `ii` until no pass is under way, then one whole pass
/// more; the steps.
fn vacuum_pass(
    e: &mut Eng<'_>,
    ex: &mut Executor<'_>,
    w: &mut World<'_>,
    ii: usize,
    slice: u32,
) -> usize {
    let mut steps = 0;
    let passes = if state(e, ex, ii).vacuuming { 2 } else { 1 };
    for _ in 0..passes {
        loop {
            let o = vacuum(e, ex, w, ii, slice);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
            steps += 1;
            assert!(steps < 1_000, "no end of vacuuming");
            if !state(e, ex, ii).vacuuming {
                break;
            }
        }
    }
    steps
}

/// After a whole pass with no writes since: no posting block holds a
/// deleted row's number, and no two blocks of a list side by side are
/// both under half full.
fn check_vacuumed(e: &Eng<'_>, w: &World<'_>, ii: usize) {
    let live: BTreeSet<u32> = w.m.st.docs[ii].values().map(|d| d.num).collect();
    let mut prev: Option<(Vec<u8>, usize)> = None;
    for (k, v) in dump(e, w.cat.indexes()[ii] + POSTINGS) {
        let prefix = k[..k.len() - 4].to_vec();
        let n = v.len() / 4;
        for x in v.chunks(4).map(be32) {
            assert!(live.contains(&x), "{x}, deleted, after a pass");
        }
        if let Some((p, m)) = &prev {
            if *p == prefix {
                assert!(!(*m < 480 && n < 480), "neighbours of {m} and {n}");
            }
        }
        prev = Some((prefix, n));
    }
}

/// 1,400 rows of scope 1 and 1,000 of scope 2, merged, their lists
/// long.
fn long_lists(e: &mut Eng<'_>, ex: &mut Executor<'_>, w: &mut World<'_>) -> Rows {
    let rows: Rows = (0..2_400u64)
        .map(|i| {
            let a = if i < 1_400 { 1 } else { 2 };
            (
                a,
                i,
                format!("common text {} {}", i % 97, WORDS[i as usize % 18]),
            )
        })
        .collect();
    for part in rows.chunks(900) {
        put_rows(e, ex, w, part);
        merge_all(e, ex, w, DOC, MERGE_SLICE);
    }
    rows
}

/// Delete every row of scope 1 in `rows` but each `keep`th, and each
/// tenth of other scopes, so their full blocks stay over half; 64 a
/// transaction.
fn delete_most(e: &mut Eng<'_>, ex: &mut Executor<'_>, w: &mut World<'_>, rows: &Rows, keep: u64) {
    let gone: Vec<(&str, Vec<MArg>)> = rows
        .iter()
        .filter(|r| {
            if r.0 == 1 {
                r.1 % keep != 0
            } else {
                r.1 % 10 == 0
            }
        })
        .map(|r| ("del", vec![u(r.0), u(r.1)]))
        .collect();
    for chunk in gone.chunks(64) {
        w.both(e, ex, "r", chunk, &[]).unwrap();
    }
}

/// Index `ii`'s posting numbers whose row is gone, sorted, a number
/// once a list.
fn dead(e: &Eng<'_>, w: &World<'_>, ii: usize) -> Vec<u32> {
    let live: BTreeSet<u32> = w.m.st.docs[ii].values().map(|d| d.num).collect();
    let mut v: Vec<u32> = dump(e, w.cat.indexes()[ii] + POSTINGS)
        .values()
        .flat_map(|v| v.chunks(4).map(be32).collect::<Vec<_>>())
        .filter(|n| !live.contains(n))
        .collect();
    v.sort_unstable();
    v
}

/// A pending row of 65,536 trigrams, 69 parts, deleted mid-slice, the
/// merge's progress read: the delete spends its plan's visits exactly,
/// and one fewer aborts `Budget`.
#[test]
fn a_widest_pending_delete_spends_its_planned_visits() {
    tri_world(|db, e, ex, w| {
        let set: Vec<u32> = (0..65_536u32).map(|i| i * 7 + 3).collect();
        put_set(db, e, ex, w, (1, 1), b"the widest row", Some(set));
        let parts = dump(e, w.cat.indexes()[BD] + PENDING).len();
        assert_eq!(parts, 69);
        merge(e, ex, w, BD, 1);
        assert!(state(e, ex, BD).merging);
        let st = w.st("del_bd");
        let plan = ex.p.statement(st).unwrap().bounds;
        let a = vec![u(1), u(1)];
        ex.st.squeeze = Some(td_db_plan::Bounds {
            visits: plan.visits - 1,
            ..plan
        });
        let (o, _) = command(e, ex, "r", &[(st, &a, &[])]);
        assert_eq!(o, Outcome::Aborted(Abort::Budget { call: 0 }));
        ex.st.squeeze = None;
        w.both(e, ex, "r", &[("del_bd", a)], &[]).unwrap();
        assert_eq!(ex.st.seen.0, plan.visits);
        // The one list merged holds its number.
        assert_eq!(state(e, ex, BD).stale, 1);
    });
}

/// Commit `ops` as they are, past the executor and the reference.
fn raw(e: &mut Eng<'_>, ops: &[Op<'_>]) {
    let p = Ops {
        ops,
        blobs: &[],
        result: &[],
    };
    let r = req(e, &p);
    let o = e.run_group(&[Request::Txn(r)]).unwrap().results()[0];
    assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
}

/// A merge step of index `ii`, past the reference: its outcome.
fn merge_raw(e: &mut Eng<'_>, ex: &mut Executor<'_>, ii: usize, slice: u32) -> Outcome {
    let prog = ex.trigram_merge(ii as u32, slice);
    let r = req(e, &prog);
    e.run_group(&[Request::Txn(r)]).unwrap().results()[0]
}

/// Plant `value` under `k` in index `ii`'s pending tree `tree`, in the
/// stead of `was` if given: row `id`'s delete and a merge step answer
/// `Invalid(why)`, a search of its scope `Invalid(sought)`, the engine
/// unfailed; then put the tree back as it was. The step's three units
/// are row 1's three lists ("alpha"), so it reads every pending key of
/// row 1 and the first of each later row, and has none left to finish:
/// the slice's lists meet a damaged entry, not finishing. A merge
/// refuses an entry only at a step that reads it
/// (`a_merge_refuses_a_damaged_entry_at_the_step_that_reads_it`), so
/// each entry here is planted where this first step reads it.
fn refused_alike(
    e: &mut Eng<'_>,
    ex: &mut Executor<'_>,
    w: &World<'_>,
    (tree, ii): (u32, usize),
    (was, k, value): (Option<&[u8]>, &[u8], &[u8]),
    id: u64,
    (why, sought): (&'static str, &'static str),
) {
    let (del, find) = if ii == DOC {
        ("del", "find")
    } else {
        ("del_bd", "find_bd")
    };
    let whole = dump(e, tree);
    let put = Op::Put {
        tree,
        key: k,
        value,
    };
    match was {
        Some(old) if old != k => raw(e, &[Op::Delete { tree, key: old }, put]),
        _ => raw(e, &[put]),
    }
    let a = [u(1), u(id)];
    let (o, _) = command(e, ex, "r", &[(w.st(del), &a, &[])]);
    let refused = Outcome::Rejected(td_db::error::Error::Invalid(why));
    assert_eq!(o, refused, "{del} {id} {k:?}");
    let o = merge_raw(e, ex, ii, 3);
    assert_eq!(o, refused, "a merge past {id} {k:?}");
    let q = query(e, ex, "r", w.st(find), &[u(1), t("alpha")], None);
    assert_eq!(
        q.err(),
        Some(ExecError::Invalid(sought)),
        "{find} past {id} {k:?}"
    );
    assert!(!e.failed());
    let back: Vec<Op<'_>> = match whole.get(k) {
        Some(v) => vec![Op::Put {
            tree,
            key: k,
            value: v,
        }],
        None => vec![Op::Delete { tree, key: k }],
    };
    raw(e, &back);
    if let Some(old) = was.filter(|old| *old != k) {
        raw(
            e,
            &[Op::Put {
                tree,
                key: old,
                value: &whole[old],
            }],
        );
    }
    assert_eq!(dump(e, tree), whole, "put back");
}

/// A pending entry of another shape refuses its row's delete, a merge
/// and a search alike: a part of bytes past whole trigrams, of more
/// than 960 trigrams, or an overflow part holding any; a key a byte
/// past or short of (scope, number, part), beside its row's well-formed
/// part, in its stead as the index's only pending row (where a merge
/// has no other key to measure it by), or as a later row's. A search's
/// buffer holds a part of 960 trigrams, so it refuses a longer one as a
/// row past it. Finishing a slice refuses a long key its lists never
/// read. Put back, every one goes through.
#[test]
fn a_pending_entry_of_another_shape_is_refused_alike() {
    tri_world(|db, e, ex, w| {
        let part = "a pending part of another shape";
        let key = "a pending key of another shape";
        let past = "a row past its buffer";
        let long = |k: &[u8]| [k, &[0]].concat();
        let short = |k: &[u8]| k[..k.len() - 1].to_vec();
        let doc = (w.cat.indexes()[DOC] + PENDING, DOC);
        let bd = (w.cat.indexes()[BD] + PENDING, BD);
        // Row 1 the text index's only pending row.
        put_rows(e, ex, w, &[row(1, 1, "alpha")]);
        put_blob(db, e, ex, w, (1, 3), b"an overflow body", true);
        let dp = dump(e, doc.0);
        let bp = dump(e, bd.0);
        let (k0, v0) = dp.iter().next().unwrap();
        let (b0, _) = bp.iter().next().unwrap();
        assert_eq!((dp.len(), bp.len()), (1, 1));
        assert_eq!(b0.last(), Some(&0xFF));
        let both = (part, part);
        refused_alike(e, ex, w, doc, (Some(k0), k0, &[0; 5]), 1, both);
        refused_alike(e, ex, w, bd, (Some(b0), b0, &[0; 4]), 3, both);
        let keyed = (key, key);
        let (long0, short0) = (long(k0), short(k0));
        refused_alike(e, ex, w, doc, (Some(k0), &long0, v0), 1, keyed);
        refused_alike(e, ex, w, doc, (Some(k0), &short0, v0), 1, keyed);
        // Row 2 after it.
        put_rows(e, ex, w, &[row(1, 2, "bravo")]);
        let dp = dump(e, doc.0);
        let (k1, v1) = dp.iter().nth(1).unwrap();
        let wide = (part, past);
        refused_alike(e, ex, w, doc, (Some(k1), k1, &[0; 4 * 961]), 2, wide);
        refused_alike(e, ex, w, doc, (None, &long0, v0), 1, keyed);
        let (long1, short1) = (long(k1), short(k1));
        refused_alike(e, ex, w, doc, (Some(k1), &long1, v1), 2, keyed);
        refused_alike(e, ex, w, doc, (Some(k1), &short1, v1), 2, keyed);
        search_all(e, ex, w, &[1]);
        // A slice's six lists merged in one step with no unit left to
        // finish, then a long key beside row 1's part: finishing, not
        // the lists, meets it.
        let o = merge(e, ex, w, DOC, 6);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        assert!(state(e, ex, DOC).merging);
        assert_eq!(dump(e, doc.0).len(), 2);
        let planted = Op::Put {
            tree: doc.0,
            key: &long0,
            value: v0,
        };
        raw(e, &[planted]);
        let refused = Outcome::Rejected(td_db::error::Error::Invalid(key));
        assert_eq!(merge_raw(e, ex, DOC, MERGE_SLICE), refused, "finishing");
        raw(
            e,
            &[Op::Delete {
                tree: doc.0,
                key: &long0,
            }],
        );
        merge_all(e, ex, w, DOC, MERGE_SLICE);
        merge_all(e, ex, w, BD, MERGE_SLICE);
        let gone = [("del", vec![u(1), u(1)]), ("del_bd", vec![u(1), u(3)])];
        w.both(e, ex, "r", &gone, &[]).unwrap();
    });
}

/// A merge refuses a damaged pending entry at the step that reads it,
/// not before (DESIGN.md §14): a step reads each slice row's parts
/// only as far as its lists need, so a long key beside row 2's part
/// lets a first step of three units commit the lists "alp", "avo" and
/// "bra" (row 2's cursor leaves at its part's lists past the batch).
/// A step that reaches the key, any of three units or more, is then
/// refused with nothing written, while one-unit steps still commit
/// "lph" and "pha", whose batch row 2's "rav" lies past, until the one
/// for "rav" reads on to the key; its row's parts stay whole until the
/// key is gone.
#[test]
fn a_merge_refuses_a_damaged_entry_at_the_step_that_reads_it() {
    tri_world(|_, e, ex, w| {
        let key = "a pending key of another shape";
        let pending = w.cat.indexes()[DOC] + PENDING;
        let postings = w.cat.indexes()[DOC] + POSTINGS;
        put_rows(e, ex, w, &[row(1, 1, "alpha"), row(1, 2, "bravo")]);
        let dp = dump(e, pending);
        assert_eq!(dp.len(), 2);
        let (k1, v1) = dp.iter().nth(1).unwrap();
        let long1 = [k1.as_slice(), &[0]].concat();
        raw(
            e,
            &[Op::Put {
                tree: pending,
                key: &long1,
                value: v1,
            }],
        );
        let planted = dump(e, pending);
        let o = merge_raw(e, ex, DOC, 3);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        assert!(state(e, ex, DOC).merging);
        assert_eq!(dump(e, postings).len(), 3);
        let refused = Outcome::Rejected(td_db::error::Error::Invalid(key));
        // (units, whether the step commits, the lists merged after it).
        for (slice, commits, merged) in [
            (3, false, 3),
            (MERGE_SLICE, false, 3),
            (1, true, 4),
            (1, true, 5),
            (1, false, 5),
            (3, false, 5),
        ] {
            let lists = dump(e, postings);
            let o = merge_raw(e, ex, DOC, slice);
            if commits {
                assert!(matches!(o, Outcome::Committed(_)), "slice {slice}: {o:?}");
            } else {
                assert_eq!(o, refused, "slice {slice}");
                assert_eq!(dump(e, postings), lists, "slice {slice}");
            }
            assert_eq!(dump(e, postings).len(), merged, "slice {slice}");
            assert_eq!(dump(e, pending), planted, "slice {slice}");
        }
        assert!(!e.failed());
        raw(
            e,
            &[Op::Delete {
                tree: pending,
                key: &long1,
            }],
        );
        // The reference saw no step of these, so the rest are raw too.
        let o = merge_raw(e, ex, DOC, MERGE_SLICE);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        let s = state(e, ex, DOC);
        assert!(s.pending == 0 && !s.merging, "{s:?}");
        assert!(dump(e, pending).is_empty());
        assert_eq!(dump(e, postings).len(), 6);
        search_all(e, ex, w, &[1]);
    });
}

/// A row of three parts deleted once its slice's lists are done and
/// finishing has deleted its first part, not its others: it counts
/// stale every list it is in, not only its parts' left.
#[test]
fn a_delete_mid_finish_counts_every_list_of_its_row() {
    tri_world(|db, e, ex, w| {
        const N: usize = 2_000;
        let set: Vec<u32> = (0..N as u32).map(|i| i * 7 + 3).collect();
        put_set(db, e, ex, w, (1, 1), b"a row of three parts", Some(set));
        let base = w.cat.indexes()[BD];
        assert_eq!(dump(e, base + PENDING).len(), 3);
        // A list a block of one number. Each step's slice is at most
        // the lists left, so the last takes them all with no unit to
        // finish a part.
        for steps in 0.. {
            let merged = dump(e, base + POSTINGS).len();
            if merged == N {
                break;
            }
            assert!(steps < 100, "no end of merging");
            let slice = (N - merged).min(MERGE_SLICE as usize) as u32;
            let o = merge(e, ex, w, BD, slice);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        }
        assert!(state(e, ex, BD).merging);
        assert_eq!(dump(e, base + PENDING).len(), 3);
        // One unit: finishing deletes the row's first part only.
        merge(e, ex, w, BD, 1);
        assert!(state(e, ex, BD).merging);
        assert_eq!(dump(e, base + PENDING).len(), 2);
        w.both(e, ex, "r", &[("del_bd", vec![u(1), u(1)])], &[])
            .unwrap();
        let s = state(e, ex, BD);
        assert_eq!((s.pending, s.stale), (0, N as u32), "{s:?}");
        assert_eq!(dead(e, w, BD).len(), N);
        merge_all(e, ex, w, BD, MERGE_SLICE);
        assert_eq!(state(e, ex, BD).stale, N as u32);
        vacuum_pass(e, ex, w, BD, VACUUM_SLICE);
        check_vacuumed(e, w, BD);
        assert_eq!(state(e, ex, BD).stale, 0);
    });
}

#[test]
fn a_merge_keeps_deleted_numbers_for_vacuum() {
    tri_world(|_, e, ex, w| {
        let mut rng = Rng(23);
        let rows: Rows = (0..300u64).map(|i| (1, i, text(&mut rng))).collect();
        put_rows(e, ex, w, &rows);
        merge_all(e, ex, w, DOC, MERGE_SLICE);
        let gone: Vec<(&str, Vec<MArg>)> = (0..300u64)
            .step_by(3)
            .map(|id| ("del", vec![u(1), u(id)]))
            .collect();
        for c in gone.chunks(64) {
            w.both(e, ex, "r", c, &[]).unwrap();
        }
        let dead0 = dead(e, w, DOC);
        assert!(!dead0.is_empty());
        assert_eq!(state(e, ex, DOC).stale, dead0.len() as u32);
        // More rows into the same lists: every rewrite keeps the
        // deleted rows' numbers, counted stale still.
        let more: Rows = (300..500u64).map(|i| (1, i, text(&mut rng))).collect();
        put_rows(e, ex, w, &more);
        merge_all(e, ex, w, DOC, 7);
        assert_eq!(dead(e, w, DOC), dead0);
        assert_eq!(state(e, ex, DOC).stale, dead0.len() as u32);
        search_all(e, ex, w, &[1]);
        // A slice under way, its first lists merged, " al" the least of
        // them; rows of it deleted then: what the slice put in lists
        // is counted stale, and no later list takes them.
        let late: Rows = (500..564u64)
            .map(|i| (1, i, format!("x alpha {}", WORDS[i as usize % 18])))
            .collect();
        put_rows(e, ex, w, &late);
        merge(e, ex, w, DOC, 3);
        merge(e, ex, w, DOC, 3);
        assert!(state(e, ex, DOC).merging);
        for id in [500u64, 531, 563] {
            w.both(e, ex, "r", &[("del", vec![u(1), u(id)])], &[])
                .unwrap();
        }
        let mid = dead(e, w, DOC);
        assert!(
            mid.len() >= dead0.len() + 3,
            "{} of {}",
            mid.len(),
            dead0.len()
        );
        assert_eq!(state(e, ex, DOC).stale, mid.len() as u32);
        search_all(e, ex, w, &[1]);
        merge_all(e, ex, w, DOC, 5);
        assert_eq!(dead(e, w, DOC), mid);
        assert_eq!(state(e, ex, DOC).stale, mid.len() as u32);
        search_all(e, ex, w, &[1]);
        // A vacuum pass drops them all and their count with them.
        vacuum_pass(e, ex, w, DOC, VACUUM_SLICE);
        check_vacuumed(e, w, DOC);
        assert!(dead(e, w, DOC).is_empty());
        assert_eq!(state(e, ex, DOC).stale, 0);
        search_all(e, ex, w, &[1]);
    });
}

#[test]
fn a_vacuum_drops_deleted_numbers_and_joins_blocks() {
    tri_world(|_, e, ex, w| {
        let rows = long_lists(e, ex, w);
        let base = w.cat.indexes()[DOC];
        let s = state(e, ex, DOC);
        assert!(!s.needs_vacuum() && s.stale == 0, "{s:?}");
        delete_most(e, ex, w, &rows, 5);
        // Each merged row deleted counts its lists stale.
        let s = state(e, ex, DOC);
        let gone = dead(e, w, DOC);
        assert_eq!(s.stale, gone.len() as u32);
        assert!(s.needs_vacuum() && !s.needs_merge(), "{s:?}");
        // Rows merged into the same lists after: their rewrites keep
        // every stale number, so the vacuum stays due.
        let more: Rows = (0..300u64)
            .map(|i| (1, 5_000 + i, format!("common text {}", i % 97)))
            .collect();
        put_rows(e, ex, w, &more);
        merge_all(e, ex, w, DOC, MERGE_SLICE);
        let s = state(e, ex, DOC);
        assert_eq!(dead(e, w, DOC), gone);
        assert_eq!(s.stale, gone.len() as u32);
        assert!(s.needs_vacuum() && !s.needs_merge(), "{s:?}");
        let before = dump(e, base + POSTINGS).len();
        // Searches skip the stale numbers before the vacuum and after.
        for term in ["common", "text 5", "mon t", "alpha", "n text 16 al"] {
            search(e, ex, w, "find", &[u(1), t(term)]);
        }
        // Every step takes a block on at least: one pass, at most a
        // step a block.
        let mut steps = 0;
        while state(e, ex, DOC).needs_vacuum() {
            let o = vacuum(e, ex, w, DOC, [1u32, 7, VACUUM_SLICE][steps % 3]);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
            steps += 1;
            assert!(steps <= before, "{steps} steps for {before} blocks");
        }
        check_vacuumed(e, w, DOC);
        let s = state(e, ex, DOC);
        assert_eq!((s.stale, s.vacuuming), (0, false));
        let after = dump(e, base + POSTINGS).len();
        assert!(after < before, "{after} blocks of {before}");
        for a in 1..=2 {
            for term in ["common", "text 5", "mon t", "alpha", "n text 16 al", "o"] {
                search(e, ex, w, "find", &[u(a), t(term)]);
                search(e, ex, w, "page", &[u(a), t(term)]);
            }
        }
        // Inserts and merges after it go on as before.
        put_rows(e, ex, w, &[row(1, 9_000, "common text again")]);
        merge_all(e, ex, w, DOC, MERGE_SLICE);
        search(e, ex, w, "find", &[u(1), t("common")]);
    });
}

#[test]
fn a_vacuum_step_is_held_to_its_bounds() {
    tri_world(|_, e, ex, w| {
        let rows = long_lists(e, ex, w);
        delete_most(e, ex, w, &rows, 3);
        let base = w.cat.indexes()[DOC];
        let blocks = dump(e, base + POSTINGS).len();
        assert!(blocks > 70, "{blocks}");
        // A step of 256 meets the engine's visits first: two blocks a
        // unit at most, 33 units, short of the pass.
        let o = vacuum(e, ex, w, DOC, VACUUM_SLICE);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        assert!(state(e, ex, DOC).vacuuming);
        // A step takes at most its slice of blocks, at least one: each
        // a list's count at most.
        for slice in [0u32, 1, 2, VACUUM_SLICE, VACUUM_SLICE + 1, u32::MAX] {
            let before = dump(e, base + COUNTS);
            let o = vacuum(e, ex, w, DOC, slice);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
            let n = changed(&before, &dump(e, base + COUNTS)) as u32;
            assert!(n <= slice.clamp(1, VACUUM_SLICE), "{slice}: {n}");
        }
        vacuum_pass(e, ex, w, DOC, VACUUM_SLICE);
        check_vacuumed(e, w, DOC);
    });
}

/// `n` distinct trigrams below `universe`, sorted.
fn random_set(rng: &mut Rng, n: usize, universe: u64) -> Vec<u32> {
    let mut set = BTreeSet::new();
    while set.len() < n {
        set.insert(rng.below(universe) as u32);
    }
    set.into_iter().collect()
}

/// Merge index `ii` to the end with `slice`, the reference brought
/// along each step, its trees checked once at the end.
fn merge_quietly(e: &mut Eng<'_>, ex: &mut Executor<'_>, w: &mut World<'_>, ii: usize, slice: u32) {
    let base = w.cat.indexes()[ii];
    for _ in 0..100_000 {
        let s = state(e, ex, ii);
        if s.pending == 0 && !s.merging {
            check_state(e, &w.m, w.cat);
            return;
        }
        e.checkpoint().unwrap();
        let b = before(e, base);
        let prog = ex.trigram_merge(ii as u32, slice);
        let r = req(e, &prog);
        let o = e.run_group(&[Request::Txn(r)]).unwrap().results()[0];
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        after(e, &mut w.m, base, ii, &b);
    }
    panic!("no end of merging");
}

#[test]
fn rows_of_several_parts_merge_whole_at_every_slice() {
    for slice in [1u32, 2, 7, MERGE_SLICE] {
        tri_world(|db, e, ex, w| {
            // A row whose run ends inside a batch that older rows'
            // lists overflow: its next part is still read.
            let a = vec![500u32, 3_000, 3_001, 3_002];
            let b: Vec<u32> = (1_000..1_960).chain([2_000, 2_001]).collect();
            put_set(db, e, ex, w, (1, 0), b"row a", Some(a));
            put_set(db, e, ex, w, (1, 1), b"row b", Some(b));
            // Sets straddling part boundaries: two parts, three for
            // the larger slices.
            let mut rng = Rng(u64::from(slice) + 5);
            let (rows, most, universe) = if slice < 7 {
                (4, 1_100, 1_200)
            } else {
                (40, 2_500, 2_600)
            };
            for id in 2..2 + rows {
                let n = 961 + rng.below(most - 961) as usize;
                let set = random_set(&mut rng, n, universe);
                let body = format!("row {id}");
                put_set(db, e, ex, w, (1 + id % 2, id), body.as_bytes(), Some(set));
            }
            merge_quietly(e, ex, w, BD, slice);
            assert!(w.m.st.docs[BD].values().all(|d| d.merged));
        });
    }
}

/// Run `calls` of statement `name` as transactions of 64, outside the
/// reference.
fn run_bare(
    e: &mut Eng<'_>,
    ex: &mut Executor<'_>,
    w: &World<'_>,
    name: &str,
    calls: &[Vec<MArg>],
) {
    let st = w.st(name);
    for (i, chunk) in calls.chunks(64).enumerate() {
        let c: Vec<(u16, &[MArg], &[Upload<'_>])> =
            chunk.iter().map(|a| (st, a.as_slice(), &[][..])).collect();
        let (o, _) = command(e, ex, "r", &c);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        if i % 8 == 7 {
            e.checkpoint().unwrap();
        }
    }
    e.checkpoint().unwrap();
}

/// Run merge or vacuum steps of index `ii` at `slice` until no slice
/// or pass is under way and nothing is due, every step committing: one
/// aborted `ReadBudget` runs once more, as the writer would, its pages now
/// cached, so only a step past its visits fails. The steps.
fn steps_bare(
    e: &mut Eng<'_>,
    ex: &mut Executor<'_>,
    ii: usize,
    slice: u32,
    vacuum: bool,
) -> usize {
    for n in 1..100_000 {
        if vacuum || n % 8 == 0 {
            e.checkpoint().unwrap();
        }
        let mut o = Outcome::Aborted(Abort::ReadBudget { call: 0 });
        for _ in 0..2 {
            o = if vacuum {
                let prog = ex.trigram_vacuum(ii as u32, slice);
                let r = req(e, &prog);
                e.run_group(&[Request::Txn(r)]).unwrap().results()[0]
            } else {
                let prog = ex.trigram_merge(ii as u32, slice);
                let r = req(e, &prog);
                e.run_group(&[Request::Txn(r)]).unwrap().results()[0]
            };
            if !matches!(o, Outcome::Aborted(Abort::ReadBudget { .. })) {
                break;
            }
        }
        assert!(matches!(o, Outcome::Committed(_)), "slice {slice}: {o:?}");
        let s = state(e, ex, ii);
        let done = if vacuum {
            !s.needs_vacuum()
        } else {
            !s.needs_merge() && s.pending == 0
        };
        if done {
            return n;
        }
    }
    panic!("no end of maintenance");
}

#[test]
fn a_vacuum_step_meets_no_budget_over_long_chains() {
    tri_world(|_, e, ex, w| {
        // 48,000 rows of "abcd": two lists of 50 full blocks.
        for round in 0..50u64 {
            let calls: Vec<Vec<MArg>> = (round * 960..(round + 1) * 960)
                .map(|id| vec![u(1), u(id), t("abcd")])
                .collect();
            run_bare(e, ex, w, "put", &calls[..512]);
            run_bare(e, ex, w, "put", &calls[512..]);
            steps_bare(e, ex, DOC, MERGE_SLICE, false);
        }
        let base = w.cat.indexes()[DOC];
        assert_eq!(dump(e, base + POSTINGS).len(), 100);
        // All but one in 200 deleted: chains of 50 blocks join, each
        // step at its whole slice.
        let calls: Vec<Vec<MArg>> = (0..48_000u64)
            .filter(|id| id % 200 != 0)
            .map(|id| vec![u(1), u(id)])
            .collect();
        run_bare(e, ex, w, "del", &calls);
        assert!(state(e, ex, DOC).needs_vacuum());
        steps_bare(e, ex, DOC, VACUUM_SLICE, true);
        let s = state(e, ex, DOC);
        assert_eq!((s.stale, s.vacuuming), (0, false));
        // What is left: the mapped numbers, in a block a list.
        let live: BTreeSet<u32> = dump(e, base)
            .keys()
            .map(|k| be32(&k[k.len() - 4..]))
            .collect();
        assert_eq!(live.len(), 240);
        let post = dump(e, base + POSTINGS);
        assert_eq!(post.len(), 2);
        for v in post.values() {
            let nums: BTreeSet<u32> = v.chunks(4).map(be32).collect();
            assert_eq!(nums, live);
        }
    });
}

#[test]
fn a_long_term_ranks_a_spread_of_its_trigrams() {
    tri_world(|_, e, ex, w| {
        let mut rng = Rng(17);
        let term: String = (0..6_000)
            .map(|_| char::from(b'a' + rng.below(26) as u8))
            .collect();
        let distinct = model::trigrams(term.as_bytes()).unwrap().len();
        assert!(distinct > 4_096, "{distinct}");
        // Rows holding pieces of it, merged and pending, and one the
        // very piece searched.
        let rows: Rows = (0..200u64)
            .map(|i| {
                let at = rng.below(5_700) as usize;
                (1, i, term[at..at + 300].to_string())
            })
            .collect();
        put_rows(e, ex, w, &rows);
        merge_all(e, ex, w, DOC, MERGE_SLICE);
        let more = [row(1, 500, &term[100..400]), row(1, 501, &term[..200])];
        put_rows(e, ex, w, &more);
        // Its 64 counts are within the query's storage reads; every
        // term gives the reference's rows.
        for piece in [&term[..], &term[100..400], &term[..3_000], &term[150..250]] {
            search(e, ex, w, "find_long", &[u(1), t(piece)]);
        }
        let st = w.st("find_long");
        let (d, rows, _) = query(e, ex, "r", st, &[u(1), t(&term[100..400])], None).unwrap();
        // Candidates: the row holding it among them.
        let want = {
            let mut r = vec![0u8];
            r.extend(500u32.to_le_bytes());
            r
        };
        assert!(!d.partial && rows.contains(&want), "{rows:?}");
    });
}

/// A transaction deleting more fully pending rows than the cache holds
/// pages of their parts commits on its first send (DESIGN.md §12,
/// §14). 24 rows of 65,536 trigrams, 69 parts each, are some 1,660
/// leaves, a part to a leaf, against 1,024 frames: a delete that read
/// every part could never commit, each send's 256 storage reads
/// evicting pages the next would need first. With no slice under way
/// one reads two parts a row and deletes the rest unread.
#[test]
fn a_delete_of_more_pending_parts_than_the_cache_holds_commits() {
    tri_world(|db, e, ex, w| {
        const ROWS: u64 = 24;
        for id in 0..ROWS {
            let set: Vec<u32> = (0..65_536u32).map(|i| i * 7 + 3 + id as u32).collect();
            let body = format!("row {id}");
            put_set(db, e, ex, w, (1, id), body.as_bytes(), Some(set));
            if e.needs_checkpoint() {
                e.checkpoint().unwrap();
            }
        }
        let pending = w.cat.indexes()[BD] + PENDING;
        let info = e.snapshot().unwrap().tree_info(pending).unwrap().unwrap();
        assert_eq!(info.rows, ROWS * 69);
        assert!(info.pages > FRAMES as u64 * 3 / 2, "{}", info.pages);
        let calls: Vec<(&str, Vec<MArg>)> =
            (0..ROWS).map(|id| ("del_bd", vec![u(1), u(id)])).collect();
        w.both(e, ex, "r", &calls, &[]).unwrap();
        assert!(dump(e, pending).is_empty());
        assert_eq!(state(e, ex, BD).pending, 0);
    });
}

/// A delete in a slice under way counts stale exactly the lists the
/// slice put its row in, from the part its next list starts in and the
/// whole parts before it (DESIGN.md §14), and the reference holds the
/// count to the postings after each. The slice's 2,044 lists: a short
/// row's 50 (all below 51), a row of three parts' 2,000 (its parts' last
/// lists the 1,003rd, 1,963rd and 2,043rd) and the overflow list. Steps
/// of 97 lists leave the wide row's next list in part 0 (one step, ten),
/// part 1 (eleven, and ten and 33 more, its first list: none of part 1
/// below it) and part 2 (21), the short row with none left
/// throughout; six more leave only the overflow list, seven none, and
/// then finishing deletes the wide row's first part, or its three and
/// the short row's one. Each of the three rows is deleted at each.
#[test]
fn a_delete_in_a_slice_counts_its_merged_lists_from_one_part() {
    let steps = |n: usize, then: &[u32]| {
        let mut v = vec![97u32; n];
        v.extend_from_slice(then);
        v
    };
    let cases = [
        vec![],
        steps(1, &[]),
        steps(10, &[]),
        steps(10, &[33]),
        steps(11, &[]),
        steps(21, &[]),
        steps(21, &[6]),
        steps(21, &[7]),
        steps(21, &[7, 1]),
        steps(21, &[7, 4]),
    ];
    for slices in &cases {
        for victim in 0..3u64 {
            tri_world(|db, e, ex, w| {
                let wide: Vec<u32> = (0..2_000u32).map(|i| i * 7 + 3).collect();
                let short: Vec<u32> = (1..=50).collect();
                put_set(db, e, ex, w, (1, 0), b"three parts", Some(wide));
                put_set(db, e, ex, w, (1, 1), b"one part", Some(short));
                put_blob(db, e, ex, w, (1, 2), b"an overflow body", true);
                for &slice in slices {
                    let o = merge(e, ex, w, BD, slice);
                    assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
                }
                w.both(e, ex, "r", &[("del_bd", vec![u(1), u(victim)])], &[])
                    .unwrap();
                merge_all(e, ex, w, BD, MERGE_SLICE);
                vacuum_pass(e, ex, w, BD, VACUUM_SLICE);
                check_vacuumed(e, w, BD);
                assert_eq!(state(e, ex, BD).stale, 0, "{slices:?} {victim}");
            });
        }
    }
}

/// A delete reads its row's first and last parts and deletes those
/// between by key, so it refuses a row whose last part is not the one
/// its lists give, one past them or one short, rather than leave parts
/// it would not reach; put back, the row's delete goes through.
#[test]
fn a_delete_refuses_a_row_of_other_parts_than_its_lists() {
    tri_world(|db, e, ex, w| {
        let set: Vec<u32> = (0..2_000u32).map(|i| i * 7 + 3).collect();
        put_set(db, e, ex, w, (1, 1), b"three parts", Some(set));
        let pending = w.cat.indexes()[BD] + PENDING;
        let whole = dump(e, pending);
        assert_eq!(whole.len(), 3);
        let (last, v) = whole.iter().next_back().unwrap();
        let mut past = last.clone();
        *past.last_mut().unwrap() += 1;
        let why = "a pending row of other parts than its lists";
        let refused = Outcome::Rejected(td_db::error::Error::Invalid(why));
        let st = w.st("del_bd");
        let a = [u(1), u(1)];
        let put = |key| Op::Put {
            tree: pending,
            key,
            value: v,
        };
        raw(e, &[put(&past)]);
        assert_eq!(command(e, ex, "r", &[(st, &a, &[])]).0, refused);
        raw(
            e,
            &[Op::Delete {
                tree: pending,
                key: &past,
            }],
        );
        raw(
            e,
            &[Op::Delete {
                tree: pending,
                key: last,
            }],
        );
        assert_eq!(command(e, ex, "r", &[(st, &a, &[])]).0, refused);
        raw(e, &[put(last)]);
        assert_eq!(dump(e, pending), whole);
        // Ten steps of 97 lists leave the row's next list in part 1,
        // which the delete reads by key: gone, it is refused alike.
        for _ in 0..10 {
            let o = merge(e, ex, w, BD, 97);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        }
        let (mid, mv) = whole.iter().nth(1).unwrap();
        raw(
            e,
            &[Op::Delete {
                tree: pending,
                key: mid,
            }],
        );
        assert_eq!(command(e, ex, "r", &[(st, &a, &[])]).0, refused);
        raw(
            e,
            &[Op::Put {
                tree: pending,
                key: mid,
                value: mv,
            }],
        );
        assert_eq!(dump(e, pending), whole);
        assert!(!e.failed());
        w.both(e, ex, "r", &[("del_bd", a.to_vec())], &[]).unwrap();
    });
}

/// A number's lists bound its row's parts: a row holds at most 65,536
/// trigrams, 69 parts, and an overflow row's lists are one. A mapping
/// claiming more, whose parts would reach part 255 or past the delete's
/// 69, or an overflow row's of other lists, refuses the delete
/// `Invalid`, not `Budget` past its planned tree operations; put back,
/// the delete goes through.
#[test]
fn a_delete_refuses_lists_no_row_holds() {
    for over in [false, true] {
        tri_world(|db, e, ex, w| {
            if over {
                put_blob(db, e, ex, w, (1, 1), b"an overflow body", true);
            } else {
                let set: Vec<u32> = (1..=50).collect();
                put_set(db, e, ex, w, (1, 1), b"one part", Some(set));
            }
            let base = w.cat.indexes()[BD];
            let (back, pending) = (base + BACK, base + PENDING);
            let whole = dump(e, back);
            let (k, v) = whole.iter().find(|(k, _)| !k.is_empty()).unwrap();
            let parts = dump(e, pending);
            let (p0, pv) = parts.iter().next().unwrap();
            // A part-0 row claiming 245,760 lists, 256 parts, the last
            // part 255; an overflow row claiming two.
            let lists: u32 = if over { 2 } else { 245_760 };
            let mut damaged = v.clone();
            damaged[4..].copy_from_slice(&lists.to_be_bytes());
            let mut stray = p0.clone();
            *stray.last_mut().unwrap() = 0xFF;
            raw(
                e,
                &[Op::Put {
                    tree: back,
                    key: k,
                    value: &damaged,
                }],
            );
            if !over {
                raw(
                    e,
                    &[Op::Put {
                        tree: pending,
                        key: &stray,
                        value: &[],
                    }],
                );
            }
            let why = "a pending row of other parts than its lists";
            let refused = Outcome::Rejected(td_db::error::Error::Invalid(why));
            let a = [u(1), u(1)];
            let o = command(e, ex, "r", &[(w.st("del_bd"), &a, &[])]).0;
            assert_eq!(o, refused, "over {over}");
            assert!(!e.failed());
            raw(
                e,
                &[Op::Put {
                    tree: back,
                    key: k,
                    value: v,
                }],
            );
            if !over {
                raw(
                    e,
                    &[Op::Delete {
                        tree: pending,
                        key: &stray,
                    }],
                );
            }
            assert_eq!(dump(e, back), whole);
            assert_eq!(dump(e, pending).get(p0), Some(pv));
            w.both(e, ex, "r", &[("del_bd", a.to_vec())], &[]).unwrap();
        });
    }
}
