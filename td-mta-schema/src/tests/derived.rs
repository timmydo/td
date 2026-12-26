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
        insert emails (account, id, blob_id, thread_id, received_at, changed)
            values ($account, x, x, x'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 1, 1);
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
    let end = through.map(<[u8]>::to_vec).or_else(|| w.last());
    let Some(end) = end else {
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

// ---- a body audit -------------------------------------------------------------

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

// ---- search preparation's write ------------------------------------------------

/// What search_put stores of one body beside its manifest: the fields,
/// their digest and the candidate text.
#[derive(Clone)]
struct Put {
    account: Vec<u8>,
    blob: Vec<u8>,
    length: u64,
    digest: Vec<u8>,
    fields: Vec<u8>,
    text: Vec<u8>,
    incomplete: bool,
}

fn put(account: &[u8], blob: &[u8], body: &[u8], text: &str) -> Put {
    Put {
        account: account.to_vec(),
        blob: blob.to_vec(),
        length: body.len() as u64,
        digest: sha(body),
        fields: format!("fields of {text}").into_bytes(),
        text: text.as_bytes().to_vec(),
        incomplete: false,
    }
}

/// Send `puts` as one Txn with their uploads, the candidate texts'
/// trigram sets extracted as a connection's upload would.
fn send(m: &mut Mta<'_>, db: &SDb<'_>, e: &mut Eng<'_>, puts: &[Put], epoch: u8) -> End {
    let bodies: Vec<(&[u8], bool)> = puts
        .iter()
        .flat_map(|p| [(p.fields.as_slice(), false), (p.text.as_slice(), true)])
        .collect();
    let sets: Vec<Vec<u32>> = bodies.iter().map(|(b, _)| trigrams(b)).collect();
    let tickets: Vec<_> = bodies.iter().map(|(b, _)| upload(db, b)).collect();
    let ups: Vec<Upload<'_>> = tickets
        .iter()
        .zip(&bodies)
        .zip(&sets)
        .map(|((ticket, (_, text)), set)| Upload {
            add: ticket.add(),
            trigrams: text.then_some(set.as_slice()),
        })
        .collect();
    let calls: Vec<Call> = puts
        .iter()
        .map(|p| {
            let args = vec![
                a(id(epoch)),
                by(&p.account),
                by(&p.blob),
                u(SV),
                u(p.length),
                by(&p.digest),
                blob(&p.fields),
                by(&sha(&p.fields)),
                blob(&p.text),
                a(V::B(p.incomplete)),
            ];
            ("search_put", args)
        })
        .collect();
    m.txn_op(e, OWNER, [0; 16], &calls, &ups)
}

/// A search row: body, version, fields, text, and whether it is incomplete.
type Row = (Vec<u8>, u64, Vec<u8>, Vec<u8>, bool);
/// An account's search rows.
fn dump(m: &mut Mta<'_>, e: &Eng<'_>, acct: &[u8]) -> Vec<Row> {
    m.query(e, OWNER, "d9_search", &[by(acct)])
        .iter()
        .map(|r| {
            (
                r[0].by().to_vec(),
                r[1].u(),
                read_blob(e, &r[4]),
                read_blob(e, &r[6]),
                r[7] == V::B(true),
            )
        })
        .collect()
}

/// The search candidates of `term`.
fn candidates(m: &mut Mta<'_>, e: &Eng<'_>, acct: &[u8], term: &str) -> Vec<Vec<u8>> {
    let args = [by(acct), u(SV), s(term)];
    let (rows, _) = pages(m, e, OWNER, "search_candidate_blobs", &args);
    let mut v: Vec<Vec<u8>> = rows.iter().map(|r| r[0].by().to_vec()).collect();
    v.sort();
    v
}

#[test]
fn a_prepared_body_is_found_by_its_newest_text() {
    with_world(96, |m, db, e| {
        let mut w = World::default();
        let a1 = bid(1, 0, 0x11);
        account(m, e, &mut w, &a1, 50);
        let ids: Vec<_> = (0..2).map(|n| bid(0x10, n, 1)).collect();
        blobs(m, db, e, &mut w, &a1, b"one", None, 5, true, &ids);
        let first = [
            put(&a1, &ids[0], b"one", "an early needle"),
            put(&a1, &ids[1], b"one", "an early thread"),
        ];
        assert_eq!(send(m, db, e, &first, EPOCH), End::Committed(vec![]));
        assert_eq!(candidates(m, e, &a1, "early needle"), [ids[0].clone()]);
        // A new text replaces the row and what finds it, before the
        // postings are merged and after.
        let mut second = [put(&a1, &ids[0], b"one", "a later needle")];
        second[0].incomplete = true;
        assert_eq!(send(m, db, e, &second, EPOCH), End::Committed(vec![]));
        for merged in [false, true] {
            if merged {
                m.merge_trigrams(e);
            }
            assert_eq!(candidates(m, e, &a1, "later needle"), [ids[0].clone()]);
            assert!(candidates(m, e, &a1, "early needle").is_empty());
            assert_eq!(candidates(m, e, &a1, "early thread"), [ids[1].clone()]);
        }
        let row = |p: &Put| {
            (
                p.blob.clone(),
                SV,
                p.fields.clone(),
                p.text.clone(),
                p.incomplete,
            )
        };
        assert_eq!(dump(m, e, &a1), [row(&second[0]), row(&first[1])]);
    });
}

#[test]
fn a_search_row_s_guards_refuse_and_apply_nothing() {
    with_world(64, |m, db, e| {
        let mut w = World::default();
        let a1 = bid(1, 0, 0x11);
        account(m, e, &mut w, &a1, 50);
        let ids: Vec<_> = (0..2).map(|n| bid(0x10, n, 1)).collect();
        blobs(m, db, e, &mut w, &a1, b"body", None, 5, true, &ids);
        let refused = |m: &Mta<'_>, call: u16, code: &str| End::Refused(call, m.code(code));
        let good = put(&a1, &ids[0], b"body", "some text");
        assert_eq!(
            send(m, db, e, std::slice::from_ref(&good), EPOCH),
            End::Committed(vec![])
        );
        let before = dump(m, e, &a1);
        let newer = put(&a1, &ids[0], b"body", "other text");
        // Another store, digest or length, and a body retired since the
        // page was read.
        assert_eq!(
            send(m, db, e, std::slice::from_ref(&newer), OTHER_EPOCH),
            refused(m, 0, "epoch")
        );
        let digest = put(&a1, &ids[0], b"ydob", "other text");
        let length = Put {
            length: 5,
            ..newer.clone()
        };
        let gone = put(&a1, &bid(0x10, 9, 1), b"body", "other text");
        for (bad, code) in [
            (&digest, "integrity"),
            (&length, "integrity"),
            (&gone, "stale"),
        ] {
            // Alone, and after two puts that it undoes.
            let one = send(m, db, e, std::slice::from_ref(bad), EPOCH);
            assert_eq!(one, refused(m, 0, code));
            let second = put(&a1, &ids[1], b"body", "second text");
            let txn = [newer.clone(), second, bad.clone()];
            assert_eq!(send(m, db, e, &txn, EPOCH), refused(m, 2, code));
            assert_eq!(dump(m, e, &a1), before);
        }
        // The row goes with its body, and a late put is stale.
        ok(m.txn(e, OWNER, &[("s9_retire", vec![by(&a1), by(&ids[0])])]));
        assert!(dump(m, e, &a1).is_empty());
        assert_eq!(send(m, db, e, &[newer], EPOCH), refused(m, 0, "stale"));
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
fn the_widest_search_txn_commits() {
    // The server's cache: at the harness's 1,024 frames this Txn aborts
    // with Footprint when sent alone.
    with_world_frames(160, 8192, |m, db, e| {
        let mut w = World::default();
        let a1 = bid(1, 0, 0x11);
        account(m, e, &mut w, &a1, 50);
        let ids: Vec<_> = (0..8).map(|n| bid(0x10, n, 1)).collect();
        blobs(m, db, e, &mut w, &a1, b"body", None, 5, true, &ids);
        // td-db holds 16 uploads at once: a 17th waits for one.
        let held: Vec<_> = (0..16u8).map(|n| upload(db, &[n; 3])).collect();
        let extra = db.begin_upload(3, &td_db::checksum::sha256(b"xyz"), 60_000);
        assert!(format!("{:?}", extra.err()).contains("uploads"));
        drop(held);
        // Eight bodies, sixteen uploads, each candidate text of 65,536
        // distinct trigrams, the most a row indexes before overflow.
        let puts: Vec<Put> = ids
            .iter()
            .zip(1..)
            .map(|(x, n)| {
                let text = wide_text(n, 65_536);
                assert_eq!(trigrams(&text).len(), 65_536);
                Put {
                    text,
                    ..put(&a1, x, b"body", &format!("body {n}"))
                }
            })
            .collect();
        assert_eq!(send(m, db, e, &puts, EPOCH), End::Committed(vec![]));
        assert_eq!(dump(m, e, &a1).len(), 8);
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
                for role in ["receive", OWNER] {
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
