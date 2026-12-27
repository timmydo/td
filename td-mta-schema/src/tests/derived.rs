//! Slice 4g: the summary backfill, search preparation and its index
//! writes, the body scrub and audit, and the relay's route-scoped body
//! read, each held to a model written from the PostgreSQL code it
//! replaces (postgres_summary_backfill, postgres_search_prepare,
//! postgres_search::store, postgres_blob_scrub, postgres_blob_audit,
//! postgres_delivery_body); and the two reads the completeness sweep's
//! recheck found without a statement a role may run (junk::destination's
//! free name, apply_ids's shared-blob check).

use super::exec::*;
use super::hard::SEED2;
use super::statements::*;
use std::collections::BTreeMap;
use td_db_server::exec::Upload;

const SEED9: &str = "
command s9_blobs(account bytes(16), length u64, digest bytes(32),
                 changed u64, body blob, ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert blob_ids (account, id) values ($account, x);
        insert blobs (account, id, length, digest, created_at, changed, body)
            values ($account, x, $length, $digest, 7, $changed, $body);
    }
}
command s9_named(account bytes(16), ids [bytes(16); 1024]) for owner {
    insert threads (account, id, changed)
        values ($account, x'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 1)
        on conflict ignore;
    for x in $ids {
        insert emails (account, id, blob_id, thread_id, received_at, origin,
                changed)
            values ($account, x, x, x'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 1, 2,
                1);
    }
}
command s9_emails(account bytes(16), blob bytes(16), changed u64,
                  ids [bytes(16); 1024]) for owner {
    insert threads (account, id, changed)
        values ($account, x'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 1)
        on conflict ignore;
    for x in $ids {
        insert emails (account, id, blob_id, thread_id, received_at, origin,
                changed)
            values ($account, x, $blob, x'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 1,
                2, $changed);
    }
}
command s9_mailbox(account bytes(16), id bytes(16), name text(1024),
                   parent bytes(16)?) for owner {
    insert mailboxes (account, id, name, parent_id, role, sort_order,
            subscribed, changed)
        values ($account, $id, $name, $parent, null, 0, true, 3);
}
command s9_select(version bytes(16), content blob) for owner {
    insert config_versions (id, length, checksum, content)
        values ($version, 1,
            x'0000000000000000000000000000000000000000000000000000000000000000',
            $content);
    update config_selection set version_id = $version, generation = 1
        where singleton = true;
}
command s9_version(account bytes(16), blob bytes(16), version u32)
        for owner {
    update blob_search set version = $version
        where account = $account and blob_id = $blob;
}
command s9_complete(account bytes(16), submission bytes(16),
                    notification u8) for owner {
    update submissions set completed_at = 15, notification = $notification
        where account = $account and id = $submission;
}
command s9_retire(account bytes(16), blob bytes(16)) for owner {
    delete from emails where account = $account and id = $blob;
    delete from blobs where account = $account and id = $blob;
}
command s9_search(account bytes(16), version u32, length u64,
                  digest bytes(32), fields blob, text blob?,
                  ids [bytes(16); 12]) for owner {
    for x in $ids {
        insert blob_search (account, blob_id, version, body_length,
                body_digest, fields, fields_digest, candidate_text,
                incomplete)
            values ($account, x, $version, $length, $digest, $fields,
                x'6666666666666666666666666666666666666666666666666666666666666666',
                $text, false);
    }
}
query d9_summaries(account bytes(16)) for owner {
    select blob_id, version, body_length, body_digest from blob_summaries
    where account = $account order by key limit 4096
}
query d9_fields(account bytes(16)) for owner {
    select blob_id, ordinal, field from blob_summary_fields
    where account = $account order by key limit 4096
}
query d9_interpretations(account bytes(16)) for owner {
    select blob_id, version, body_length, body_digest, header_bytes,
        part_table, chunk_hashes, manifest_digest
    from blob_interpretations where account = $account
    order by key limit 4096
}
query d9_search(account bytes(16)) for owner {
    select blob_id, version, body_length, body_digest, fields, fields_digest,
        candidate_text, incomplete
    from blob_search where account = $account order by key limit 4096
}
";

fn source() -> String {
    format!("{}{SEED}{SEED2}{SEED9}", crate::SCHEMA)
}

const EPOCH: u8 = 0xE0;
const OTHER_EPOCH: u8 = 0xE1;
/// postgres_body::MAX_BODY_BYTES.
const MAX_BODY: u64 = 64 << 20;
/// postgres_search::VERSION as these tests store it.
const SV: u64 = 1;

type Call = (&'static str, Vec<A>);

/// A store holding `store_install`'s rows at [`EPOCH`].
fn with_world(mib: u64, f: impl FnOnce(&mut Mta<'_>, &SDb<'_>, &mut Eng<'_>)) {
    with_world_frames(mib, 1024, f)
}

/// The same with a cache of `frames`; the server's default is 8,192.
fn with_world_frames(
    mib: u64,
    frames: usize,
    f: impl FnOnce(&mut Mta<'_>, &SDb<'_>, &mut Eng<'_>),
) {
    let src = source();
    let sch = schema(&src);
    let p = plans(&sch);
    with_store_frames(mib, frames, |db, e, _| {
        let cat = bootstrap(e, &sch);
        let mut m = Mta::new(&sch, &p, &cat);
        ok(m.txn(e, OWNER, &[("store_install", vec![a(id(EPOCH))])]));
        f(&mut m, db, e);
    });
}

/// A 16-byte id: `hi`, the big-endian `n`, then `tag`.
fn bid(hi: u8, n: u16, tag: u8) -> Vec<u8> {
    let mut v = vec![tag; 16];
    v[0] = hi;
    v[1] = (n >> 8) as u8;
    v[2] = n as u8;
    v
}

fn by(v: &[u8]) -> A {
    a(V::By(v.to_vec()))
}

fn arr(v: &[Vec<u8>]) -> A {
    A::Arr(v.iter().map(|x| V::By(x.clone())).collect())
}

fn sha(b: &[u8]) -> Vec<u8> {
    td_db::checksum::sha256(b).to_vec()
}

fn blob(b: &[u8]) -> A {
    a(V::Blob(td_db::checksum::sha256(b)))
}

fn trigrams(b: &[u8]) -> Vec<u32> {
    let mut v: Vec<u32> = b
        .windows(3)
        .map(|w| (u32::from(w[0]) << 16) | (u32::from(w[1]) << 8) | u32::from(w[2]))
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The whole of blob `id` as BlobRead reads it, each chunk verified.
fn read_blob(e: &Eng<'_>, id: &V) -> Vec<u8> {
    let V::Blob(id) = id else {
        panic!("not a blob: {id:?}")
    };
    let snap = e.snapshot().unwrap();
    let r = snap.blob(id).unwrap().unwrap();
    let mut out = vec![0u8; r.len() as usize];
    let mut at = 0;
    while at < out.len() {
        let end = (at + (256 << 10)).min(out.len());
        let n = r.read(at as u64, &mut out[at..end]).unwrap();
        assert!(n > 0);
        at += n;
    }
    out
}

// ---- the read worlds -------------------------------------------------------

/// One blob of a read world: its key, manifest, body and whether an
/// email names it; its search row, if any.
#[derive(Clone, Debug)]
struct Blob {
    account: Vec<u8>,
    id: Vec<u8>,
    length: u64,
    digest: Vec<u8>,
    changed: u64,
    body: Vec<u8>,
    named: bool,
    search: Option<Search>,
}

/// A blob_search row: version, body length and digest, and whether its
/// candidate_text is null.
#[derive(Clone, Debug)]
struct Search {
    version: u64,
    length: u64,
    digest: Vec<u8>,
    text: bool,
}

#[derive(Default)]
struct World {
    /// Account to sequence (floor 0).
    accounts: BTreeMap<Vec<u8>, u64>,
    blobs: Vec<Blob>,
}

impl World {
    fn key(b: &Blob) -> Vec<u8> {
        [b.account.as_slice(), b.id.as_slice()].concat()
    }

    fn sorted(&self) -> Vec<Blob> {
        let mut v = self.blobs.clone();
        v.sort_by_key(World::key);
        v
    }

    fn last(&self) -> Option<Vec<u8>> {
        self.blobs.iter().map(World::key).max()
    }
}

fn account(m: &mut Mta<'_>, e: &mut Eng<'_>, w: &mut World, acct: &[u8], sequence: u64) {
    ok(m.txn(e, OWNER, &[("seed_account", vec![by(acct), u(sequence)])]));
    w.accounts.insert(acct.to_vec(), sequence);
}

/// Blobs `ids` of `acct` holding `body`, their manifest's length and
/// digest the body's unless given, each named by an email when `named`.
#[allow(clippy::too_many_arguments)]
fn blobs(
    m: &mut Mta<'_>,
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    w: &mut World,
    acct: &[u8],
    body: &[u8],
    manifest: Option<(u64, Vec<u8>)>,
    changed: u64,
    named: bool,
    ids: &[Vec<u8>],
) {
    let (length, digest) = manifest.unwrap_or((body.len() as u64, sha(body)));
    for chunk in ids.chunks(1024) {
        let tk = upload(db, body);
        let up = [Upload {
            add: tk.add(),
            trigrams: None,
        }];
        let call = (
            "s9_blobs",
            vec![
                by(acct),
                u(length),
                by(&digest),
                u(changed),
                blob(body),
                arr(chunk),
            ],
        );
        ok(m.txn_op(e, OWNER, [0; 16], &[call], &up));
        if named {
            ok(m.txn(e, OWNER, &[("s9_named", vec![by(acct), arr(chunk)])]));
        }
    }
    for x in ids {
        w.blobs.push(Blob {
            account: acct.to_vec(),
            id: x.clone(),
            length,
            digest: digest.clone(),
            changed,
            body: body.to_vec(),
            named,
            search: None,
        });
    }
}

/// Search rows for blobs `ids` of `acct`, then merged into postings.
#[allow(clippy::too_many_arguments)]
fn search_rows(
    m: &mut Mta<'_>,
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    w: &mut World,
    acct: &[u8],
    s: Search,
    ids: &[Vec<u8>],
) {
    let fields: &[u8] = b"fields";
    let text: &[u8] = b"candidate text";
    let set = trigrams(text);
    for chunk in ids.chunks(12) {
        let ft = upload(db, fields);
        let tt = upload(db, text);
        let mut up = vec![Upload {
            add: ft.add(),
            trigrams: None,
        }];
        if s.text {
            up.push(Upload {
                add: tt.add(),
                trigrams: Some(&set),
            });
        }
        let call = (
            "s9_search",
            vec![
                by(acct),
                u(s.version),
                u(s.length),
                by(&s.digest),
                blob(fields),
                if s.text { blob(text) } else { null() },
                arr(chunk),
            ],
        );
        ok(m.txn_op(e, OWNER, [0; 16], &[call], &up));
        m.merge_trigrams(e);
    }
    for b in w.blobs.iter_mut() {
        if b.account == acct && ids.contains(&b.id) {
            b.search = Some(s.clone());
        }
    }
}

/// Every page of `name` from `cont`, following tokens: the rows and the
/// number of cut pages.
fn pages(m: &mut Mta<'_>, e: &Eng<'_>, role: &str, name: &str, args: &[A]) -> (Vec<Vec<V>>, usize) {
    let mut out = vec![];
    let mut cuts = 0;
    let mut cont: Option<Vec<u8>> = None;
    loop {
        let (d, rows, next) = m.page(e, role, name, args, cont.as_deref()).unwrap();
        out.extend(rows);
        if !d.partial {
            return (out, cuts);
        }
        cuts += 1;
        cont = Some(next);
    }
}

/// A key's 32 bytes as the cursor's (account, id) halves.
fn halves(k: &[u8]) -> (A, A) {
    (by(&k[..16]), by(&k[16..]))
}

/// One row the scrub and search preparation read: the key, sequence,
/// floor, length, digest, created_at, changed and body bytes.
type Manifest = (Vec<u8>, u64, u64, u64, Vec<u8>, i64, u64, Vec<u8>);

fn manifest_of(w: &World, b: &Blob) -> Manifest {
    (
        World::key(b),
        w.accounts[&b.account],
        0,
        b.length,
        b.digest.clone(),
        7,
        b.changed,
        b.body.clone(),
    )
}

/// The port's manifest of a blob_scrub_page or search_prepare_blobs row.
fn manifest_row(e: &Eng<'_>, r: &[V]) -> Manifest {
    (
        [r[0].by(), r[1].by()].concat(),
        r[2].u(),
        r[3].u(),
        r[4].u(),
        r[5].by().to_vec(),
        r[6].t(),
        r[7].u(),
        read_blob(e, &r[8]),
    )
}

/// PostgreSQL's `($1::bytea IS NULL OR (b.account,b.id)>($1,$2)) AND
/// (b.account,b.id)<=($3,$4) [AND pred] ORDER BY b.account,b.id LIMIT
/// $5` over the world, $5 the maximum and one.
fn pg_page(
    w: &World,
    after: Option<&[u8]>,
    through: &[u8],
    maximum: usize,
    pred: impl Fn(&Blob) -> bool,
) -> Vec<Manifest> {
    w.sorted()
        .iter()
        .filter(|b| after.is_none_or(|x| World::key(b).as_slice() > x))
        .filter(|b| World::key(b).as_slice() <= through)
        .filter(|b| pred(b))
        .take(maximum + 1)
        .map(|b| manifest_of(w, b))
        .collect()
}

/// The port's page: none past an all-ones cursor or one past `through`,
/// else the statement from the cursor's successor (all zeros for none),
/// following tokens, the first `maximum` and one rows.
fn port_page(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    name: &str,
    after: Option<&[u8]>,
    through: &[u8],
    maximum: usize,
    extra: &[A],
) -> (Vec<Manifest>, usize) {
    let start = match after {
        None => vec![0; 32],
        Some(k) => match successor(k) {
            Some(s) => s,
            None => return (vec![], 0),
        },
    };
    if start.as_slice() > through {
        return (vec![], 0);
    }
    let (sa, sb) = halves(&start);
    let (ta, tb) = halves(through);
    let mut args = vec![sa, sb, ta, tb];
    args.extend_from_slice(extra);
    let (rows, cuts) = pages(m, e, OWNER, name, &args);
    let mut out: Vec<Manifest> = rows.iter().map(|r| manifest_row(e, r)).collect();
    out.truncate(maximum + 1);
    (out, cuts)
}

/// The port's upper key, blob_last.
fn port_last(m: &mut Mta<'_>, e: &Eng<'_>) -> Option<Vec<u8>> {
    let rows = m.query(e, OWNER, "blob_last", &[]);
    assert!(rows.len() <= 1);
    rows.first().map(|r| [r[0].by(), r[1].by()].concat())
}

/// Walk pages of `maximum` from none to the end, the cursor the last
/// row's key: the model's and the port's pages must be equal. Returns
/// the cuts the port's pages took.
#[allow(clippy::too_many_arguments)]
fn walk_both(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    w: &World,
    name: &str,
    through: Option<&[u8]>,
    maximum: usize,
    extra: &[A],
    pred: &dyn Fn(&Blob) -> bool,
) -> (Vec<Vec<u8>>, usize) {
    let model_through = through.map(<[u8]>::to_vec).or_else(|| w.last());
    let port_through = through.map(<[u8]>::to_vec).or_else(|| port_last(m, e));
    assert_eq!(model_through, port_through);
    let Some(end) = model_through else {
        return (vec![], 0);
    };
    let mut after: Option<Vec<u8>> = None;
    let mut seen = vec![];
    let mut cuts = 0;
    for _ in 0..10_000 {
        let want = pg_page(w, after.as_deref(), &end, maximum, pred);
        let (got, c) = port_page(m, e, name, after.as_deref(), &end, maximum, extra);
        cuts += c;
        assert_eq!(got, want, "{name} after {after:02x?} max {maximum}");
        let done = want.len() <= maximum;
        let taken: Vec<_> = want.iter().take(maximum).collect();
        seen.extend(taken.iter().map(|r| r.0.clone()));
        if done {
            return (seen, cuts);
        }
        after = taken.last().map(|r| r.0.clone());
    }
    panic!("a walk that does not end");
}

// ---- the scrub and its upper key ---------------------------------------------

#[test]
fn the_scrub_pages_are_postgres_s() {
    with_world(64, |m, db, e| {
        let mut w = World::default();
        // No blob: no upper key, no page.
        assert_eq!(port_last(m, e), None);
        let a0 = vec![0u8; 16];
        let a1 = bid(1, 0, 0x11);
        let af = vec![0xFFu8; 16];
        account(m, e, &mut w, &a0, 100);
        account(m, e, &mut w, &a1, 100);
        account(m, e, &mut w, &af, 100);
        // The all-zero key first, 300 more of a0, a1's, the all-ones key
        // last: more than a page's 257 in a0 alone.
        let ids1: Vec<_> = (0..7).map(|n| bid(0x50, n, 0x50)).collect();
        blobs(m, db, e, &mut w, &a1, b"one", None, 6, true, &ids1);
        blobs(
            m,
            db,
            e,
            &mut w,
            &af,
            b"last",
            None,
            7,
            false,
            &[vec![0xFF; 16]],
        );
        let all = |_: &Blob| true;
        // An explicit upper key before every blob (a0's are not yet
        // seeded): an empty page in both.
        let zero = vec![0u8; 32];
        let (seen, _) = walk_both(m, e, &w, "blob_scrub_page", Some(&zero), 5, &[], &all);
        assert!(seen.is_empty());
        let mut ids0 = vec![vec![0u8; 16]];
        ids0.extend((0..300).map(|n| bid(0x40, n, 0x40)));
        blobs(m, db, e, &mut w, &a0, b"zero", None, 5, false, &ids0);
        for maximum in [1, 2, 3, 256] {
            let (seen, cuts) = walk_both(m, e, &w, "blob_scrub_page", None, maximum, &[], &all);
            assert_eq!(seen.len(), 309);
            assert_eq!(cuts, 0, "no residual: whole pages");
        }
        // An explicit upper key inside a1, and the all-zero key, now a
        // blob's: that one row.
        let mid = [a1.as_slice(), &bid(0x50, 3, 0x50)].concat();
        let (seen, _) = walk_both(m, e, &w, "blob_scrub_page", Some(&mid), 5, &[], &all);
        assert_eq!(seen.last(), Some(&mid));
        assert_eq!(seen.len(), 301 + 4);
        let (seen, _) = walk_both(m, e, &w, "blob_scrub_page", Some(&zero), 5, &[], &all);
        assert_eq!(seen, std::slice::from_ref(&zero));
        // From the all-ones key: nothing left, and no query.
        let ones = vec![0xFF; 32];
        assert_eq!(
            port_page(m, e, "blob_scrub_page", Some(&ones), &ones, 3, &[]),
            (vec![], 0)
        );
        assert!(pg_page(&w, Some(&ones), &ones, 3, all).is_empty());
        // A page's 257th row is read; td-mta keeps maximum and one.
        let (zs, zb) = halves(&[0; 32]);
        let (os, ob) = halves(&ones);
        let rows = m.query(e, OWNER, "blob_scrub_page", &[zs, zb, os, ob]);
        assert_eq!(rows.len(), 257);
    });
}

/// td-mta's blob_metadata and with_verified_body over a manifest:
/// Integrity, Capacity, Corrupt (the body not the manifest's), or the
/// verified length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verified {
    Ok(u64),
    Integrity,
    Capacity,
    Corrupt,
}

fn verify(r: &Manifest, maximum: u64) -> Verified {
    let (_, sequence, floor, length, digest, _, changed, body) = r;
    if floor > sequence || changed > sequence || *length > MAX_BODY {
        return Verified::Integrity;
    }
    if *length > maximum {
        return Verified::Capacity;
    }
    if body.len() as u64 != *length || sha(body) != *digest {
        return Verified::Corrupt;
    }
    Verified::Ok(*length)
}

/// postgres_blob_scrub::Report.
#[derive(Debug, PartialEq, Eq)]
struct ScrubReport {
    after: Option<Vec<u8>>,
    scanned: usize,
    failed: usize,
    first_failure: Option<Vec<u8>>,
    verified_bytes: u64,
    done: bool,
}

/// inspect()'s loop over a page's rows, as td-mta keeps it.
fn scrub_report(rows: &[Manifest], after: Option<Vec<u8>>, maximum: usize) -> ScrubReport {
    let mut r = ScrubReport {
        after,
        scanned: 0,
        failed: 0,
        first_failure: None,
        verified_bytes: 0,
        done: rows.len() <= maximum,
    };
    let mut attempted = 0u64;
    for row in rows.iter().take(maximum) {
        let v = verify(row, MAX_BODY);
        let length = match v {
            Verified::Ok(n) => n,
            Verified::Corrupt => row.3,
            _ => 0,
        };
        let Some(next) = attempted.checked_add(length).filter(|n| *n <= MAX_BODY) else {
            r.done = false;
            break;
        };
        attempted = next;
        match v {
            Verified::Ok(n) => r.verified_bytes += n,
            Verified::Integrity | Verified::Corrupt => {
                r.failed += 1;
                r.first_failure.get_or_insert(row.0.clone());
            }
            Verified::Capacity => panic!("maximum is MAX_BODY"),
        }
        r.scanned += 1;
        r.after = Some(row.0.clone());
    }
    r
}

#[test]
fn a_scrub_reports_what_postgres_reports() {
    with_world(160, |m, db, e| {
        let mut w = World::default();
        let a1 = bid(1, 0, 0x11);
        let a2 = bid(2, 0, 0x22);
        account(m, e, &mut w, &a1, 10);
        account(m, e, &mut w, &a2, 4);
        let ok_ids: Vec<_> = (0..3).map(|n| bid(0x10, n, 1)).collect();
        blobs(m, db, e, &mut w, &a1, b"sound body", None, 5, true, &ok_ids);
        // A manifest whose digest is not its body's: Corrupt.
        let bad = vec![bid(0x20, 0, 2)];
        blobs(
            m,
            db,
            e,
            &mut w,
            &a1,
            b"rotten",
            Some((6, sha(b"other!"))),
            5,
            false,
            &bad,
        );
        // Changed past the account's sequence: blob_metadata's Integrity.
        let late = vec![bid(0x30, 0, 3)];
        blobs(m, db, e, &mut w, &a2, b"late", None, 5, false, &late);
        // Two manifests of 40 MiB (bodies that are not): the second
        // passes the 64 MiB a snapshot verifies.
        let big = vec![bid(0x40, 0, 4), bid(0x40, 1, 4)];
        blobs(
            m,
            db,
            e,
            &mut w,
            &a2,
            b"big",
            Some((40 << 20, sha(b"x"))),
            1,
            false,
            &big,
        );
        let end = port_last(m, e).unwrap();
        assert_eq!(Some(end.clone()), w.last());
        let mut after = None;
        let mut reports = vec![];
        for _ in 0..10 {
            let want_rows = pg_page(&w, after.as_deref(), &end, 4, |_| true);
            let (rows, _) = port_page(m, e, "blob_scrub_page", after.as_deref(), &end, 4, &[]);
            assert_eq!(rows, want_rows);
            let want = scrub_report(&want_rows, after.clone(), 4);
            let got = scrub_report(&rows, after.clone(), 4);
            assert_eq!(got, want);
            reports.push((got.scanned, got.failed, got.verified_bytes, got.done));
            if got.done {
                break;
            }
            after = got.after;
        }
        let sound = 3 * b"sound body".len() as u64;
        assert_eq!(
            reports,
            [(4, 1, sound, false), (2, 2, 0, false), (1, 1, 0, true)]
        );
    });
}

// ---- the audit and the delivery body -----------------------------------------

/// postgres_blob_audit::inspect's answer: the verified manifest, or
/// Missing, Integrity (blob_metadata's) or Corrupt.
#[derive(Debug, PartialEq, Eq)]
enum Audit {
    Ok(Manifest),
    Missing,
    Failed(Verified),
}

fn audit_model(w: &World, acct: &[u8], id: &[u8]) -> Audit {
    let Some(b) = w.blobs.iter().find(|b| b.account == acct && b.id == id) else {
        return Audit::Missing;
    };
    if !w.accounts.contains_key(acct) {
        return Audit::Missing;
    }
    let r = manifest_of(w, b);
    match verify(&r, MAX_BODY) {
        Verified::Ok(_) => Audit::Ok(r),
        v => Audit::Failed(v),
    }
}

/// The port: account_state and 4c's blob_read in one snapshot.
fn audit_port(m: &mut Mta<'_>, e: &Eng<'_>, acct: &[u8], id: &[u8]) -> Audit {
    let state = m.query(e, OWNER, "account_state", &[by(acct)]);
    let rows = m.query(e, OWNER, "blob_read", &[by(acct), by(id)]);
    let (Some(s), Some(r)) = (state.first(), rows.first()) else {
        return Audit::Missing;
    };
    let row: Manifest = (
        [acct, id].concat(),
        s[0].u(),
        s[1].u(),
        r[0].u(),
        r[1].by().to_vec(),
        r[2].t(),
        r[3].u(),
        read_blob(e, &r[4]),
    );
    match verify(&row, MAX_BODY) {
        Verified::Ok(_) => Audit::Ok(row),
        v => Audit::Failed(v),
    }
}

#[test]
fn a_body_audit_is_postgres_s() {
    with_world(64, |m, db, e| {
        let mut w = World::default();
        let a1 = bid(1, 0, 0x11);
        let a2 = bid(2, 0, 0x22);
        account(m, e, &mut w, &a1, 10);
        account(m, e, &mut w, &a2, 3);
        let body = vec![0x61u8; 300_000];
        blobs(
            m,
            db,
            e,
            &mut w,
            &a1,
            &body,
            None,
            5,
            true,
            &[bid(0x10, 0, 1)],
        );
        blobs(
            m,
            db,
            e,
            &mut w,
            &a1,
            b"x",
            Some((1, sha(b"y"))),
            5,
            false,
            &[bid(0x10, 1, 1)],
        );
        blobs(
            m,
            db,
            e,
            &mut w,
            &a2,
            b"late",
            None,
            4,
            false,
            &[bid(0x10, 2, 1)],
        );
        let cases = [
            (&a1, bid(0x10, 0, 1)),
            (&a1, bid(0x10, 1, 1)),
            (&a2, bid(0x10, 2, 1)),
            // Another account's id, an absent id, an absent account.
            (&a2, bid(0x10, 0, 1)),
            (&a1, bid(0x10, 9, 1)),
            (&bid(3, 0, 0x33), bid(0x10, 0, 1)),
        ];
        let mut answers = vec![];
        for (acct, id) in cases {
            let want = audit_model(&w, acct, &id);
            assert_eq!(audit_port(m, e, acct, &id), want);
            answers.push(match want {
                Audit::Ok(r) => format!("ok {}", r.7.len()),
                Audit::Missing => "missing".into(),
                Audit::Failed(v) => format!("{v:?}"),
            });
        }
        assert_eq!(
            answers,
            [
                "ok 300000",
                "Corrupt",
                "Integrity",
                "missing",
                "missing",
                "missing"
            ]
        );
    });
}

/// postgres_delivery_body::with_submission's answers.
#[derive(Debug, PartialEq, Eq)]
enum Delivery {
    Ok {
        blob: Vec<u8>,
        length: u64,
        digest: Vec<u8>,
        created_at: i64,
        body: Vec<u8>,
    },
    Policy,
    Missing,
    Integrity,
    Capacity,
}

/// One submission of the delivery world.
struct Sub {
    account: Vec<u8>,
    id: Vec<u8>,
    blob: Vec<u8>,
    route: &'static str,
    destination: Vec<u8>,
    changed: u64,
}

/// The PostgreSQL code: the policy and maximum checks, the selection,
/// the row (route-scoped, completed or not), blob_metadata's checks.
#[allow(clippy::too_many_arguments)]
fn delivery_model(
    w: &World,
    subs: &[Sub],
    generation: u64,
    acct: &[u8],
    sub: &[u8],
    route: &str,
    dest: &[u8],
    maximum: u64,
) -> Delivery {
    if maximum > MAX_BODY {
        return Delivery::Capacity;
    }
    // config_selection holds generation 1 at VERSION.
    if generation != 1 {
        return Delivery::Policy;
    }
    let Some(s) = subs
        .iter()
        .find(|s| s.account == acct && s.id == sub && s.route == route && s.destination == dest)
    else {
        return Delivery::Missing;
    };
    let Some(&sequence) = w.accounts.get(acct) else {
        return Delivery::Missing;
    };
    let b = w
        .blobs
        .iter()
        .find(|b| b.account == acct && b.id == s.blob)
        .unwrap();
    if s.changed > sequence || b.changed > sequence || b.length > MAX_BODY {
        return Delivery::Integrity;
    }
    if b.length > maximum {
        return Delivery::Capacity;
    }
    Delivery::Ok {
        blob: b.id.clone(),
        length: b.length,
        digest: b.digest.clone(),
        // s9_blobs' created_at.
        created_at: 7,
        body: b.body.clone(),
    }
}

/// The port: selection_state, account_state and delivery_body in one
/// snapshot, the same checks over them.
#[allow(clippy::too_many_arguments)]
fn delivery_port(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    role: &str,
    generation: u64,
    acct: &[u8],
    sub: &[u8],
    route: &str,
    dest: &[u8],
    maximum: u64,
) -> Delivery {
    if maximum > MAX_BODY {
        return Delivery::Capacity;
    }
    let sel = m.query(e, role, "selection_state", &[]);
    if sel[0][0].u() != generation || sel[0][1] != id(VERSION) {
        return Delivery::Policy;
    }
    let rows = m.query(
        e,
        role,
        "delivery_body",
        &[by(acct), by(sub), s(route), by(dest)],
    );
    let Some(r) = rows.first() else {
        return Delivery::Missing;
    };
    assert_eq!(rows.len(), 1);
    let state = m.query(e, role, "account_state", &[by(acct)]);
    let sequence = state[0][0].u();
    if state[0][1].u() > sequence || r[1].u() > sequence || r[5].u() > sequence {
        return Delivery::Integrity;
    }
    let length = r[2].u();
    if length > MAX_BODY {
        return Delivery::Integrity;
    }
    if length > maximum {
        return Delivery::Capacity;
    }
    Delivery::Ok {
        blob: r[0].by().to_vec(),
        length,
        digest: r[3].by().to_vec(),
        created_at: r[4].t(),
        body: read_blob(e, &r[6]),
    }
}

#[test]
fn a_delivery_body_is_postgres_s() {
    with_world(64, |m, db, e| {
        let mut w = World::default();
        let a1 = bid(1, 0, 0x11);
        let a2 = bid(2, 0, 0x22);
        account(m, e, &mut w, &a1, 100);
        account(m, e, &mut w, &a2, 4);
        let content = b"configuration";
        let tk = upload(db, content);
        let up = [Upload {
            add: tk.add(),
            trigrams: None,
        }];
        ok(m.txn_op(
            e,
            OWNER,
            [0; 16],
            &[("s9_select", vec![a(id(VERSION)), blob(content)])],
            &up,
        ));
        let body = vec![0x62u8; 70_000];
        let b1 = bid(0x10, 0, 1);
        let b2 = bid(0x10, 1, 2);
        blobs(
            m,
            db,
            e,
            &mut w,
            &a1,
            &body,
            None,
            9,
            false,
            std::slice::from_ref(&b1),
        );
        blobs(
            m,
            db,
            e,
            &mut w,
            &a2,
            b"other",
            None,
            3,
            false,
            std::slice::from_ref(&b2),
        );
        // A body changed past its account's sequence (100).
        let b3 = bid(0x10, 2, 1);
        blobs(
            m,
            db,
            e,
            &mut w,
            &a1,
            b"late",
            None,
            101,
            false,
            std::slice::from_ref(&b3),
        );
        let d = vec![0xD0u8; 32];
        let open = bid(0x20, 0, 1);
        let done = bid(0x20, 1, 1);
        let other = bid(0x20, 2, 2);
        let late = bid(0x20, 3, 1);
        let mut subs = vec![];
        for (acct, sub, blob_id, completed) in [
            (&a1, &open, &b1, None),
            (&a1, &done, &b1, Some(77)),
            (&a2, &other, &b2, None),
            (&a1, &late, &b3, None),
        ] {
            let completed = completed.map_or(null(), t);
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "s2_submissions",
                    vec![
                        by(acct),
                        by(blob_id),
                        t(10),
                        t(20),
                        completed,
                        s("smtp"),
                        by(&d),
                        arr(std::slice::from_ref(sub)),
                    ],
                )],
            ));
            subs.push(Sub {
                account: acct.clone(),
                id: sub.clone(),
                blob: blob_id.clone(),
                route: "smtp",
                destination: d.clone(),
                changed: 5,
            });
        }
        let dx = vec![0xD1u8; 32];
        let a3 = bid(3, 0, 0x33);
        type Case<'a> = (u64, &'a [u8], &'a [u8], &'a str, &'a [u8], u64);
        let cases: Vec<Case<'_>> = vec![
            (1, &a1, &open, "smtp", &d, MAX_BODY),
            // A completed submission: attempt_body has none.
            (1, &a1, &done, "smtp", &d, MAX_BODY),
            (1, &a1, &open, "smtp", &d, 70_000),
            (1, &a1, &open, "smtp", &d, 69_999),
            (1, &a1, &open, "smtp", &d, MAX_BODY + 1),
            (1, &a1, &open, "other", &d, MAX_BODY),
            (1, &a1, &open, "smtp", &dx, MAX_BODY),
            (1, &a1, &other, "smtp", &d, MAX_BODY),
            (1, &a3, &open, "smtp", &d, MAX_BODY),
            // The submission changed past its account's sequence.
            (1, &a2, &other, "smtp", &d, MAX_BODY),
            // The body changed past it, the submission not.
            (1, &a1, &late, "smtp", &d, MAX_BODY),
            // Another selection than the binding's.
            (2, &a1, &open, "smtp", &d, MAX_BODY),
        ];
        let mut answers = vec![];
        for (generation, acct, sub, route, dest, maximum) in cases {
            let want = delivery_model(&w, &subs, generation, acct, sub, route, dest, maximum);
            for role in [RELAY, FRONTEND, OWNER] {
                let got = delivery_port(m, e, role, generation, acct, sub, route, dest, maximum);
                assert_eq!(got, want, "{role} {sub:02x?} {route} {maximum}");
            }
            answers.push(match want {
                Delivery::Ok { length, .. } => format!("ok {length}"),
                d => format!("{d:?}"),
            });
        }
        assert_eq!(
            answers,
            [
                "ok 70000",
                "ok 70000",
                "ok 70000",
                "Capacity",
                "Capacity",
                "Missing",
                "Missing",
                "Missing",
                "Missing",
                "Integrity",
                "Integrity",
                "Policy"
            ]
        );
        // The difference from attempt_body: a completed submission.
        let args = |sub: &[u8]| vec![by(&a1), by(sub), s("smtp"), by(&d)];
        assert!(m.query(e, RELAY, "attempt_body", &args(&done)).is_empty());
        assert_eq!(m.query(e, RELAY, "delivery_body", &args(&done)).len(), 1);
    });
}

