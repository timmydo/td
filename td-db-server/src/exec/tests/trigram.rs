//! Trigram index oracles (DESIGN.md §14, §19): the counter, the cap
//! and the merge threshold; merges in slices with inserts and deletes
//! between them, postings held to the reference's sets; searches over
//! every mix of pending, merged, overflow and deleted rows, whole and
//! paged, held to the reference's candidates; the bounds of a merge
//! step and a search; allocation; a seeded random workload.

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
/// postings hold, and its stale at most those whose row is gone.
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
            let stale = be32(&g[12..]);
            assert!(stale <= gone, "{stale} counted stale of {gone}");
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
/// begun, ended or both; and no block it rewrote keeps a number whose
/// row is gone.
pub(super) fn after(e: &Eng<'_>, m: &mut Model<'_>, base: u32, ii: usize, b: &Before) {
    let merging = dump(e, base + COUNTS).contains_key(&vec![]);
    if !b.merging && m.pending(ii) > 0 && m.st.slice[ii].is_none() {
        m.merge_start(ii);
    }
    if !merging {
        m.merge_end(ii);
    }
    let live: BTreeSet<u32> = m.st.docs[ii].values().map(|d| d.num).collect();
    for (k, v) in dump(e, base + POSTINGS) {
        if b.post.get(&k) == Some(&v) {
            continue;
        }
        for n in v.chunks(4).map(be32) {
            assert!(live.contains(&n), "{n}, deleted, in a rewritten block");
        }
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
    with_store(|db, e| {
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
        // skips, until a merge rewrites their blocks.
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
fn a_step_stops_short_of_the_engines_bounds() {
    tri_world(|_, e, ex, w| {
        // Some 90 distinct trigrams a row, every row alike: a step's
        // visits hold fewer lists than that, so it stops short and the
        // next goes on.
        let line: String = (0..102u8).map(|i| char::from(b'!' + i % 90)).collect();
        let distinct = model::trigrams(line.as_bytes()).unwrap().len();
        assert!(distinct >= 80, "{distinct}");
        let base = w.cat.indexes()[DOC];
        let mut short = 0;
        for round in 0..3u64 {
            let rows: Rows = (0..900u64)
                .map(|i| row(1, round * 1000 + i, &line))
                .collect();
            put_rows(e, ex, w, &rows);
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
                if n > 0 && n < distinct && after.contains_key(&vec![]) {
                    short += 1;
                }
            }
        }
        assert!(short > 0);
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
        exhaust_setup(&memory);
        let mut rng = Rng(9);
        let rows: Rows = (0..300u64).map(|i| (1, i, text(&mut rng))).collect();
        put_rows(e, ex, w, &rows);
        put_blob(db, e, ex, w, (1, 1), b"an overflow body", true);
        let base = w.cat.indexes()[DOC];
        td_alloc::with_reservation_limit(0, || {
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
        });
        // A vacuum after deletes of merged rows.
        merge_all(e, ex, w, DOC, MERGE_SLICE);
        delete_most(e, ex, w, &rows, 2);
        let b = dump(e, base + POSTINGS);
        td_alloc::with_reservation_limit(0, || {
            for slice in [1u32, 3, VACUUM_SLICE] {
                let prog = ex.trigram_vacuum(DOC as u32, slice);
                let r = req(e, &prog);
                let o = e.run_group(&[Request::Txn(r)]).unwrap().results()[0];
                assert!(matches!(o, Outcome::Committed(_)));
            }
        });
        assert_ne!(b, dump(e, base + POSTINGS));
        check_state(e, &w.m, w.cat);
        check_state(e, &w.m, w.cat);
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
                match rng.below(12) {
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
                        // first, and some it would not yet.
                        let ii = if rng.below(3) == 0 { BD } else { DOC };
                        let slice = 1 + rng.below(u64::from(MERGE_SLICE)) as u32;
                        let s = state(e, ex, ii);
                        let o = if s.needs_merge() || rng.below(3) == 0 {
                            merge(e, ex, w, ii, slice)
                        } else {
                            vacuum(e, ex, w, ii, slice)
                        };
                        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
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

#[test]
fn a_vacuum_drops_deleted_numbers_and_joins_blocks() {
    tri_world(|_, e, ex, w| {
        let rows = long_lists(e, ex, w);
        let base = w.cat.indexes()[DOC];
        let before = dump(e, base + POSTINGS).len();
        let s = state(e, ex, DOC);
        assert!(!s.needs_vacuum() && s.stale == 0, "{s:?}");
        delete_most(e, ex, w, &rows, 5);
        // Each merged row deleted counts its lists stale, exactly when
        // none was deleted in a slice.
        let s = state(e, ex, DOC);
        let live: BTreeSet<u32> = w.m.st.docs[DOC].values().map(|d| d.num).collect();
        let gone = dump(e, base + POSTINGS)
            .values()
            .flat_map(|v| v.chunks(4).map(be32).collect::<Vec<_>>())
            .filter(|n| !live.contains(n))
            .count() as u32;
        assert_eq!(s.stale, gone);
        assert!(s.needs_vacuum() && !s.needs_merge(), "{s:?}");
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
/// aborted `Budget` runs once more, as the writer would, its pages now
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
        let mut o = Outcome::Aborted(Abort::Budget { call: 0 });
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
            if !matches!(o, Outcome::Aborted(Abort::Budget { .. })) {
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