// ---- the backfill's page -----------------------------------------------------

#[test]
fn the_backfill_pages_are_postgres_s() {
    with_world(96, |m, db, e| {
        let mut w = World::default();
        let a1 = bid(1, 0, 0x11);
        let a2 = bid(2, 0, 0x22);
        account(m, e, &mut w, &a1, 50);
        account(m, e, &mut w, &a2, 50);
        // The all-zero id named, 4,200 bodies no email names ahead of 20
        // named ones, each its predecessor's successor, and the all-ones
        // id named last; a2's named bodies interleave by id but are
        // another account's.
        let unnamed: Vec<_> = (0..4200).map(|n| bid(0x10, n, 0)).collect();
        blobs(m, db, e, &mut w, &a1, b"upload", None, 5, false, &unnamed);
        let mut named = vec![vec![0u8; 16]];
        let mut next = bid(0x80, 0, 0);
        for _ in 0..20 {
            named.push(next.clone());
            next = successor(&next).unwrap();
        }
        named.push(vec![0xFF; 16]);
        blobs(m, db, e, &mut w, &a1, b"mail", None, 6, true, &named);
        let theirs: Vec<_> = (0..30).map(|n| bid(0x08, n, 2)).collect();
        blobs(m, db, e, &mut w, &a2, b"theirs", None, 6, true, &theirs);
        let model = |w: &World, after: Option<&[u8]>, maximum: usize| -> Vec<Manifest> {
            w.sorted()
                .iter()
                .filter(|b| b.account == a1 && b.named)
                .filter(|b| after.is_none_or(|x| b.id.as_slice() > x))
                .take(maximum + 1)
                .map(|b| manifest_of(w, b))
                .collect()
        };
        for maximum in [1, 16] {
            let mut after: Option<Vec<u8>> = None;
            let mut seen = 0;
            let mut cuts = 0;
            loop {
                let want = model(&w, after.as_deref(), maximum);
                let start = match &after {
                    None => vec![0; 16],
                    Some(x) => match successor(x) {
                        Some(s) => s,
                        None => break,
                    },
                };
                let (rows, c) = pages(m, e, OWNER, "backfill_blobs", &[by(&a1), by(&start)]);
                cuts += c;
                let state = m.query(e, OWNER, "account_state", &[by(&a1)]);
                let got: Vec<Manifest> = rows
                    .iter()
                    .take(maximum + 1)
                    .map(|r| {
                        (
                            [a1.as_slice(), r[0].by()].concat(),
                            state[0][0].u(),
                            state[0][1].u(),
                            r[1].u(),
                            r[2].by().to_vec(),
                            r[3].t(),
                            r[4].u(),
                            read_blob(e, &r[5]),
                        )
                    })
                    .collect();
                assert_eq!(got, want, "after {after:02x?}");
                let taken = want.len().min(maximum);
                seen += taken;
                if want.len() <= maximum {
                    break;
                }
                after = Some(want[taken - 1].0[16..].to_vec());
            }
            assert_eq!(seen, 22);
            assert!(cuts > 0, "a page passes 4,200 unnamed bodies");
        }
        // The all-ones id: no successor, no query; PostgreSQL's page past
        // it is empty.
        assert!(model(&w, Some(&[0xFF; 16]), 16).is_empty());
    });
}

// ---- search preparation's page -----------------------------------------------

#[test]
fn the_search_preparation_pages_are_postgres_s() {
    with_world(160, |m, db, e| {
        let mut w = World::default();
        let a0 = vec![0u8; 16];
        let a1 = bid(1, 0, 0x11);
        let af = vec![0xFFu8; 16];
        for x in [&a0, &a1, &af] {
            account(m, e, &mut w, x, 50);
        }
        let body: &[u8] = b"a message";
        let (len, dig) = (body.len() as u64, sha(body));
        // a0: 4,200 bodies no email names ahead of the rest.
        let unnamed: Vec<_> = (0..4200).map(|n| bid(0x01, n, 0)).collect();
        blobs(m, db, e, &mut w, &a0, body, None, 5, false, &unnamed);
        // a0: 900 named and currently prepared.
        let current: Vec<_> = (0..900).map(|n| bid(0x02, n, 1)).collect();
        blobs(m, db, e, &mut w, &a0, body, None, 5, true, &current);
        let cur = Search {
            version: SV,
            length: len,
            digest: dig.clone(),
            text: true,
        };
        search_rows(m, db, e, &mut w, &a0, cur.clone(), &current);
        // a1: each way a row is not current, a current one, none, and a
        // body no email names.
        let kinds: Vec<(Vec<u8>, bool, Option<Search>)> = vec![
            (bid(0x10, 0, 2), true, None),
            (
                bid(0x10, 1, 2),
                true,
                Some(Search {
                    version: SV + 1,
                    ..cur.clone()
                }),
            ),
            (
                bid(0x10, 2, 2),
                true,
                Some(Search {
                    length: len + 1,
                    ..cur.clone()
                }),
            ),
            (
                bid(0x10, 3, 2),
                true,
                Some(Search {
                    digest: sha(b"another"),
                    ..cur.clone()
                }),
            ),
            (
                bid(0x10, 4, 2),
                true,
                Some(Search {
                    text: false,
                    ..cur.clone()
                }),
            ),
            (bid(0x10, 5, 2), true, Some(cur.clone())),
            (bid(0x10, 6, 2), false, None),
        ];
        for (x, named, srow) in &kinds {
            blobs(
                m,
                db,
                e,
                &mut w,
                &a1,
                body,
                None,
                6,
                *named,
                std::slice::from_ref(x),
            );
            if let Some(srow) = srow {
                search_rows(m, db, e, &mut w, &a1, srow.clone(), std::slice::from_ref(x));
            }
        }
        // a1: 20 more unprepared, each its predecessor's successor, so a
        // page of 16 reads its 17th row and a cursor's successor is a row.
        let mut more = vec![bid(0x20, 0, 0)];
        for _ in 1..20 {
            let next = successor(more.last().unwrap()).unwrap();
            more.push(next);
        }
        blobs(m, db, e, &mut w, &a1, body, None, 6, true, &more);
        // af: the all-ones key, unprepared.
        blobs(
            m,
            db,
            e,
            &mut w,
            &af,
            body,
            None,
            7,
            true,
            &[vec![0xFF; 16]],
        );
        let pred = |b: &Blob| {
            b.named
                && !b.search.as_ref().is_some_and(|s| {
                    s.version == SV && s.length == b.length && s.digest == b.digest && s.text
                })
        };
        let extra = [u(SV)];
        for maximum in [1, 3, 16] {
            let (seen, cuts) = walk_both(
                m,
                e,
                &w,
                "search_prepare_blobs",
                None,
                maximum,
                &extra,
                &pred,
            );
            let mut want: Vec<Vec<u8>> = (0..5)
                .map(|n| [a1.as_slice(), &bid(0x10, n, 2)].concat())
                .chain(more.iter().map(|x| [a1.as_slice(), x].concat()))
                .collect();
            want.push(vec![0xFF; 32]);
            assert_eq!(seen, want);
            assert!(cuts > 0, "the first page passes 5,100 bodies");
        }
        // An upper key before the all-ones account.
        let mid = [a1.as_slice(), &[0xFF; 16]].concat();
        let (seen, _) = walk_both(
            m,
            e,
            &w,
            "search_prepare_blobs",
            Some(&mid),
            16,
            &extra,
            &pred,
        );
        assert_eq!(seen.len(), 25);
    });
}

// ---- the derived rows' writes ------------------------------------------------

/// postgres_summaries::VERSION and postgres_mime_evidence::VERSION as a
/// run derives them.
type Versions = (u64, u64);

/// One body's derived values: four summary fields, an interpretation
/// (header bytes, part table, chunk hashes, manifest digest) and a
/// search value (fields, their digest, candidate text); None where
/// td-mta derives none.
#[derive(Clone, Debug, Default)]
struct Derived {
    fields: Option<Vec<Vec<u8>>>,
    interp: Option<Interp>,
    search: Option<SearchValue>,
}

/// Header bytes, part table, chunk hashes, manifest digest.
type Interp = (u64, Vec<u8>, Vec<u8>, Vec<u8>);
/// Fields, their digest, candidate text.
type SearchValue = (Vec<u8>, Vec<u8>, Vec<u8>);

/// A body's number, its id's third byte.
fn num(id: &[u8]) -> u8 {
    id[2]
}

/// Whether a search value lacks a part of the body: those of one version
/// and not those of the next, told by their fields' digest.
fn incomplete(digest: &[u8]) -> bool {
    digest[0] % 2 == 1
}

/// The values a run of `version` derives: every one, but where `none`
/// names the body's number for that kind.
fn derive(id: &[u8], version: u64, none: &[(u8, &str)]) -> Derived {
    let n = num(id);
    let off = |k: &str| none.contains(&(n, k));
    Derived {
        fields: (!off("fields")).then(|| {
            ["subject", "from", "to", "date"]
                .iter()
                .map(|f| format!("{f} {version} {n}").into_bytes())
                .collect()
        }),
        interp: (!off("interp")).then(|| {
            (
                u64::from(n) + 100,
                format!("part table {version} {n}").into_bytes(),
                vec![n; 32 * usize::from(1 + n % 3)],
                vec![version as u8; 32],
            )
        }),
        search: (!off("search")).then(|| {
            (
                format!("search fields {version} {n}").into_bytes(),
                vec![0xA0 + version as u8; 32],
                format!("a needle{version}x{n}y in the text").into_bytes(),
            )
        }),
    }
}

/// A summary row with its fields; an interpretation row; a search row.
type SumRow = (u64, u64, Vec<u8>, Vec<Vec<u8>>);
type IntRow = (u64, u64, Vec<u8>, u64, Vec<u8>, Vec<u8>, Vec<u8>);
type SearchRow = (u64, u64, Vec<u8>, Vec<u8>, Vec<u8>, Option<Vec<u8>>, bool);

/// An account's derived tables by blob id.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Tables {
    summaries: BTreeMap<Vec<u8>, SumRow>,
    interps: BTreeMap<Vec<u8>, IntRow>,
    search: BTreeMap<Vec<u8>, SearchRow>,
}

fn dump(m: &mut Mta<'_>, e: &Eng<'_>, acct: &[u8]) -> Tables {
    let mut t = Tables::default();
    for r in m.query(e, OWNER, "d9_summaries", &[by(acct)]) {
        let row = (r[1].u(), r[2].u(), r[3].by().to_vec(), vec![]);
        t.summaries.insert(r[0].by().to_vec(), row);
    }
    for r in m.query(e, OWNER, "d9_fields", &[by(acct)]) {
        let row = t.summaries.get_mut(r[0].by()).unwrap();
        assert_eq!(row.3.len() as u64, r[1].u());
        row.3.push(r[2].by().to_vec());
    }
    for r in m.query(e, OWNER, "d9_interpretations", &[by(acct)]) {
        let row = (
            r[1].u(),
            r[2].u(),
            r[3].by().to_vec(),
            r[4].u(),
            read_blob(e, &r[5]),
            r[6].by().to_vec(),
            r[7].by().to_vec(),
        );
        t.interps.insert(r[0].by().to_vec(), row);
    }
    for r in m.query(e, OWNER, "d9_search", &[by(acct)]) {
        let text = match &r[6] {
            V::N => None,
            b => Some(read_blob(e, b)),
        };
        let row = (
            r[1].u(),
            r[2].u(),
            r[3].by().to_vec(),
            read_blob(e, &r[4]),
            r[5].by().to_vec(),
            text,
            r[7] == V::B(true),
        );
        t.search.insert(r[0].by().to_vec(), row);
    }
    t
}

/// postgres_summary_backfill::Report and postgres_search_prepare's
/// counts in one shape.
#[derive(Debug, Default, PartialEq, Eq)]
struct Report {
    scanned: usize,
    written: usize,
    skipped: usize,
    structures_written: usize,
    structures_skipped: usize,
    searches_written: usize,
    searches_skipped: usize,
    verified_bytes: u64,
    after: Option<Vec<u8>>,
    done: bool,
}

/// A page row the loop reads: (account, id, length, digest).
type Row = (Vec<u8>, Vec<u8>, u64, Vec<u8>);

/// One write the loop decides: a derived row put or a search row
/// dropped, for (account, id, length, digest).
#[derive(Clone, Debug)]
enum Write {
    Summary(Row, Vec<Vec<u8>>),
    Interp(Row, Interp),
    Search(Row, SearchValue),
    Drop(Row),
}

/// run_with_options' and search_prepare::run's loop over a page's rows,
/// as td-mta keeps it: the byte bounds (verified, output, search), the
/// counts and the writes. `summaries` false is search preparation's.
fn derive_loop(
    rows: &[Row],
    maximum: usize,
    after: Option<Vec<u8>>,
    summaries: bool,
    structure: bool,
    search: bool,
    d: &dyn Fn(&Row) -> Derived,
) -> (Report, Vec<Write>) {
    const MAX_SEARCH: usize = 8 * 1024 * 1024 + 4 * 65536;
    let mut r = Report {
        after,
        done: rows.len() <= maximum,
        ..Report::default()
    };
    let mut writes = vec![];
    let (mut output, mut search_bytes) = (0usize, 0usize);
    for row in rows.iter().take(maximum) {
        let length = row.2;
        let first_free = !summaries || r.scanned != 0;
        if first_free && r.verified_bytes + length > MAX_BODY {
            r.done = false;
            break;
        }
        let v = d(row);
        let interp = if structure { v.interp.clone() } else { None };
        let value = if search { v.search.clone() } else { None };
        r.verified_bytes += length;
        if summaries {
            let size = v
                .fields
                .as_ref()
                .map_or(0, |f| f.iter().map(Vec::len).sum())
                + interp.as_ref().map_or(0, |i| i.1.len() + i.2.len() + 32);
            if output + size > 256 * 1024 {
                r.done = false;
                break;
            }
            let ssize = value.as_ref().map_or(0, |s| s.0.len() + s.2.len());
            if search_bytes + ssize > 2 * MAX_SEARCH {
                r.done = false;
                break;
            }
            search_bytes += ssize;
            output += size;
            match &v.fields {
                Some(f) => {
                    writes.push(Write::Summary(row.clone(), f.clone()));
                    r.written += 1;
                }
                None => r.skipped += 1,
            }
            match interp {
                Some(i) => {
                    writes.push(Write::Interp(row.clone(), i));
                    r.structures_written += 1;
                }
                None if structure => r.structures_skipped += 1,
                None => {}
            }
            if search {
                match value {
                    Some(s) => {
                        writes.push(Write::Search(row.clone(), s));
                        r.searches_written += 1;
                    }
                    None => {
                        writes.push(Write::Drop(row.clone()));
                        r.searches_skipped += 1;
                    }
                }
            }
        } else {
            let ssize = value.as_ref().map_or(0, |s| s.0.len() + s.2.len());
            if output + ssize > 2 * MAX_SEARCH {
                r.done = false;
                break;
            }
            output += ssize;
            match value {
                Some(s) => {
                    writes.push(Write::Search(row.clone(), s));
                    r.written += 1;
                }
                None => {
                    writes.push(Write::Drop(row.clone()));
                    r.skipped += 1;
                }
            }
        }
        r.scanned += 1;
        r.after = Some(if summaries {
            row.1.clone()
        } else {
            [row.0.as_slice(), &row.1].concat()
        });
    }
    (r, writes)
}

/// PostgreSQL's writes: the upserts and the DELETE, into the model.
fn apply_model(t: &mut BTreeMap<Vec<u8>, Tables>, writes: &[Write], v: Versions) {
    for wr in writes {
        match wr {
            Write::Summary(r, f) => {
                let row = (v.0, r.2, r.3.clone(), f.clone());
                t.entry(r.0.clone())
                    .or_default()
                    .summaries
                    .insert(r.1.clone(), row);
            }
            Write::Interp(r, i) => {
                let row = (
                    v.1,
                    r.2,
                    r.3.clone(),
                    i.0,
                    i.1.clone(),
                    i.2.clone(),
                    i.3.clone(),
                );
                t.entry(r.0.clone())
                    .or_default()
                    .interps
                    .insert(r.1.clone(), row);
            }
            Write::Search(r, s) => {
                let row = (
                    SV,
                    r.2,
                    r.3.clone(),
                    s.0.clone(),
                    s.1.clone(),
                    Some(s.2.clone()),
                    incomplete(&s.1),
                );
                t.entry(r.0.clone())
                    .or_default()
                    .search
                    .insert(r.1.clone(), row);
            }
            Write::Drop(r) => {
                t.entry(r.0.clone()).or_default().search.remove(&r.1);
            }
        }
    }
}

/// The new blobs a write uploads: the part table, the search fields
/// and text.
fn uploads_of(wr: &Write) -> Vec<(Vec<u8>, bool)> {
    match wr {
        Write::Interp(_, i) => vec![(i.1.clone(), false)],
        Write::Search(_, s) => vec![(s.0.clone(), false), (s.2.clone(), true)],
        _ => vec![],
    }
}

/// A write's call.
fn call_of(wr: &Write, v: Versions, epoch: u8) -> Call {
    let head = |r: &Row| vec![a(id(epoch)), by(&r.0), by(&r.1)];
    match wr {
        Write::Summary(r, f) => {
            let mut args = head(r);
            args.extend([
                u(v.0),
                u(r.2),
                by(&r.3),
                A::Arr(f.iter().map(|x| V::By(x.clone())).collect()),
            ]);
            ("summary_put", args)
        }
        Write::Interp(r, i) => {
            let mut args = head(r);
            args.extend([
                u(v.1),
                u(r.2),
                by(&r.3),
                u(i.0),
                blob(&i.1),
                by(&i.2),
                by(&i.3),
            ]);
            ("interpretation_put", args)
        }
        Write::Search(r, s) => {
            let mut args = head(r);
            args.extend([u(SV), u(r.2), by(&r.3), blob(&s.0), by(&s.1), blob(&s.2)]);
            args.push(a(V::B(incomplete(&s.1))));
            ("search_put", args)
        }
        Write::Drop(r) => ("search_drop", head(r)),
    }
}

/// Send `writes` as one Txn with their uploads, the candidate texts'
/// trigram sets extracted as a connection's upload would.
fn send(m: &mut Mta<'_>, db: &SDb<'_>, e: &mut Eng<'_>, writes: &[Write], v: Versions) -> End {
    send_at(m, db, e, writes, v, EPOCH)
}

fn send_at(
    m: &mut Mta<'_>,
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    writes: &[Write],
    v: Versions,
    epoch: u8,
) -> End {
    let bodies: Vec<(Vec<u8>, bool)> = writes.iter().flat_map(uploads_of).collect();
    let sets: Vec<Vec<u32>> = bodies.iter().map(|(b, _)| trigrams(b)).collect();
    let tickets: Vec<_> = bodies.iter().map(|(b, _)| upload(db, b)).collect();
    let ups: Vec<Upload<'_>> = tickets
        .iter()
        .zip(&bodies)
        .zip(&sets)
        .map(|((tk, (_, text)), set)| Upload {
            add: tk.add(),
            trigrams: text.then_some(set.as_slice()),
        })
        .collect();
    let calls: Vec<Call> = writes.iter().map(|w| call_of(w, v, epoch)).collect();
    m.txn_op(e, OWNER, [0; 16], &calls, &ups)
}

/// td-mta's split of a page's writes into Txns: a blob's writes stay
/// together, and a Txn uploads at most td-db's 16 new blobs (gap 33).
fn split(writes: &[Write]) -> Vec<Vec<Write>> {
    let mut out: Vec<Vec<Write>> = vec![];
    let mut cur: Vec<Write> = vec![];
    let mut n = 0;
    let key = |w: &Write| match w {
        Write::Summary(r, _) | Write::Interp(r, _) | Write::Search(r, _) | Write::Drop(r) => {
            (r.0.clone(), r.1.clone())
        }
    };
    let mut i = 0;
    while i < writes.len() {
        let k = key(&writes[i]);
        let mut j = i;
        while j < writes.len() && key(&writes[j]) == k {
            j += 1;
        }
        let group = &writes[i..j];
        let ups: usize = group.iter().map(|w| uploads_of(w).len()).sum();
        if n + ups > 16 && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            n = 0;
        }
        cur.extend_from_slice(group);
        n += ups;
        i = j;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// One backfill run of an account, PostgreSQL's against the port: the
/// page, the loop, the writes (one transaction; the port's split by
/// gap 33), the report and the account's derived tables.
#[allow(clippy::too_many_arguments)]
fn backfill_both(
    m: &mut Mta<'_>,
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    w: &World,
    model: &mut BTreeMap<Vec<u8>, Tables>,
    acct: &[u8],
    after: Option<Vec<u8>>,
    maximum: usize,
    flags: (bool, bool),
    v: Versions,
    none: &[(u8, &str)],
) -> Report {
    let d = |r: &Row| derive(&r.1, v.0, none);
    // PostgreSQL: the page by the account's named blobs past `after`.
    let rows: Vec<Row> = w
        .sorted()
        .iter()
        .filter(|b| b.account == acct && b.named)
        .filter(|b| after.as_ref().is_none_or(|x| b.id > *x))
        .take(maximum + 1)
        .map(|b| (b.account.clone(), b.id.clone(), b.length, b.digest.clone()))
        .collect();
    let (want, writes) = derive_loop(&rows, maximum, after.clone(), true, flags.0, flags.1, &d);
    apply_model(model, &writes, v);
    // The port: account_state, backfill_blobs from the cursor's
    // successor, the same loop, the Txns.
    assert_eq!(m.query(e, OWNER, "account_state", &[by(acct)]).len(), 1);
    let start = match &after {
        None => Some(vec![0; 16]),
        Some(x) => successor(x),
    };
    let got_rows: Vec<Row> = match start {
        None => vec![],
        Some(start) => {
            let (rows, _) = pages(m, e, OWNER, "backfill_blobs", &[by(acct), by(&start)]);
            rows.iter()
                .take(maximum + 1)
                .map(|r| {
                    (
                        acct.to_vec(),
                        r[0].by().to_vec(),
                        r[1].u(),
                        r[2].by().to_vec(),
                    )
                })
                .collect()
        }
    };
    assert_eq!(got_rows, rows);
    let (got, port_writes) = derive_loop(&got_rows, maximum, after, true, flags.0, flags.1, &d);
    for txn in split(&port_writes) {
        assert_eq!(send(m, db, e, &txn, v), End::Committed(vec![]));
    }
    assert_eq!(got, want);
    for (x, t) in model.iter() {
        assert_eq!(&dump(m, e, x), t, "account {x:02x?}");
    }
    got
}

/// The search candidates of `term`: 4a's search_candidate_blobs.
fn candidates(m: &mut Mta<'_>, e: &Eng<'_>, acct: &[u8], term: &str) -> Vec<Vec<u8>> {
    let (rows, _) = pages(
        m,
        e,
        OWNER,
        "search_candidate_blobs",
        &[by(acct), u(SV), s(term)],
    );
    let mut v: Vec<Vec<u8>> = rows.iter().map(|r| r[0].by().to_vec()).collect();
    v.sort();
    v
}

#[test]
fn a_backfill_writes_what_postgres_writes() {
    with_world(96, |m, db, e| {
        let mut w = World::default();
        let a1 = bid(1, 0, 0x11);
        account(m, e, &mut w, &a1, 50);
        // Six named bodies, 0x10 .. 0x15 by number 0 .. 5, an unnamed
        // one between them, and the all-ones id named last.
        let named: Vec<_> = (0..6).map(|n| bid(0x10, n, 1)).collect();
        blobs(
            m,
            db,
            e,
            &mut w,
            &a1,
            b"mail one",
            None,
            5,
            true,
            &named[..3],
        );
        blobs(
            m,
            db,
            e,
            &mut w,
            &a1,
            b"upload",
            None,
            5,
            false,
            &[bid(0x10, 3, 9)],
        );
        blobs(
            m,
            db,
            e,
            &mut w,
            &a1,
            b"mail two",
            None,
            6,
            true,
            &named[3..],
        );
        blobs(
            m,
            db,
            e,
            &mut w,
            &a1,
            b"last",
            None,
            7,
            true,
            &[vec![0xFF; 16]],
        );
        let mut model: BTreeMap<Vec<u8>, Tables> = BTreeMap::new();
        model.insert(a1.clone(), Tables::default());
        // First run, version 1, every kind, in pages of 4: number 3
        // derives no interpretation, number 4 nothing.
        let none1: &[(u8, &str)] = &[(3, "interp"), (4, "fields"), (4, "interp"), (4, "search")];
        let mut after = None;
        let mut reports = vec![];
        loop {
            let r = backfill_both(
                m,
                db,
                e,
                &w,
                &mut model,
                &a1,
                after,
                4,
                (true, true),
                (1, 1),
                none1,
            );
            reports.push((
                r.scanned,
                r.written,
                r.skipped,
                r.structures_written,
                r.structures_skipped,
                r.searches_written,
                r.searches_skipped,
                r.done,
            ));
            if r.done {
                break;
            }
            after = r.after;
        }
        assert_eq!(
            reports,
            [(4, 4, 0, 3, 1, 4, 0, false), (3, 2, 1, 2, 1, 2, 1, true)]
        );
        assert_eq!(candidates(m, e, &a1, "needle1x2y"), vec![named[2].clone()]);
        // Second run, version 2: number 1 derives nothing (its summary and
        // interpretation kept, its search row dropped), number 3 no search
        // row (dropped), the rest replaced; one page of 16.
        let none2: &[(u8, &str)] = &[(1, "fields"), (1, "interp"), (1, "search"), (3, "search")];
        let r = backfill_both(
            m,
            db,
            e,
            &w,
            &mut model,
            &a1,
            None,
            16,
            (true, true),
            (2, 2),
            none2,
        );
        assert_eq!((r.scanned, r.written, r.skipped, r.done), (7, 6, 1, true));
        let t = &model[&a1];
        assert_eq!(t.summaries[&named[1]].0, 1);
        assert_eq!(t.summaries[&named[2]].0, 2);
        assert!(!t.search.contains_key(&named[1]) && !t.search.contains_key(&named[3]));
        // The trigram index follows the upserts and the deletes, pending
        // and merged: a replaced text's old term finds nothing.
        for merged in [false, true] {
            if merged {
                m.merge_trigrams(e);
            }
            assert_eq!(candidates(m, e, &a1, "needle2x2y"), vec![named[2].clone()]);
            assert_eq!(candidates(m, e, &a1, "needle1x2y"), Vec::<Vec<u8>>::new());
            assert_eq!(candidates(m, e, &a1, "needle1x1y"), Vec::<Vec<u8>>::new());
            assert_eq!(candidates(m, e, &a1, "needle1x3y"), Vec::<Vec<u8>>::new());
            assert_eq!(candidates(m, e, &a1, "needle2x0y"), vec![named[0].clone()]);
        }
        // Third run, summaries alone, version 3, from past number 1.
        let r = backfill_both(
            m,
            db,
            e,
            &w,
            &mut model,
            &a1,
            Some(named[1].clone()),
            16,
            (false, false),
            (3, 3),
            &[],
        );
        assert_eq!(
            (
                r.scanned,
                r.written,
                r.structures_written,
                r.searches_written
            ),
            (5, 5, 0, 0)
        );
        // An empty page past the all-ones id: no query.
        let r = backfill_both(
            m,
            db,
            e,
            &w,
            &mut model,
            &a1,
            Some(vec![0xFF; 16]),
            16,
            (true, true),
            (4, 4),
            &[],
        );
        assert_eq!((r.scanned, r.done), (0, true));
    });
}

/// One search preparation run, PostgreSQL's against the port.
#[allow(clippy::too_many_arguments)]
fn prepare_both(
    m: &mut Mta<'_>,
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    w: &World,
    model: &mut BTreeMap<Vec<u8>, Tables>,
    after: Option<Vec<u8>>,
    maximum: usize,
    none: &[(u8, &str)],
) -> Report {
    let d = |r: &Row| derive(&r.1, 1, none);
    let end = w.last().unwrap();
    assert_eq!(port_last(m, e), Some(end.clone()));
    let current = |b: &Blob, t: &BTreeMap<Vec<u8>, Tables>| {
        t.get(&b.account)
            .and_then(|t| t.search.get(&b.id))
            .is_some_and(|s| s.0 == SV && s.1 == b.length && s.2 == b.digest && s.5.is_some())
    };
    let rows: Vec<Row> = w
        .sorted()
        .iter()
        .filter(|b| after.as_ref().is_none_or(|x| World::key(b) > *x))
        .filter(|b| b.named && !current(b, model))
        .take(maximum + 1)
        .map(|b| (b.account.clone(), b.id.clone(), b.length, b.digest.clone()))
        .collect();
    let (want, writes) = derive_loop(&rows, maximum, after.clone(), false, false, true, &d);
    apply_model(model, &writes, (0, 0));
    let (got_rows, _) = port_page(
        m,
        e,
        "search_prepare_blobs",
        after.as_deref(),
        &end,
        maximum,
        &[u(SV)],
    );
    let got_rows: Vec<Row> = got_rows
        .into_iter()
        .map(|r| (r.0[..16].to_vec(), r.0[16..].to_vec(), r.3, r.4))
        .collect();
    assert_eq!(got_rows, rows);
    let (got, port_writes) = derive_loop(&got_rows, maximum, after, false, false, true, &d);
    for txn in split(&port_writes) {
        assert_eq!(send(m, db, e, &txn, (0, 0)), End::Committed(vec![]));
    }
    assert_eq!(got, want);
    for (x, t) in model.iter() {
        assert_eq!(&dump(m, e, x), t, "account {x:02x?}");
    }
    got
}

#[test]
fn search_preparation_writes_what_postgres_writes() {
    with_world(96, |m, db, e| {
        let mut w = World::default();
        let a1 = bid(1, 0, 0x11);
        let a2 = bid(2, 0, 0x22);
        account(m, e, &mut w, &a1, 50);
        account(m, e, &mut w, &a2, 50);
        let mut model: BTreeMap<Vec<u8>, Tables> = BTreeMap::new();
        // a1: 20 named bodies by number 0 .. 19, an unnamed one; a2: 5.
        let ids1: Vec<_> = (0..20).map(|n| bid(0x10, n, 1)).collect();
        blobs(m, db, e, &mut w, &a1, b"one", None, 5, true, &ids1);
        blobs(
            m,
            db,
            e,
            &mut w,
            &a1,
            b"none",
            None,
            5,
            false,
            &[bid(0x30, 0, 1)],
        );
        let ids2: Vec<_> = (0..5).map(|n| bid(0x10, 30 + n, 2)).collect();
        blobs(m, db, e, &mut w, &a2, b"two", None, 5, true, &ids2);
        for x in [&a1, &a2] {
            model.insert(x.clone(), Tables::default());
        }
        // A current row for a1's number 5, stale ones for 6 (another
        // version: rewritten) and 7 (another version, its text then
        // refused: dropped).
        let row = |n: usize, version: u64| {
            let s = derive(&ids1[n], version, &[]).search.unwrap();
            Write::Search((a1.clone(), ids1[n].clone(), 3, sha(b"one")), s)
        };
        let rows = [row(5, 1), row(6, 9), row(7, 9)];
        for wr in &rows {
            assert_eq!(
                send(m, db, e, std::slice::from_ref(wr), (0, 0)),
                End::Committed(vec![])
            );
        }
        apply_model(&mut model, &rows, (0, 0));
        // send writes every row at SV; set 6's and 7's to SV + 1, a
        // version the preparation does not ask for, so that
        // PostgreSQL's version test finds them stale, in both.
        for n in [6, 7] {
            ok(m.txn(
                e,
                OWNER,
                &[("s9_version", vec![by(&a1), by(&ids1[n]), u(SV + 1)])],
            ));
            model
                .get_mut(&a1)
                .unwrap()
                .search
                .get_mut(&ids1[n])
                .unwrap()
                .0 = SV + 1;
        }
        assert!(model[&a1].search.contains_key(&ids1[7]));
        let none: &[(u8, &str)] = &[(7, "search"), (31, "search")];
        let mut after = None;
        let mut reports = vec![];
        loop {
            let r = prepare_both(m, db, e, &w, &mut model, after, 16, none);
            reports.push((r.scanned, r.written, r.skipped, r.done));
            if r.done {
                break;
            }
            after = r.after;
        }
        // 25 named bodies but number 5's current row: 24 in pages of 16.
        assert_eq!(reports, [(16, 15, 1, false), (8, 7, 1, true)]);
        assert!(!dump(m, e, &a1).search.contains_key(&ids1[7]));
        // Again: only the refused ones (7, 31) are left to prepare.
        let r = prepare_both(m, db, e, &w, &mut model, None, 16, none);
        assert_eq!((r.scanned, r.written, r.skipped, r.done), (2, 0, 2, true));
        m.merge_trigrams(e);
        assert_eq!(candidates(m, e, &a1, "needle1x6y"), vec![ids1[6].clone()]);
        assert_eq!(candidates(m, e, &a1, "needle9x6y"), Vec::<Vec<u8>>::new());
    });
}

#[test]
fn a_derived_row_s_guards_refuse_and_apply_nothing() {
    with_world(64, |m, db, e| {
        let mut w = World::default();
        let a1 = bid(1, 0, 0x11);
        account(m, e, &mut w, &a1, 50);
        let ids: Vec<_> = (0..3).map(|n| bid(0x10, n, 1)).collect();
        blobs(m, db, e, &mut w, &a1, b"body", None, 5, true, &ids);
        let row = |id: &[u8], length: u64, digest: &[u8]| -> Row {
            (a1.clone(), id.to_vec(), length, digest.to_vec())
        };
        let d = derive(&ids[0], 1, &[]);
        let all = |r: Row| {
            vec![
                Write::Summary(r.clone(), d.fields.clone().unwrap()),
                Write::Interp(r.clone(), d.interp.clone().unwrap()),
                Write::Search(r.clone(), d.search.clone().unwrap()),
                Write::Drop(r),
            ]
        };
        let good = row(&ids[0], 4, &sha(b"body"));
        // Rows to replace and drop, so a refusal's "nothing applied"
        // is seen against rows that exist.
        let seeded = all(row(&ids[2], 4, &sha(b"body")));
        assert_eq!(send(m, db, e, &seeded[..3], (1, 1)), End::Committed(vec![]));
        let before = dump(m, e, &a1);
        let refused = |m: &Mta<'_>, call: u16, code: &str| End::Refused(call, m.code(code));
        // Another epoch, each statement: Epoch.
        for wr in all(good.clone()) {
            let end = send_at(m, db, e, &[wr], (1, 1), OTHER_EPOCH);
            assert_eq!(end, refused(m, 0, "epoch"));
        }
        // Another digest: Integrity; search_put's length too.
        for wr in all(row(&ids[0], 4, &sha(b"other"))).into_iter().take(3) {
            assert_eq!(send(m, db, e, &[wr], (1, 1)), refused(m, 0, "integrity"));
        }
        let long = Write::Search(row(&ids[0], 5, &sha(b"body")), d.search.clone().unwrap());
        assert_eq!(send(m, db, e, &[long], (1, 1)), refused(m, 0, "integrity"));
        // Three fields: Integrity.
        let three = d.fields.clone().unwrap()[..3].to_vec();
        let short = Write::Summary(good.clone(), three);
        assert_eq!(send(m, db, e, &[short], (1, 1)), refused(m, 0, "integrity"));
        // A blob retired since the snapshot: stale; search_drop deletes
        // nothing and commits, as PostgreSQL's DELETE did.
        let gone = row(&bid(0x10, 9, 1), 4, &sha(b"body"));
        let gone_writes = all(gone.clone());
        for wr in &gone_writes[..3] {
            let end = send(m, db, e, std::slice::from_ref(wr), (1, 1));
            assert_eq!(end, refused(m, 0, "stale"));
        }
        assert_eq!(dump(m, e, &a1), before);
        assert_eq!(
            send(m, db, e, &gone_writes[3..], (1, 1)),
            End::Committed(vec![])
        );
        assert_eq!(dump(m, e, &a1), before);
        // A later call's refusal undoes the calls before it: a page's
        // writes for blob 0, then blob 2's replacements and its drop,
        // then the retired blob's summary.
        let mut txn = all(good.clone())[..3].to_vec();
        let d2 = derive(&ids[2], 2, &[]);
        txn.push(Write::Summary(
            row(&ids[2], 4, &sha(b"body")),
            d2.fields.unwrap(),
        ));
        txn.push(Write::Drop(row(&ids[2], 4, &sha(b"body"))));
        txn.push(gone_writes[0].clone());
        assert_eq!(send(m, db, e, &txn, (2, 2)), refused(m, 5, "stale"));
        assert_eq!(dump(m, e, &a1), before);
        // The same without the retired blob commits.
        txn.pop();
        assert_eq!(send(m, db, e, &txn, (2, 2)), End::Committed(vec![]));
        let after = dump(m, e, &a1);
        assert!(after.summaries.contains_key(&ids[0]));
        assert_eq!(after.summaries[&ids[2]].0, 2);
        assert!(!after.search.contains_key(&ids[2]));
        assert!(after.search.contains_key(&ids[0]));
        // Retired after its rows were written: they cascade, and a
        // write naming it is stale.
        ok(m.txn(e, OWNER, &[("s9_retire", vec![by(&a1), by(&ids[0])])]));
        let t = dump(m, e, &a1);
        assert!(!t.summaries.contains_key(&ids[0]) && !t.interps.contains_key(&ids[0]));
        assert!(!t.search.contains_key(&ids[0]));
        let end = send(m, db, e, &all(good)[..1], (3, 3));
        assert_eq!(end, refused(m, 0, "stale"));
    });
}

/// A text of exactly `n` distinct trigrams, from `seed`.
fn wide_text(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out: Vec<u8> = vec![];
    let mut set = std::collections::HashSet::new();
    while set.len() < n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.push(x as u8);
        if let [.., p, q, r] = out[..] {
            set.insert((u32::from(p) << 16) | (u32::from(q) << 8) | u32::from(r));
        }
    }
    out
}

#[test]
fn derived_txns_are_bounded_by_uploads_and_the_frame() {
    // The server's cache: at the harness's 1,024 frames the widest
    // search Txn below aborts with Footprint when sent alone.
    with_world_frames(160, 8192, |m, db, e| {
        let mut w = World::default();
        let a1 = bid(1, 0, 0x11);
        account(m, e, &mut w, &a1, 50);
        let ids: Vec<_> = (0..16).map(|n| bid(0x10, n, 1)).collect();
        blobs(m, db, e, &mut w, &a1, b"body", None, 5, true, &ids);
        let row = |n: usize| -> Row { (a1.clone(), ids[n].clone(), 4, sha(b"body")) };
        // td-db holds 16 uploads at once: a 17th waits for one.
        let held: Vec<_> = (0..16u8).map(|n| upload(db, &[n; 3])).collect();
        let extra = db.begin_upload(3, &td_db::checksum::sha256(b"xyz"), 60_000);
        assert!(format!("{:?}", extra.err()).contains("uploads"));
        drop(held);
        // The largest search Txn: eight bodies, sixteen uploads, each
        // candidate text of 65,536 distinct trigrams, the most a row
        // indexes before overflow.
        let writes: Vec<Write> = (0..8)
            .map(|n| {
                let text = wide_text(n as u64 + 1, 65_536);
                assert_eq!(trigrams(&text).len(), 65_536);
                let f = format!("fields {n}").into_bytes();
                Write::Search(row(n), (f, vec![0xA1; 32], text))
            })
            .collect();
        assert_eq!(send(m, db, e, &writes, (0, 0)), End::Committed(vec![]));
        assert_eq!(dump(m, e, &a1).search.len(), 8);
        // A backfill page of five bodies with every kind: fifteen
        // uploads, one Txn; PostgreSQL's page of sixteen is split.
        let none: &[(u8, &str)] = &[];
        let page: Vec<Write> = (8..16)
            .flat_map(|n| {
                let d = derive(&ids[n], 1, none);
                vec![
                    Write::Summary(row(n), d.fields.unwrap()),
                    Write::Interp(row(n), d.interp.unwrap()),
                    Write::Search(row(n), d.search.unwrap()),
                ]
            })
            .collect();
        let txns = split(&page);
        assert_eq!(txns.iter().map(Vec::len).collect::<Vec<_>>(), [15, 9]);
        for txn in &txns {
            assert_eq!(send(m, db, e, txn, (1, 1)), End::Committed(vec![]));
        }
        // The frame: four summaries of four 16,384-byte fields are 256
        // KiB of values, which PostgreSQL's output bound admits, but not
        // a 256 KiB frame with their calls; three are sent (gap 34).
        let wide: Vec<Write> = (0..4)
            .map(|n| Write::Summary(row(n), (0..4).map(|k| vec![b'a' + k; 16_384]).collect()))
            .collect();
        let rows: Vec<Row> = (0..4).map(row).collect();
        let fields = |r: &Row| Derived {
            fields: wide.iter().find_map(|w| match w {
                Write::Summary(x, f) if x == r => Some(f.clone()),
                _ => None,
            }),
            ..Derived::default()
        };
        let (rep, decided) = derive_loop(&rows, 16, None, true, false, false, &fields);
        assert_eq!((rep.written, rep.done, decided.len()), (4, true, 4));
        let end = send(m, db, e, &wide, (2, 2));
        assert!(
            matches!(&end, End::Other(x) if x.starts_with("NotSent")),
            "{end:?}"
        );
        assert_eq!(send(m, db, e, &wide[..3], (2, 2)), End::Committed(vec![]));
        assert_eq!(send(m, db, e, &wide[3..], (2, 2)), End::Committed(vec![]));
        let t = dump(m, e, &a1);
        assert_eq!(t.summaries[&ids[3]].3[3], vec![b'd'; 16_384]);
    });
}

// ---- the relay's idle check ----------------------------------------------------

/// One submission of the idle world: id, route, destination, completed,
/// notification, and whether an attempt of it is active.
type IdleSub = (Vec<u8>, &'static str, Vec<u8>, bool, u8, bool);

/// idle_query's `SELECT EXISTS(open on the route) OR EXISTS(completed
/// and pending its notice) OR EXISTS(an active attempt on the route)`.
fn idle_model(subs: &[IdleSub], route: &str, dest: &[u8]) -> bool {
    let open = subs.iter().any(|s| s.1 == route && s.2 == dest && !s.3);
    let notice = subs.iter().any(|s| s.3 && s.4 == 1);
    let active = subs.iter().any(|s| s.1 == route && s.2 == dest && s.5);
    open || notice || active
}

/// The port: the three reads in one snapshot, td-mta's OR, and the
/// cuts route_open_submission's pages took.
fn idle_port(m: &mut Mta<'_>, e: &Eng<'_>, acct: &[u8], route: &str, dest: &[u8]) -> (bool, usize) {
    let (open, cuts) = pages(
        m,
        e,
        RELAY,
        "route_open_submission",
        &[by(acct), s(route), by(dest)],
    );
    let (notice, _) = pages(m, e, RELAY, "notice_candidates", &[by(acct), by(&[0; 16])]);
    // The route's active attempt under any destination; td-mta keeps
    // idle_query's `AND destination=$3` by comparing the row's.
    let active = m
        .query(e, RELAY, "route_active_attempt", &[by(acct), s(route)])
        .iter()
        .any(|r| r.get(2) == Some(&V::By(dest.to_vec())));
    (!open.is_empty() || !notice.is_empty() || active, cuts)
}

#[test]
fn the_relay_s_idle_check_is_postgres_s() {
    with_world(96, |m, db, e| {
        let mut w = World::default();
        let a1 = bid(1, 0, 0x11);
        account(m, e, &mut w, &a1, 50);
        let body = bid(0x70, 0, 7);
        blobs(
            m,
            db,
            e,
            &mut w,
            &a1,
            b"queued",
            None,
            5,
            false,
            std::slice::from_ref(&body),
        );
        // s2_attempts' destination.
        let d = vec![0xD0u8; 32];
        let dx = vec![0xD1u8; 32];
        let mut subs: Vec<IdleSub> = vec![];
        let submit = |m: &mut Mta<'_>,
                      e: &mut Eng<'_>,
                      subs: &mut Vec<IdleSub>,
                      ids: &[Vec<u8>],
                      route: &'static str,
                      dest: &[u8],
                      completed: bool| {
            for chunk in ids.chunks(1024) {
                let call = (
                    "s2_submissions",
                    vec![
                        by(&a1),
                        by(&body),
                        t(10),
                        t(20),
                        if completed { t(15) } else { null() },
                        s(route),
                        by(dest),
                        arr(chunk),
                    ],
                );
                ok(m.txn(e, OWNER, &[call]));
            }
            for x in ids {
                subs.push((x.clone(), route, dest.to_vec(), completed, 0, false));
            }
        };
        // 4,200 completed submissions on the route, ahead of the rest.
        let done: Vec<_> = (0..4200).map(|n| bid(0x10, n, 1)).collect();
        submit(m, e, &mut subs, &done, "smtp", &d, true);
        // Open ones on another route and another destination.
        submit(m, e, &mut subs, &[bid(0x20, 0, 2)], "other", &d, false);
        submit(m, e, &mut subs, &[bid(0x20, 1, 2)], "smtp", &dx, false);
        let check = |m: &mut Mta<'_>, e: &Eng<'_>, subs: &[IdleSub], want: [bool; 3]| {
            for (i, (route, dest)) in [("smtp", &d), ("other", &d), ("smtp", &dx)]
                .iter()
                .enumerate()
            {
                let model = idle_model(subs, route, dest);
                let (got, cuts) = idle_port(m, e, &a1, route, dest);
                assert_eq!((got, model), (want[i], want[i]), "{route} {dest:02x?}");
                if *route == "smtp" && **dest == d && !got {
                    assert!(
                        cuts > 0,
                        "the route's 4,200 completed submissions cut a page"
                    );
                }
            }
        };
        check(m, e, &subs, [false, true, true]);
        // An open submission on the route behind the completed ones.
        let open = bid(0x30, 0, 3);
        submit(
            m,
            e,
            &mut subs,
            std::slice::from_ref(&open),
            "smtp",
            &d,
            false,
        );
        check(m, e, &subs, [true, true, true]);
        // Completed instead, then pending its notice: every route busy.
        ok(m.txn(e, OWNER, &[("s9_complete", vec![by(&a1), by(&open), u(0)])]));
        let last = subs.len() - 1;
        subs[last].3 = true;
        check(m, e, &subs, [false, true, true]);
        ok(m.txn(e, OWNER, &[("s9_complete", vec![by(&a1), by(&open), u(1)])]));
        subs[last].4 = 1;
        check(m, e, &subs, [true, true, true]);
        ok(m.txn(e, OWNER, &[("s9_complete", vec![by(&a1), by(&open), u(0)])]));
        subs[last].4 = 0;
        // An active attempt of a completed submission on the route.
        let attempt = (
            "s2_attempts",
            vec![
                by(&a1),
                by(&done[7]),
                s("smtp"),
                a(V::B(true)),
                arr(&[bid(0x40, 0, 4)]),
            ],
        );
        ok(m.txn(e, OWNER, &[attempt]));
        subs[7].5 = true;
        check(m, e, &subs, [true, true, true]);
        // The attempt is under d: the route under dx, its one open
        // submission completed, is idle.
        let lone = bid(0x20, 1, 2);
        ok(m.txn(e, OWNER, &[("s9_complete", vec![by(&a1), by(&lone), u(0)])]));
        if let Some(x) = subs.iter_mut().find(|x| x.0 == lone) {
            x.3 = true;
        }
        check(m, e, &subs, [true, true, false]);
    });
}

// ---- the sweep's closures: Junk's free name, a destroy's shared blobs ----

/// One folder: id, parent, name.
type Folder = (Vec<u8>, Option<Vec<u8>>, String);

/// junk::destination's choice over an account's folders: none at
/// MAX_MAILBOXES (256), else the first of `Junk`, `Junk (2)` ..
/// `Junk (256)` no top-level folder names.
fn junk_name<'a>(folders: impl Iterator<Item = (bool, &'a str)> + Clone) -> Option<String> {
    if folders.clone().take(256).count() >= 256 {
        return None;
    }
    (1..=256u32)
        .map(|n| match n {
            1 => "Junk".to_string(),
            _ => format!("Junk ({n})"),
        })
        .find(|name| !folders.clone().any(|(top, f)| top && f == name))
}

fn junk_model(folders: &[Folder]) -> Option<String> {
    junk_name(folders.iter().map(|f| (f.1.is_none(), f.2.as_str())))
}

/// The port: receive_mailbox_names as `role`, its rows the model's
/// folders in id order, and td-mta's choice over them.
fn junk_port(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    role: &str,
    acct: &[u8],
    folders: &[Folder],
) -> Option<String> {
    let rows = m.query(e, role, "receive_mailbox_names", &[by(acct)]);
    let mut want: Vec<Vec<V>> = folders
        .iter()
        .map(|(id, parent, name)| {
            vec![
                V::By(id.clone()),
                V::S(name.clone()),
                parent.clone().map_or(V::N, V::By),
                V::U(3),
            ]
        })
        .collect();
    want.sort_by(|x, y| x[0].by().cmp(y[0].by()));
    assert_eq!(rows, want, "{role}");
    junk_name(rows.iter().map(|r| {
        let V::S(name) = &r[1] else {
            panic!("a name not text");
        };
        (r[2] == V::N, name.as_str())
    }))
}

#[test]
fn a_free_junk_name_is_postgres_s() {
    with_world(64, |m, _, e| {
        let mut w = World::default();
        let j1 = bid(1, 0, 0x11);
        let j2 = bid(2, 0, 0x22);
        account(m, e, &mut w, &j1, 50);
        account(m, e, &mut w, &j2, 50);
        let mut f1: Vec<Folder> = vec![];
        let mut f2: Vec<Folder> = vec![];
        let add = |m: &mut Mta<'_>,
                   e: &mut Eng<'_>,
                   acct: &[u8],
                   folders: &mut Vec<Folder>,
                   new: &[(&str, Option<usize>)]| {
            let mut calls = vec![];
            for (name, parent) in new {
                let id = bid(0x60, folders.len() as u16, acct[0]);
                let parent = parent.map(|i| folders[i].0.clone());
                let p = parent.as_deref().map_or(null(), by);
                calls.push(("s9_mailbox", vec![by(acct), by(&id), s(name), p]));
                folders.push((id, parent, name.to_string()));
            }
            ok(m.txn(e, OWNER, &calls));
        };
        let check =
            |m: &mut Mta<'_>, e: &Eng<'_>, acct: &[u8], folders: &[Folder], want: Option<&str>| {
                let model = junk_model(folders);
                assert_eq!(model.as_deref(), want);
                for role in ["receive", FRONTEND, OWNER] {
                    assert_eq!(junk_port(m, e, role, acct, folders), model, "{role}");
                }
            };
        // No folder at all: the first name.
        check(m, e, &j1, &f1, Some("Junk"));
        // A child named Junk, and top-level names that are not Junk's
        // bytes, leave it free.
        add(
            m,
            e,
            &j1,
            &mut f1,
            &[
                ("Inbox", None),
                ("Junk", Some(0)),
                ("junk", None),
                ("Junk ", None),
            ],
        );
        check(m, e, &j1, &f1, Some("Junk"));
        // Taken at the top: the next; a gap is the first free one.
        add(m, e, &j1, &mut f1, &[("Junk", None)]);
        check(m, e, &j1, &f1, Some("Junk (2)"));
        add(
            m,
            e,
            &j1,
            &mut f1,
            &[
                ("Junk (2)", None),
                ("Junk (4)", None),
                ("Junk (3)", Some(0)),
            ],
        );
        check(m, e, &j1, &f1, Some("Junk (3)"));
        // 255 folders taking every name but the last: `Junk (256)`, the
        // other account's names not counted.
        let names: Vec<String> = (1..=255u32)
            .map(|n| match n {
                1 => "Junk".to_string(),
                _ => format!("Junk ({n})"),
            })
            .collect();
        let new: Vec<(&str, Option<usize>)> = names.iter().map(|n| (n.as_str(), None)).collect();
        add(m, e, &j2, &mut f2, &new);
        check(m, e, &j2, &f2, Some("Junk (256)"));
        check(m, e, &j1, &f1, Some("Junk (3)"));
        // The 256th folder fills the account: none, the Inbox takes it.
        add(m, e, &j2, &mut f2, &[("Spam", Some(0))]);
        check(m, e, &j2, &f2, None);
    });
}

/// One email: account, blob, changed.
type Named = (Vec<u8>, Vec<u8>, u64);

/// apply_ids's check, as the port reads it: the first blob of `set`, in
/// emails_blob's order, that an email of `acct` changed past `old`
/// names; none passes.
fn shared_model(emails: &[Named], acct: &[u8], set: &[Vec<u8>], old: u64) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = set
        .iter()
        .filter(|b| {
            emails
                .iter()
                .any(|(a, x, c)| a == acct && x == *b && *c > old)
        })
        .cloned()
        .collect();
    out.sort();
    out.truncate(1);
    out
}

#[test]
fn a_destroy_s_shared_blobs_are_postgres_s() {
    with_world(96, |m, db, e| {
        let mut w = World::default();
        let a1 = bid(1, 0, 0x11);
        let a2 = bid(2, 0, 0x22);
        account(m, e, &mut w, &a1, 50);
        account(m, e, &mut w, &a2, 50);
        let shared = bid(0x10, 0, 1);
        let second = bid(0x10, 1, 1);
        let outside = bid(0x10, 2, 1);
        let ids = [shared.clone(), second.clone(), outside.clone()];
        blobs(m, db, e, &mut w, &a1, b"body", None, 5, false, &ids);
        blobs(
            m,
            db,
            e,
            &mut w,
            &a2,
            b"body",
            None,
            5,
            false,
            std::slice::from_ref(&shared),
        );
        let mut emails: Vec<Named> = vec![];
        let seed = |m: &mut Mta<'_>,
                    e: &mut Eng<'_>,
                    emails: &mut Vec<Named>,
                    acct: &[u8],
                    blob: &[u8],
                    changed: u64,
                    ids: &[Vec<u8>]| {
            for chunk in ids.chunks(1024) {
                let call = (
                    "s9_emails",
                    vec![by(acct), by(blob), u(changed), arr(chunk)],
                );
                ok(m.txn(e, OWNER, &[call]));
            }
            for _ in ids {
                emails.push((acct.to_vec(), blob.to_vec(), changed));
            }
        };
        let check = |m: &mut Mta<'_>,
                     e: &Eng<'_>,
                     emails: &[Named],
                     set: &[Vec<u8>],
                     old: u64,
                     want: &[Vec<u8>]| {
            let model = shared_model(emails, &a1, set, old);
            assert_eq!(model, want);
            let mut cut = 0;
            for role in [FRONTEND, OWNER] {
                let args = [by(&a1), arr(set), u(old)];
                let (rows, cuts) = pages(m, e, role, "destroy_blob_emails", &args);
                let got: Vec<Vec<u8>> = rows.iter().map(|r| r[0].by().to_vec()).collect();
                assert_eq!(got, model, "{role}");
                cut += cuts;
            }
            cut
        };
        // A full batch of 256 bodies, one email each (s9_named's, at 1):
        // 256 entries and their rows and 256 ends, one page.
        let batch: Vec<_> = (0..256).map(|n| bid(0x30, n, 1)).collect();
        blobs(m, db, e, &mut w, &a1, b"one", None, 5, true, &batch);
        for x in &batch {
            emails.push((a1.clone(), x.clone(), 1));
        }
        let cuts = check(m, e, &emails, &batch, 50, &[]);
        assert_eq!(cuts, 0, "a healthy batch of 256 is one page");
        // 4,200 emails share one body at or before the old sequence
        // (50), the last of them at it; one names the second body.
        let many: Vec<_> = (0..4200).map(|n| bid(0x20, n, 1)).collect();
        seed(m, e, &mut emails, &a1, &shared, 49, &many[..4199]);
        seed(m, e, &mut emails, &a1, &shared, 50, &many[4199..]);
        seed(m, e, &mut emails, &a1, &second, 50, &[bid(0x21, 0, 1)]);
        let both = [shared.clone(), second.clone()];
        let cuts = check(m, e, &emails, &both, 50, &[]);
        assert!(cuts > 0, "4,200 emails cut the walk, resumed by token");
        // An email past the sequence behind the 4,200, then one naming
        // a body outside the set, and another account's on the same id.
        seed(m, e, &mut emails, &a1, &shared, 51, &[vec![0xFF; 16]]);
        seed(m, e, &mut emails, &a1, &outside, 51, &[bid(0x22, 0, 1)]);
        seed(m, e, &mut emails, &a2, &shared, 99, &[bid(0x23, 0, 2)]);
        let cuts = check(m, e, &emails, &both, 50, std::slice::from_ref(&shared));
        assert!(cuts > 0, "the email past it is found behind a cut");
        check(m, e, &emails, std::slice::from_ref(&second), 50, &[]);
        let pair = [second.clone(), outside.clone()];
        check(m, e, &emails, &pair, 50, std::slice::from_ref(&outside));
        // At the email's own sequence it is not past it.
        check(m, e, &emails, &ids, 51, &[]);
        seed(m, e, &mut emails, &a1, &second, 52, &[bid(0x21, 1, 1)]);
        check(m, e, &emails, &ids, 51, std::slice::from_ref(&second));
        // Two offenders: the first in key order, alone.
        check(m, e, &emails, &ids, 50, std::slice::from_ref(&shared));
        // The batch with an offender at its last probe.
        let mut late = batch[..255].to_vec();
        late.push(vec![0xEE; 16]);
        blobs(m, db, e, &mut w, &a1, b"late", None, 5, false, &late[255..]);
        seed(m, e, &mut emails, &a1, &late[255], 51, &[bid(0x24, 0, 1)]);
        let cuts = check(m, e, &emails, &late, 50, &late[255..]);
        assert_eq!(cuts, 0, "found within the page");
    });
}
