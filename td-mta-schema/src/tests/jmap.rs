//! Landing 4c's statements run in td-db's executor: Email/get's
//! metadata, bodies, values and derived rows, Thread/get,
//! EmailSubmission/get and /query, calculateTotal and the metadata
//! audit, then folder creation, draft creation and filing. Each test
//! drives a statement as td-mta's port would (a snapshot read, td-mta's
//! decision over it, one guarded Txn) and holds its rows and outcomes to
//! a model of the PostgreSQL it replaces, written from that SQL, at
//! boundary inputs.

use super::exec::*;
use super::hard::SEED2;
use super::statements::{
    a, bytes, fixture, null, ok, s, successor, t, u, ACCOUNT, ARCHIVE, DEVICE, DRAFTS, EMPTY,
    FRONTEND, INBOX, OWNER, SEED, VERSION,
};
use std::collections::BTreeMap;
use td_db_server::exec::Upload;

/// Seeding and inspection statements of these tests, beside `SEED` and
/// `SEED2`.
const SEED4: &str = "
command s4_blob(account bytes(16), id bytes(16), length u64, digest bytes(32),
                created time, changed u64, body blob) for owner {
    insert blob_ids (account, id) values ($account, $id);
    insert blobs (account, id, length, digest, created_at, changed, body)
        values ($account, $id, $length, $digest, $created, $changed, $body);
}
command s4_blobs(account bytes(16), body blob, ids [bytes(16); 1024])
        for owner {
    for x in $ids {
        insert blob_ids (account, id) values ($account, x);
        insert blobs (account, id, length, digest, created_at, changed, body)
            values ($account, x, 4,
                x'5555555555555555555555555555555555555555555555555555555555555555',
                0, 1, $body);
    }
}
command s4_mailboxes(account bytes(16), ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert mailboxes (account, id, name, parent_id, role, sort_order,
                subscribed, changed)
            values ($account, x, 'box', null, null, 0, true, 1);
    }
}
-- The membership seeds keep the mailbox counts as statements.tdb's
-- statements do.
command s4_memberships(account bytes(16), email bytes(16), changed u64,
                       mailboxes [bytes(16); 1024]) for owner {
    for x in $mailboxes {
        insert memberships (account, email_id, mailbox_id, changed)
            values ($account, $email, x, $changed);
        let mail = select thread_id,
                not exists(select keyword from keywords as s
                    where s.account = $account and s.email_id = $email
                        and s.keyword = '$seen')
                and not exists(select keyword from keywords as d
                    where d.account = $account and d.email_id = $email
                        and d.keyword = '$draft') as unread
            from emails where account = $account and id = $email;
        let joined = insert mailbox_threads (account, mailbox_id, thread_id,
                total, unread)
            values ($account, x, mail.thread_id, 1,
                case when mail.unread then 1 else 0 end)
            on conflict update set total = total + 1,
                unread = unread + case when mail.unread then 1 else 0 end
            returning total, unread;
        insert mailbox_counts (account, mailbox_id, total, unread, threads,
                unread_threads)
            values ($account, x, 1, case when mail.unread then 1 else 0 end,
                case when joined.total = 1 then 1 else 0 end,
                case when mail.unread and joined.unread = 1 then 1 else 0 end)
            on conflict update set total = total + 1,
                unread = unread + case when mail.unread then 1 else 0 end,
                threads = threads + case when joined.total = 1 then 1 else 0 end,
                unread_threads = unread_threads
                    + case when mail.unread and joined.unread = 1 then 1
                        else 0 end;
    }
}
command s4_members(account bytes(16), mailbox bytes(16),
                   emails [bytes(16); 1024]) for owner {
    for x in $emails {
        insert memberships (account, email_id, mailbox_id, changed)
            values ($account, x, $mailbox, 1);
        let mail = select thread_id,
                not exists(select keyword from keywords as s
                    where s.account = $account and s.email_id = x
                        and s.keyword = '$seen')
                and not exists(select keyword from keywords as d
                    where d.account = $account and d.email_id = x
                        and d.keyword = '$draft') as unread
            from emails where account = $account and id = x;
        let joined = insert mailbox_threads (account, mailbox_id, thread_id,
                total, unread)
            values ($account, $mailbox, mail.thread_id, 1,
                case when mail.unread then 1 else 0 end)
            on conflict update set total = total + 1,
                unread = unread + case when mail.unread then 1 else 0 end
            returning total, unread;
        insert mailbox_counts (account, mailbox_id, total, unread, threads,
                unread_threads)
            values ($account, $mailbox, 1, case when mail.unread then 1 else 0 end,
                case when joined.total = 1 then 1 else 0 end,
                case when mail.unread and joined.unread = 1 then 1 else 0 end)
            on conflict update set total = total + 1,
                unread = unread + case when mail.unread then 1 else 0 end,
                threads = threads + case when joined.total = 1 then 1 else 0 end,
                unread_threads = unread_threads
                    + case when mail.unread and joined.unread = 1 then 1
                        else 0 end;
    }
}
command s4_auth(account bytes(16), email bytes(16), full bool) for owner {
    insert email_authentication (account, email_id, spf_result, spf_domain,
            spf_helo, dkim_complete, dmarc_result, dmarc_author,
            dmarc_policy_domain, dmarc_policy, dmarc_strict_spf,
            dmarc_strict_dkim, dmarc_aligned)
        values ($account, $email,
            case when $full then 'pass' else 'none' end,
            case when $full then 'example.org' else null end,
            not $full, $full,
            case when $full then 'pass' else 'none' end,
            case when $full then 'author.example' else null end,
            case when $full then 'example.org' else null end,
            case when $full then 'reject' else null end,
            case when $full then true else null end,
            case when $full then false else null end,
            case when $full then 'dkim' else null end);
}
command s4_signatures(account bytes(16), email bytes(16),
                      results [text(9); 4]) for owner {
    for r, n in $results {
        insert email_dkim_signatures (account, email_id, ordinal, result,
                algorithm, domain, selector, key_bits)
            values ($account, $email, n, r,
                case when n = 0 then null else 'ed25519-sha256' end,
                'example.org', 's1', case when n = 1 then null else 256 end);
    }
}
command s4_summary(account bytes(16), blob bytes(16), version u32,
                   length u32, fields [bytes(..16384); 4]) for owner {
    insert blob_summaries (account, blob_id, version, body_length,
            body_digest)
        values ($account, $blob, $version, $length,
            x'5555555555555555555555555555555555555555555555555555555555555555');
    for f, n in $fields {
        insert blob_summary_fields (account, blob_id, ordinal, field)
            values ($account, $blob, n, f);
    }
}
command s4_interpretation(account bytes(16), blob bytes(16), version u32,
                          part blob) for owner {
    insert blob_interpretations (account, blob_id, version, body_length,
            body_digest, header_bytes, part_table, chunk_hashes,
            manifest_digest)
        values ($account, $blob, $version, 4,
            x'5555555555555555555555555555555555555555555555555555555555555555',
            7, $part, x'0102',
            x'7777777777777777777777777777777777777777777777777777777777777777');
}
command s4_leases(account bytes(16), device bytes(16), expires time,
                  ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert leases (account, blob_id, device_id, expires_at, uses, changed)
            values ($account, x, $device, $expires, 3, 6);
    }
}
command s4_submissions(account bytes(16), identity bytes(16), blob bytes(16),
                       send time, ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert submissions (account, id, email_id, thread_id, identity_id,
                transmitted_blob_id, reverse_path, send_at, expires_at,
                recipient_count, notification, changed)
            values ($account, x, x, x, $identity, $blob, 'me@example.org',
                $send, $send, 1, 0, 4);
    }
}
command s4_threads(account bytes(16), changed u64, ids [bytes(16); 1024])
        for owner {
    for x in $ids {
        insert threads (account, id, changed) values ($account, x, $changed);
    }
}
command s4_smtp_email(account bytes(16), id bytes(16), blob bytes(16),
                      thread bytes(16), count u32) for owner {
    insert threads (account, id, changed) values ($account, $thread, 3)
        on conflict ignore;
    insert emails (account, id, blob_id, thread_id, received_at, origin,
            peer_family, peer_octets, gateway, tls, ehlo, reverse_path,
            receipt_count, changed)
        values ($account, $id, $blob, $thread, 9, 1, 4, x'7f000001', null, 1,
            'mx.example', 'a@example.net', $count, 3);
}
command s4_anchors(account bytes(16), email bytes(16),
                   ids [text(1004); 256]) for owner {
    for x in $ids {
        insert thread_anchors (account, message_id, email_id, changed)
            values ($account, x, $email, 2);
    }
}
command s4_mailbox_receipts(account bytes(16), at time, ops [bytes(16); 512])
        for owner {
    for op in $ops {
        insert mailbox_create_receipts (account, operation, request_digest,
                old_sequence, new_sequence, results, created_at)
            values ($account, op,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                1, 2, x'', $at);
    }
}
command s4_draft_receipts(account bytes(16), at time, ops [bytes(16); 512])
        for owner {
    for op in $ops {
        insert draft_receipts (account, operation, request_digest, email_id,
                blob_id, thread_id, mailbox_id, length, created_at,
                old_sequence, new_sequence)
            values ($account, op,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                op, op, op, op, 1, $at, 1, 2);
    }
}
query d4_mailbox_receipts(account bytes(16)) for owner {
    select operation, request_digest, old_sequence, new_sequence, results,
        created_at
    from mailbox_create_receipts where account = $account
    order by key limit 2048
}
query d4_draft_receipts(account bytes(16)) for owner {
    select operation, request_digest, email_id, blob_id, thread_id,
        mailbox_id, length, created_at, old_sequence, new_sequence
    from draft_receipts where account = $account order by key limit 2048
}
query d4_submissions(account bytes(16)) for owner {
    select id, email_id, thread_id, identity_id, transmitted_blob_id,
        reverse_path, send_at, expires_at, recipient_count, completed_at,
        notification, notification_email_id, changed
    from submissions where account = $account order by key limit 4096
}
query d4_recipients(account bytes(16)) for owner {
    select submission_id, ordinal, address, state, uncertain, attempt_id,
        attempt_count, last_attempt_at, phase, next_attempt_at, rcpt_reply,
        data_reply, reason, diagnostic, changed
    from recipients where account = $account order by key limit 4096
}
query d4_leases(account bytes(16)) for owner {
    select blob_id, device_id, expires_at, uses, changed from leases
    where account = $account order by key limit 4096
}
query d4_imports(account bytes(16)) for owner {
    select source_instance, source_kind, source_ref, source_account,
        source_object, local_object, historical_blob, source_digest, changed
    from imports where account = $account order by key limit 4096
}
";

/// Queries the tests also run as copies whose `order by key limit` is
/// 8, so that a keyset walk reaches whole pages on a few rows.
const PAGED: &[&str] = &["email_total", "email_total_in"];

/// A copy of query `name` as `name_8`, its `order by key limit` at 8.
fn small(name: &str) -> String {
    let start = format!("query {name}(");
    let at = crate::SCHEMA.find(&start).unwrap();
    let len = crate::SCHEMA[at..].find("\n}\n").unwrap() + 3;
    let text = &crate::SCHEMA[at..at + len];
    let key = "order by key limit ";
    let n = text.rfind(key).unwrap() + key.len();
    let end = n + text[n..].find(|c: char| !c.is_ascii_digit()).unwrap();
    let copy = format!("{}8{}", &text[..n], &text[end..]);
    format!(
        "\n{}",
        copy.replacen(&start, &format!("query {name}_8("), 1)
    )
}

/// The test schema: td-mta's, the seeding statements and the copies.
fn source() -> String {
    let mut src = format!("{}{SEED}{SEED2}{SEED4}", crate::SCHEMA);
    for name in PAGED {
        src.push_str(&small(name));
    }
    src
}

/// Run `f` over a fresh store of `mib` MiB holding 4a's fixture.
fn with_world(mib: u64, f: impl FnOnce(&mut Mta<'_>, &SDb<'_>, &mut Eng<'_>)) {
    with_clock(mib, |m, db, e, _| f(m, db, e));
}

/// A 16-byte id whose last two bytes are `n` after `tag`: consecutive
/// numbers are each other's successors, and `nid(0, 0)` is all zeros.
fn nid(tag: u8, n: u16) -> V {
    let mut v = vec![tag; 16];
    v[14..].copy_from_slice(&n.to_be_bytes());
    V::By(v)
}

fn arr(vs: &[V]) -> A {
    A::Arr(vs.to_vec())
}

fn zeros() -> V {
    V::By(vec![0; 16])
}

/// A body's blob value: its SHA-256, the id td-db stores it under.
fn blob(body: &[u8]) -> V {
    V::Blob(td_db::checksum::sha256(body))
}

fn sha(body: &[u8]) -> V {
    V::By(td_db::checksum::sha256(body).to_vec())
}

/// One owner Txn of `calls` with `bodies` uploaded, which the calls'
/// blob arguments name by [`blob`].
fn with_bodies(
    m: &mut Mta<'_>,
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    bodies: &[&[u8]],
    calls: &[(&str, Vec<A>)],
) -> End {
    let tickets: Vec<_> = bodies.iter().map(|b| upload(db, b)).collect();
    let ups: Vec<Upload<'_>> = tickets
        .iter()
        .map(|tk| Upload {
            add: tk.add(),
            trigrams: None,
        })
        .collect();
    m.txn_op(e, OWNER, [0; 16], calls, &ups)
}

/// The whole of blob `id` as `snapshot.blob` reads it, every chunk
/// verified against its manifest, in reads of at most 256 KiB.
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

/// Every page of one query call, following tokens: the rows, and
/// whether any page was cut.
fn pages(m: &mut Mta<'_>, e: &Eng<'_>, name: &str, args: &[A]) -> (Vec<Vec<V>>, bool) {
    pages_as(m, e, FRONTEND, name, args)
}

/// The same as `role`.
fn pages_as(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    role: &str,
    name: &str,
    args: &[A],
) -> (Vec<Vec<V>>, bool) {
    let (mut out, mut cut) = (vec![], false);
    let mut cont: Option<Vec<u8>> = None;
    loop {
        let (d, rows, next) = m.page(e, role, name, args, cont.as_deref()).unwrap();
        out.extend(rows);
        if !d.partial {
            return (out, cut);
        }
        cut = true;
        cont = Some(next);
    }
}

/// An account of its own at sequence 100, with no mailbox.
fn account(m: &mut Mta<'_>, e: &mut Eng<'_>, n: u8) {
    ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(n)), u(100)])]));
}

/// `ids`' emails of one blob, thread, received_at and changed.
#[allow(clippy::too_many_arguments)]
fn emails(
    m: &mut Mta<'_>,
    e: &mut Eng<'_>,
    acct: u8,
    blob_id: &V,
    thread: &V,
    received: i64,
    changed: u64,
    ids: &[V],
) {
    for chunk in ids.chunks(1024) {
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s2_emails",
                vec![
                    a(id(acct)),
                    a(blob_id.clone()),
                    a(thread.clone()),
                    t(received),
                    u(changed),
                    arr(chunk),
                ],
            )],
        ));
    }
}

/// One blob of account `acct` holding `body`, length 4 and digest 0x55
/// as `s2_blob` stores them.
fn plain_blob(m: &mut Mta<'_>, db: &SDb<'_>, e: &mut Eng<'_>, acct: u8, x: &V, body: &[u8]) {
    ok(with_bodies(
        m,
        db,
        e,
        &[body],
        &[(
            "s2_blob",
            vec![a(id(acct)), a(x.clone()), u(4), a(blob(body)), u(1)],
        )],
    ));
}

// ---- Email/get: metadata and bodies ------------------------------------------

/// One email of the metadata model, with its blob and thread as
/// PostgreSQL's join reads them.
#[derive(Clone)]
struct Meta {
    id: V,
    blob: V,
    thread: V,
    received: i64,
    changed: u64,
    length: u64,
    digest: V,
    created: i64,
    blob_changed: u64,
    thread_changed: u64,
    body: Vec<u8>,
}

/// email_metadata_batch's query over `world` for `ids`: the rows of
/// the account's emails among them, ORDER BY e.id.
fn pg_metadata(world: &[Meta], ids: &[V]) -> Vec<Vec<V>> {
    let mut rows: Vec<&Meta> = world.iter().filter(|x| ids.contains(&x.id)).collect();
    rows.sort_by(|x, y| x.id.cmp(&y.id));
    rows.dedup_by(|x, y| x.id == y.id);
    rows.iter()
        .map(|x| {
            vec![
                x.id.clone(),
                x.blob.clone(),
                x.thread.clone(),
                V::T(x.received),
                V::U(x.changed),
                V::U(x.length),
                x.digest.clone(),
                V::T(x.created),
                V::U(x.blob_changed),
                V::U(x.thread_changed),
            ]
        })
        .collect()
}

#[test]
fn email_metadata_and_bodies_are_postgres_s() {
    with_world(96, |m, db, e| {
        account(m, e, 3);
        account(m, e, 4);
        // Three bodies, one of 300,000 bytes over five 64 KiB chunks.
        let big: Vec<u8> = (0..300_000u32).map(|n| (n * 7 % 251) as u8).collect();
        let bodies: [&[u8]; 3] = [b"alpha", b"bravo body", &big];
        let mut world = vec![];
        for (k, body) in bodies.iter().enumerate() {
            let x = nid(0xB0, k as u16);
            let length = body.len() as u64;
            ok(with_bodies(
                m,
                db,
                e,
                &[body],
                &[(
                    "s4_blob",
                    vec![
                        a(id(3)),
                        a(x.clone()),
                        u(length),
                        a(sha(body)),
                        t(40 + k as i64),
                        u(20 + k as u64),
                        a(blob(body)),
                    ],
                )],
            ));
            // Another account's blob of the same id and body.
            ok(with_bodies(
                m,
                db,
                e,
                &[body],
                &[(
                    "s4_blob",
                    vec![
                        a(id(4)),
                        a(x.clone()),
                        u(length),
                        a(sha(body)),
                        t(0),
                        u(1),
                        a(blob(body)),
                    ],
                )],
            ));
        }
        // 20 emails of account 3 over the three blobs and two threads,
        // each with its own received_at and changed.
        for n in 0..20u16 {
            let k = usize::from(n % 3);
            let thread = nid(0x70, n % 2);
            let x = nid(0xE0, n);
            emails(
                m,
                e,
                3,
                &nid(0xB0, k as u16),
                &thread,
                1000 - i64::from(n),
                30 + u64::from(n),
                std::slice::from_ref(&x),
            );
            world.push(Meta {
                id: x,
                blob: nid(0xB0, k as u16),
                thread,
                received: 1000 - i64::from(n),
                changed: 30 + u64::from(n),
                length: bodies[k].len() as u64,
                digest: sha(bodies[k]),
                created: 40 + k as i64,
                blob_changed: 20 + k as u64,
                thread_changed: 30,
                body: bodies[k].to_vec(),
            });
        }
        // s2_emails' thread insert keeps its first changed.
        for x in world.iter_mut() {
            x.thread_changed = if x.thread == nid(0x70, 0) { 30 } else { 31 };
        }
        // Account 4's emails: one of account 3's ids, and one only it has.
        emails(
            m,
            e,
            4,
            &nid(0xB0, 0),
            &nid(0x70, 9),
            5,
            1,
            &[nid(0xE0, 3), nid(0xE0, 40)],
        );
        let run = |m: &mut Mta<'_>, e: &Eng<'_>, ids: &[V]| {
            m.query(e, FRONTEND, "email_metadata", &[a(id(3)), arr(ids)])
        };
        // 16 ids, all found: the array's and the limit's most.
        let sixteen: Vec<V> = (2..18).map(|n| nid(0xE0, n)).collect();
        let got = run(m, e, &sixteen);
        assert_eq!(got.len(), 16);
        assert_eq!(got, pg_metadata(&world, &sixteen));
        // Found, missing, repeated and another account's only.
        let mixed = vec![
            nid(0xE0, 19),
            nid(0xE0, 40),
            nid(0xE0, 3),
            nid(0xE0, 99),
            nid(0xE0, 0),
            nid(0xE0, 3),
        ];
        assert_eq!(run(m, e, &mixed), pg_metadata(&world, &mixed));
        assert_eq!(run(m, e, &[nid(0xE0, 40)]), vec![] as Vec<Vec<V>>);
        // The body: read by BlobRead, verified chunk by chunk, it is the
        // email's bytes, its length and its SHA-256 the row's.
        for row in run(m, e, &[nid(0xE0, 0), nid(0xE0, 1), nid(0xE0, 2)]) {
            let read = m.query(e, FRONTEND, "blob_read", &[a(id(3)), a(row[1].clone())]);
            let bytes = read_blob(e, &read[0][4]);
            let x = world.iter().find(|x| x.id == row[0]).unwrap();
            assert_eq!(bytes, x.body);
            assert_eq!(V::U(bytes.len() as u64), row[5]);
            assert_eq!(sha(&bytes), row[6]);
        }
        // The audit's body (4b's audit_blobs): the same read.
        let audit = m.all(e, FRONTEND, "audit_blobs", &[a(id(3)), a(zeros())]);
        assert_eq!(audit.len(), 3);
        for (row, body) in audit.iter().zip(bodies) {
            assert_eq!(read_blob(e, &row[5]), body);
            assert_eq!(row[2], sha(body));
        }
    });
}

// ---- a device's read of a blob ------------------------------------------------

/// What observe_blob answers: Missing, or the blob with the lease's
/// expiry when only a lease authorizes it.
#[derive(Debug, PartialEq, Eq)]
enum Observed {
    Missing,
    Found(Option<i64>),
}

/// One blob of the observe model: referenced by an email or a
/// submission, and its lease (device, expiry).
struct Observe {
    id: V,
    by_email: bool,
    by_submission: bool,
    lease: Option<(V, i64)>,
}

/// observe_blob over its query's row: no row is Missing; a referenced
/// blob is found with no expiry; otherwise the lease must be the
/// presenting device's and unexpired at the clock (`expiry <= now` is
/// Missing).
fn pg_observe(world: &[Observe], x: &V, device: &V, now: i64) -> Observed {
    let Some(b) = world.iter().find(|b| &b.id == x) else {
        return Observed::Missing;
    };
    if b.by_email || b.by_submission {
        return Observed::Found(None);
    }
    match &b.lease {
        Some((owner, expires)) if owner == device && *expires > now => {
            Observed::Found(Some(*expires))
        }
        _ => Observed::Missing,
    }
}

/// td-mta's decision over blob_read and blob_lease, the same.
fn tdb_observe(m: &mut Mta<'_>, e: &Eng<'_>, x: &V, device: &V, now: i64) -> Observed {
    let rows = m.query(e, FRONTEND, "blob_read", &[a(id(3)), a(x.clone())]);
    let Some(row) = rows.first() else {
        return Observed::Missing;
    };
    if row[5].b() || row[6].b() {
        return Observed::Found(None);
    }
    let lease = m.query(e, FRONTEND, "blob_lease", &[a(id(3)), a(x.clone())]);
    match lease.first() {
        Some(l) if &l[0] == device && l[1].t() > now => Observed::Found(Some(l[1].t())),
        _ => Observed::Missing,
    }
}

#[test]
fn a_blob_read_decides_as_observe_blob() {
    with_world(48, |m, db, e| {
        account(m, e, 3);
        account(m, e, 4);
        let body: &[u8] = b"leased body";
        let other = id(0x31);
        let dev = id(DEVICE);
        // (number, by email, by submission, lease)
        let spec: Vec<Spec> = vec![
            (1, true, false, None),
            (2, false, true, None),
            (3, false, false, Some((dev.clone(), NOW + 1))),
            (4, false, false, Some((dev.clone(), NOW))),
            (5, false, false, Some((other.clone(), NOW + 1000))),
            (6, true, false, Some((dev.clone(), NOW - 5))),
            (7, false, false, None),
            (8, false, false, Some((dev.clone(), NOW - 1))),
            (9, true, true, Some((other.clone(), NOW + 1))),
        ];
        let mut world = vec![];
        for (n, by_email, by_submission, lease) in spec {
            let x = nid(0xB1, n);
            plain_blob(m, db, e, 3, &x, body);
            if by_email {
                emails(m, e, 3, &x, &nid(0x70, n), 1, 1, &[nid(0xE1, n)]);
            }
            if by_submission {
                ok(m.txn(
                    e,
                    OWNER,
                    &[(
                        "s4_submissions",
                        vec![
                            a(id(3)),
                            a(id(0x99)),
                            a(x.clone()),
                            t(1),
                            arr(&[nid(0x51, n)]),
                        ],
                    )],
                ));
            }
            if let Some((owner, expires)) = &lease {
                ok(m.txn(
                    e,
                    OWNER,
                    &[(
                        "s4_leases",
                        vec![
                            a(id(3)),
                            a(owner.clone()),
                            t(*expires),
                            arr(std::slice::from_ref(&x)),
                        ],
                    )],
                ));
            }
            world.push(Observe {
                id: x,
                by_email,
                by_submission,
                lease,
            });
        }
        // Account 4's blob, referenced, under an id account 3 lacks.
        plain_blob(m, db, e, 4, &nid(0xB1, 20), body);
        emails(m, e, 4, &nid(0xB1, 20), &id(0x70), 1, 1, &[id(0xE9)]);
        let mut asked: Vec<V> = world.iter().map(|b| b.id.clone()).collect();
        asked.extend([nid(0xB1, 20), nid(0xB1, 21)]);
        for device in [&dev, &other] {
            for x in &asked {
                assert_eq!(
                    tdb_observe(m, e, x, device, NOW),
                    pg_observe(&world, x, device, NOW),
                    "{x:?} for {device:?}"
                );
            }
        }
        // Each reference read alone, and the columns.
        for b in &world {
            let row = &m.query(e, FRONTEND, "blob_read", &[a(id(3)), a(b.id.clone())])[0];
            assert_eq!(
                row[..],
                [
                    V::U(4),
                    bytes(0x55, 32),
                    V::T(0),
                    V::U(1),
                    blob(body),
                    V::B(b.by_email),
                    V::B(b.by_submission)
                ]
            );
            let lease = m.query(e, FRONTEND, "blob_lease", &[a(id(3)), a(b.id.clone())]);
            let want: Vec<Vec<V>> = b
                .lease
                .iter()
                .map(|(d, x)| vec![d.clone(), V::T(*x), V::U(3), V::U(6)])
                .collect();
            assert_eq!(lease, want);
        }
    });
}

// ---- derived rows: summaries, search descriptors, interpretations -------------

/// Summary field `k` of blob `n`: distinct bytes, the first of blob 0
/// 3,900 bytes, a row near td-db's 4,000-byte inline limit.
fn field(n: u16, k: u16) -> Vec<u8> {
    if n == 0 && k == 0 {
        return vec![0xF5; 3900];
    }
    format!("field {n} {k}").into_bytes()
}

#[test]
fn derived_rows_are_postgres_s() {
    with_world(64, |m, db, e| {
        account(m, e, 3);
        account(m, e, 4);
        let body: &[u8] = b"derived";
        let blobs: Vec<V> = (0..19).map(|n| nid(0xB2, n)).collect();
        for x in &blobs {
            plain_blob(m, db, e, 3, x, body);
        }
        plain_blob(m, db, e, 4, &blobs[0], body);
        // Summaries: blobs 0 to 15 at version 1, 16 at version 2, 17
        // none, 18 the wide one below at version 9; account 4's blob 0
        // at version 1.
        let summary = |acct: u8, n: u16, version: u64| {
            let fields: Vec<V> = (0..4).map(|k| V::By(field(n, k))).collect();
            (
                "s4_summary",
                vec![a(id(acct)), a(nid(0xB2, n)), u(version), u(4), arr(&fields)],
            )
        };
        let mut calls: Vec<(&str, Vec<A>)> = (0..16).map(|n| summary(3, n, 1)).collect();
        calls.push(summary(3, 16, 2));
        calls.push(summary(4, 0, 1));
        ok(m.txn(e, OWNER, &calls));
        // A field of 16,384 bytes, which the column's bound and
        // PostgreSQL's check admit, is stored in td-db's overflow pages
        // and read back whole; on blob 18, which no query below asks.
        let wide: Vec<V> = (0..4)
            .map(|k| V::By(if k == 0 { vec![0xF6; 16384] } else { vec![1] }))
            .collect();
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s4_summary",
                vec![a(id(3)), a(nid(0xB2, 18)), u(9), u(4), arr(&wide)],
            )],
        ));
        let got = m.query(
            e,
            FRONTEND,
            "summary_rows",
            &[a(id(3)), arr(&[nid(0xB2, 18)]), u(9)],
        );
        let want: Vec<Vec<V>> = (0..4u16)
            .map(|k| {
                vec![
                    nid(0xB2, 18),
                    V::U(4),
                    bytes(0x55, 32),
                    V::U(u64::from(k)),
                    wide[usize::from(k)].clone(),
                ]
            })
            .collect();
        assert_eq!(got, want);
        // PostgreSQL's rows: blob_id, body_length, body_digest and the
        // array, here a row a field, ORDER BY blob_id.
        let pg_summaries = |asked: &[V], version: u64| -> Vec<Vec<V>> {
            let mut ns: Vec<u16> = (0..17u16)
                .filter(|n| asked.contains(&nid(0xB2, *n)))
                .filter(|n| if *n == 16 { version == 2 } else { version == 1 })
                .collect();
            ns.sort_unstable();
            ns.iter()
                .flat_map(|&n| {
                    (0..4u16).map(move |k| {
                        vec![
                            nid(0xB2, n),
                            V::U(4),
                            bytes(0x55, 32),
                            V::U(u64::from(k)),
                            V::By(field(n, k)),
                        ]
                    })
                })
                .collect()
        };
        let sixteen: Vec<V> = blobs[..16].to_vec();
        let mixed = vec![
            blobs[17].clone(),
            blobs[16].clone(),
            blobs[15].clone(),
            nid(0xB2, 40),
            blobs[0].clone(),
        ];
        // 16 blobs one or all at another version: every probe's row and
        // cursor end visited, the limit never reached.
        let off_one: Vec<V> = blobs[1..17].to_vec();
        for (asked, version) in [
            (&sixteen, 1),
            (&off_one, 1),
            (&sixteen, 2),
            (&mixed, 1),
            (&mixed, 2),
            (&mixed, 3),
        ] {
            let got = m.query(
                e,
                FRONTEND,
                "summary_rows",
                &[a(id(3)), arr(asked), u(version)],
            );
            assert_eq!(got, pg_summaries(asked, version), "version {version}");
        }
        // 16 blobs of four fields: 64 rows, both limits at their most.
        assert_eq!(
            m.query(
                e,
                FRONTEND,
                "summary_rows",
                &[a(id(3)), arr(&sixteen), u(1)]
            )
            .len(),
            64
        );

        // Search descriptors: blobs 0 to 15 at version 2, each with a
        // fields blob of its own length, 16 at version 3, 17 none.
        let fields = |n: u16| -> Vec<u8> { vec![n as u8; 100 + 70_000 * usize::from(n % 3)] };
        let bodies: Vec<Vec<u8>> = (0..17).map(fields).collect();
        for n in 0..17u16 {
            let version = if n == 16 { 3 } else { 2 };
            ok(with_bodies(
                m,
                db,
                e,
                &[&bodies[usize::from(n)]],
                &[(
                    "s2_search",
                    vec![
                        a(id(3)),
                        a(nid(0xB2, n)),
                        u(version),
                        u(4),
                        a(bytes(0x55, 32)),
                        a(blob(&bodies[usize::from(n)])),
                        null(),
                        a(V::B(n % 2 == 1)),
                    ],
                )],
            ));
        }
        // PostgreSQL's row: blob_id, body_length, body_digest,
        // octet_length(fields), fields_digest; the port's fields blob
        // read by BlobRead gives the length and the bytes.
        let pg_search = |asked: &[V], version: u64| -> Vec<Vec<V>> {
            (0..17u16)
                .filter(|n| asked.contains(&nid(0xB2, *n)))
                .filter(|n| if *n == 16 { version == 3 } else { version == 2 })
                .map(|n| {
                    vec![
                        nid(0xB2, n),
                        V::U(4),
                        bytes(0x55, 32),
                        V::U(fields(n).len() as u64),
                        bytes(0x66, 32),
                        V::B(n % 2 == 1),
                    ]
                })
                .collect()
        };
        for (asked, version) in [
            (&sixteen, 2),
            (&off_one, 2),
            (&sixteen, 1),
            (&mixed, 2),
            (&mixed, 3),
            (&mixed, 1),
        ] {
            let got = m.query(
                e,
                FRONTEND,
                "search_descriptors",
                &[a(id(3)), arr(asked), u(version)],
            );
            let port: Vec<Vec<V>> = got
                .iter()
                .map(|r| {
                    let bytes = read_blob(e, &r[3]);
                    let n = u16::from_be_bytes([r[0].by()[14], r[0].by()[15]]);
                    assert_eq!(bytes, fields(n));
                    vec![
                        r[0].clone(),
                        r[1].clone(),
                        r[2].clone(),
                        V::U(bytes.len() as u64),
                        r[4].clone(),
                        r[5].clone(),
                    ]
                })
                .collect();
            assert_eq!(port, pg_search(asked, version), "version {version}");
        }

        // Interpretations: blob 0 at version 1, blob 1 at version 2.
        let part: &[u8] = b"the part table";
        ok(with_bodies(
            m,
            db,
            e,
            &[part],
            &[
                (
                    "s4_interpretation",
                    vec![a(id(3)), a(blobs[0].clone()), u(1), a(blob(part))],
                ),
                (
                    "s4_interpretation",
                    vec![a(id(3)), a(blobs[1].clone()), u(2), a(blob(part))],
                ),
            ],
        ));
        for (n, version, found) in [
            (0, 1, true),
            (0, 2, false),
            (1, 2, true),
            (1, 1, false),
            (2, 1, false),
        ] {
            let got = m.query(
                e,
                FRONTEND,
                "interpretation",
                &[a(id(3)), a(blobs[n].clone()), u(version)],
            );
            let want: Vec<Vec<V>> = if found {
                vec![vec![
                    V::U(4),
                    bytes(0x55, 32),
                    V::U(7),
                    blob(part),
                    V::By(vec![1, 2]),
                    bytes(0x77, 32),
                ]]
            } else {
                vec![]
            };
            assert_eq!(got, want, "blob {n} version {version}");
        }
        let got = m.query(
            e,
            FRONTEND,
            "interpretation",
            &[a(id(3)), a(blobs[0].clone()), u(1)],
        );
        assert_eq!(read_blob(e, &got[0][3]), part);
    });
}

// ---- an email's values past their prefix ---------------------------------------

/// Mailbox `n` of the values test: successive ids from all zeros.
fn vbox(n: u16) -> V {
    nid(0, n)
}

#[test]
fn email_values_continue_as_postgres_s() {
    with_world(64, |m, db, e| {
        account(m, e, 3);
        let body: &[u8] = b"values";
        plain_blob(m, db, e, 3, &id(0xB3), body);
        let (x, y) = (id(0xE3), id(0xE4));
        emails(m, e, 3, &id(0xB3), &id(0x73), 1, 1, &[x.clone(), y.clone()]);
        // 300 mailboxes from the all-zero id, and the all-ones id.
        let mut boxes: Vec<V> = (0..300).map(vbox).collect();
        boxes.push(V::By(vec![0xFF; 16]));
        ok(m.txn(e, OWNER, &[("s4_mailboxes", vec![a(id(3)), arr(&boxes)])]));
        // x is in 280 of them and the all-ones one, y in every 50th.
        let mut xs: Vec<V> = boxes[..280].to_vec();
        xs.push(boxes[300].clone());
        let ys: Vec<V> = boxes.iter().step_by(50).cloned().collect();
        ok(m.txn(
            e,
            OWNER,
            &[
                (
                    "s4_memberships",
                    vec![a(id(3)), a(x.clone()), u(7), arr(&xs)],
                ),
                (
                    "s4_memberships",
                    vec![a(id(3)), a(y.clone()), u(8), arr(&ys)],
                ),
            ],
        ));
        // Snapshot::mailboxes' query: mailbox_id > after, ORDER BY
        // mailbox_id LIMIT `limit`, each with both changed.
        let pg_boxes = |after: Option<&V>, limit: usize| -> Vec<Vec<V>> {
            let mut ids: Vec<&V> = xs.iter().filter(|b| after.is_none_or(|w| *b > w)).collect();
            ids.sort();
            ids.iter()
                .take(limit)
                .map(|b| vec![(*b).clone(), V::U(7), V::U(1)])
                .collect()
        };
        // The port: from the successor of `after` (all zeros for none),
        // the first `limit` rows; past the all-ones id there is none.
        let tdb_boxes = |m: &mut Mta<'_>, after: Option<&V>, limit: usize| -> Vec<Vec<V>> {
            let start = match after {
                None => zeros(),
                Some(w) => match successor(w.by()) {
                    Some(next) => V::By(next),
                    None => return vec![],
                },
            };
            let mut rows = m.query(
                e,
                FRONTEND,
                "email_mailboxes_after",
                &[a(id(3)), a(x.clone()), a(start)],
            );
            rows.truncate(limit);
            rows
        };
        let afters: Vec<Option<V>> = [None]
            .into_iter()
            .chain(
                [0u16, 1, 8, 9, 22, 23, 256, 257, 278, 279, 299]
                    .iter()
                    .map(|&n| Some(vbox(n))),
            )
            .chain([Some(V::By(vec![0xFF; 16]))])
            .collect();
        for after in &afters {
            for limit in [1, 2, 9, 10, 257] {
                assert_eq!(
                    tdb_boxes(m, after.as_ref(), limit),
                    pg_boxes(after.as_ref(), limit),
                    "after {after:?} limit {limit}"
                );
            }
        }
        // A whole walk at MAX_VALUES 256: has_more from the 257th row.
        let mut after: Option<V> = None;
        let mut seen = vec![];
        loop {
            let rows = tdb_boxes(m, after.as_ref(), 257);
            assert_eq!(rows, pg_boxes(after.as_ref(), 257));
            let more = rows.len() > 256;
            seen.extend(rows.iter().take(256).map(|r| r[0].clone()));
            if !more {
                break;
            }
            after = Some(seen.last().unwrap().clone());
        }
        let mut want = xs.clone();
        want.sort();
        assert_eq!(seen, want);
        // y's are its own.
        assert_eq!(
            m.query(
                e,
                FRONTEND,
                "email_mailboxes_after",
                &[a(id(3)), a(y.clone()), a(zeros())]
            )
            .len(),
            ys.len()
        );

        // Keywords: 296 of x's, '\u{1}', '$seen', '~' and one of 255 bytes.
        let mut words: Vec<String> = (0..296).map(|n| format!("k{n:03}")).collect();
        words.extend(["\u{1}", "$seen", "~"].map(String::from));
        words.push("z".repeat(255));
        let ws: Vec<V> = words.iter().map(|w| txt(w)).collect();
        ok(m.txn(
            e,
            OWNER,
            &[
                ("s2_keywords", vec![a(id(3)), a(x.clone()), arr(&ws)]),
                (
                    "s2_keywords",
                    vec![a(id(3)), a(y.clone()), arr(&[txt("k100"), txt("$draft")])],
                ),
            ],
        ));
        let pg_words = |after: Option<&str>, limit: usize| -> Vec<Vec<V>> {
            let mut ks: Vec<&String> = words
                .iter()
                .filter(|k| after.is_none_or(|w| k.as_bytes() > w.as_bytes()))
                .collect();
            ks.sort_by(|p, q| p.as_bytes().cmp(q.as_bytes()));
            ks.iter()
                .take(limit)
                .map(|k| vec![txt(k), V::U(5)])
                .collect()
        };
        let tdb_words = |m: &mut Mta<'_>, after: Option<&str>, limit: usize| -> Vec<Vec<V>> {
            let mut rows = m.query(
                e,
                FRONTEND,
                "email_keywords_after",
                &[a(id(3)), a(x.clone()), s(after.unwrap_or(""))],
            );
            rows.truncate(limit);
            rows
        };
        let mut sorted = words.clone();
        sorted.sort_by(|p, q| p.as_bytes().cmp(q.as_bytes()));
        let mut afters: Vec<Option<String>> = vec![None];
        for k in [0, 1, 2, 100, 255, 256, 257, 297, 298, 299] {
            afters.push(Some(sorted[k].clone()));
        }
        afters.push(Some("k0995".into()));
        for after in &afters {
            for limit in [1, 9, 10, 257] {
                assert_eq!(
                    tdb_words(m, after.as_deref(), limit),
                    pg_words(after.as_deref(), limit),
                    "after {after:?} limit {limit}"
                );
            }
        }
    });
}

// ---- sender authentication ----------------------------------------------------

/// One email's results as AUTHENTICATION's group gives them: the
/// recorded row's columns and its signatures, or none.
type Results = Option<(Vec<V>, Vec<Vec<V>>)>;

/// The columns `s4_auth` stores, in email_authentications' order after
/// the email.
fn auth_row(full: bool) -> Vec<V> {
    if full {
        vec![
            txt("pass"),
            txt("example.org"),
            V::B(false),
            V::B(true),
            txt("pass"),
            txt("author.example"),
            txt("example.org"),
            txt("reject"),
            V::B(true),
            V::B(false),
            txt("dkim"),
        ]
    } else {
        vec![
            txt("none"),
            V::N,
            V::B(true),
            V::B(false),
            txt("none"),
            V::N,
            V::N,
            V::N,
            V::N,
            V::N,
            V::N,
        ]
    }
}

/// The signature columns `s4_signatures` stores, after the email and
/// ordinal.
fn sig_row(n: u64, result: &str) -> Vec<V> {
    vec![
        V::U(n),
        txt(result),
        if n == 0 { V::N } else { txt("ed25519-sha256") },
        txt("example.org"),
        txt("s1"),
        if n == 1 { V::N } else { V::U(256) },
    ]
}

#[test]
fn authentication_reads_are_postgres_s() {
    with_world(48, |m, db, e| {
        account(m, e, 3);
        account(m, e, 4);
        plain_blob(m, db, e, 3, &id(0xB4), b"auth");
        plain_blob(m, db, e, 4, &id(0xB4), b"auth");
        let mails: Vec<V> = (0..40).map(|n| nid(0xE5, n)).collect();
        emails(m, e, 3, &id(0xB4), &id(0x74), 1, 1, &mails);
        emails(m, e, 4, &id(0xB4), &id(0x74), 1, 1, &[nid(0xE5, 38)]);
        // Email n: results full when n is even; emails 0 to 15 with four
        // signatures each, 20 to 29 with n % 5; 30 and 31 none; 38 only
        // account 4's.
        const RESULTS: [&str; 4] = ["pass", "fail", "temperror", "permerror"];
        let mut world: BTreeMap<V, (Vec<V>, Vec<Vec<V>>)> = BTreeMap::new();
        let mut calls: Vec<(&str, Vec<A>)> = vec![];
        for n in (0..16u16).chain(20..30) {
            let full = n % 2 == 0;
            let sigs = if n < 16 { 4 } else { usize::from(n % 5) };
            calls.push(("s4_auth", vec![a(id(3)), a(nid(0xE5, n)), a(V::B(full))]));
            if sigs > 0 {
                let rs: Vec<V> = RESULTS[..sigs].iter().map(|r| txt(r)).collect();
                calls.push(("s4_signatures", vec![a(id(3)), a(nid(0xE5, n)), arr(&rs)]));
            }
            world.insert(
                nid(0xE5, n),
                (
                    auth_row(full),
                    (0..sigs).map(|k| sig_row(k as u64, RESULTS[k])).collect(),
                ),
            );
        }
        calls.push(("s4_auth", vec![a(id(4)), a(nid(0xE5, 38)), a(V::B(true))]));
        ok(m.txn(e, OWNER, &calls));
        // AUTHENTICATION over `asked`: each distinct id's group.
        let pg = |asked: &[V]| -> BTreeMap<V, Results> {
            asked
                .iter()
                .map(|x| (x.clone(), world.get(x).cloned()))
                .collect()
        };
        // The port: the two queries, grouped by td-mta.
        let tdb = |m: &mut Mta<'_>, asked: &[V]| -> BTreeMap<V, Results> {
            let auths = m.query(
                e,
                FRONTEND,
                "email_authentications",
                &[a(id(3)), arr(asked)],
            );
            let sigs = m.query(e, FRONTEND, "email_signatures", &[a(id(3)), arr(asked)]);
            asked
                .iter()
                .map(|x| {
                    let found = auths.iter().find(|r| &r[0] == x).map(|r| {
                        let mine: Vec<Vec<V>> = sigs
                            .iter()
                            .filter(|s| &s[0] == x)
                            .map(|s| s[1..].to_vec())
                            .collect();
                        (r[1..].to_vec(), mine)
                    });
                    // A signature without results is not a group.
                    assert!(found.is_some() || sigs.iter().all(|s| &s[0] != x));
                    (x.clone(), found)
                })
                .collect()
        };
        // 16 emails with results and four signatures each: 16 and 64
        // rows, each query's limit at its most.
        let sixteen: Vec<V> = (0..16).map(|n| nid(0xE5, n)).collect();
        assert_eq!(tdb(m, &sixteen), pg(&sixteen));
        assert_eq!(
            m.query(e, FRONTEND, "email_signatures", &[a(id(3)), arr(&sixteen)])
                .len(),
            64
        );
        assert_eq!(
            m.query(
                e,
                FRONTEND,
                "email_authentications",
                &[a(id(3)), arr(&sixteen)]
            )
            .len(),
            16
        );
        let some: Vec<V> = (20..36).map(|n| nid(0xE5, n)).collect();
        assert_eq!(tdb(m, &some), pg(&some));
        let mixed = vec![
            nid(0xE5, 31),
            nid(0xE5, 38),
            nid(0xE5, 3),
            nid(0xE5, 24),
            nid(0xE5, 20),
            nid(0xE5, 99),
            nid(0xE5, 3),
        ];
        assert_eq!(tdb(m, &mixed), pg(&mixed));
    });
}

// ---- Email/query's calculateTotal ---------------------------------------------

/// One email of the totals model: its received_at and whether each
/// mailbox holds it.
struct Counted {
    at: i64,
    boxes: Vec<V>,
}

/// postgres_read.rs' `SELECT count(*) FROM td_mta.emails e WHERE
/// e.account=$1 AND ($2 IS NULL OR EXISTS (.. m.mailbox_id=$2)) AND ($3
/// IS NULL OR e.received_at >= $3) AND ($4 IS NULL OR e.received_at <
/// $4)`, after query_emails_filtered's `after >= before` answer of 0.
fn pg_total(world: &[Counted], mailbox: Option<&V>, since: Option<i64>, until: Option<i64>) -> u64 {
    if matches!((since, until), (Some(s), Some(u)) if s >= u) {
        return 0;
    }
    world
        .iter()
        .filter(|x| {
            mailbox.is_none_or(|b| x.boxes.contains(b))
                && since.is_none_or(|s| x.at >= s)
                && until.is_none_or(|u| x.at < u)
        })
        .count() as u64
}

/// td-mta's count over email_total or email_total_in (`suffix` naming
/// the copy whose page holds `limit`): each call's pages followed by
/// token, a whole page continued by key. Returns the count and whether
/// a page was cut.
fn tdb_total(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    acct: u8,
    mailbox: Option<&V>,
    since: Option<i64>,
    until: Option<i64>,
    (suffix, limit): (&str, usize),
) -> (u64, bool) {
    let lower = since.unwrap_or(i64::MIN);
    let upper = match until {
        None => i64::MAX,
        Some(u) => match u.checked_sub(1) {
            Some(x) => x,
            None => return (0, false),
        },
    };
    let (mut count, mut cut) = (0, false);
    match mailbox {
        None => {
            let (mut at, mut after) = (lower, zeros());
            loop {
                let args = [a(id(acct)), t(at), a(after.clone()), t(upper)];
                let (rows, c) = pages(m, e, &format!("email_total{suffix}"), &args);
                cut |= c;
                count += rows.len() as u64;
                assert!(rows.len() <= limit);
                if rows.len() < limit {
                    return (count, cut);
                }
                let last = rows.last().unwrap();
                (at, after) = match (successor(last[1].by()), last[0].t().checked_add(1)) {
                    (Some(next), _) => (last[0].t(), V::By(next)),
                    (None, Some(later)) => (later, zeros()),
                    (None, None) => return (count, cut),
                };
            }
        }
        Some(b) => {
            let mut after = zeros();
            loop {
                let args = [
                    a(id(acct)),
                    a(b.clone()),
                    t(lower),
                    t(upper),
                    a(after.clone()),
                ];
                let (rows, c) = pages(m, e, &format!("email_total_in{suffix}"), &args);
                cut |= c;
                count += rows.len() as u64;
                assert!(rows.len() <= limit);
                if rows.len() < limit {
                    return (count, cut);
                }
                match successor(rows.last().unwrap()[0].by()) {
                    Some(next) => after = V::By(next),
                    None => return (count, cut),
                }
            }
        }
    }
}

#[test]
fn totals_count_what_postgres_counts() {
    with_world(128, |m, db, e| {
        account(m, e, 3);
        account(m, e, 4);
        plain_blob(m, db, e, 3, &id(0xB6), b"total");
        plain_blob(m, db, e, 4, &id(0xB6), b"total");
        // Account 3: 4,200 emails of successive ids, three a received_at
        // (n / 3); mailbox 0x40 holds the first 1,100, 0x41 the rest, and
        // 0x42 none.
        let (mb, nb, qb) = (id(0x40), id(0x41), id(0x42));
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s4_mailboxes",
                vec![a(id(3)), arr(&[mb.clone(), nb.clone(), qb.clone()])],
            )],
        ));
        let ids: Vec<V> = (0..4200).map(|n| nid(0xE6, n)).collect();
        let calls: Vec<(&str, Vec<A>)> = ids
            .chunks(3)
            .enumerate()
            .map(|(k, c)| {
                (
                    "s2_emails",
                    vec![
                        a(id(3)),
                        a(id(0xB6)),
                        a(id(0x76)),
                        t(k as i64),
                        u(1),
                        arr(c),
                    ],
                )
            })
            .collect();
        for chunk in calls.chunks(256) {
            ok(m.txn(e, OWNER, chunk));
        }
        ok(m.txn(
            e,
            OWNER,
            &[
                (
                    "s4_members",
                    vec![a(id(3)), a(mb.clone()), arr(&ids[..1024])],
                ),
                (
                    "s4_members",
                    vec![a(id(3)), a(mb.clone()), arr(&ids[1024..1100])],
                ),
            ],
        ));
        for c in ids[1100..].chunks(1024) {
            ok(m.txn(
                e,
                OWNER,
                &[("s4_members", vec![a(id(3)), a(nb.clone()), arr(c)])],
            ));
        }
        let world: Vec<Counted> = (0..4200)
            .map(|n| Counted {
                at: i64::from(n / 3),
                boxes: vec![if n < 1100 { mb.clone() } else { nb.clone() }],
            })
            .collect();
        let real = ("", 4096);
        // All 4,200: past one whole page of 4,096, continued by key.
        for (mailbox, since, until) in [
            (None, None, None),
            (None, Some(333), None),
            (None, Some(333), Some(334)),
            (None, Some(1399), Some(1400)),
            (None, Some(1400), None),
            (Some(&nb), None, None),
            (Some(&nb), Some(1000), Some(1200)),
            (Some(&qb), None, None),
        ] {
            assert_eq!(
                tdb_total(m, e, 3, mailbox, since, until, real).0,
                pg_total(&world, mailbox, since, until),
                "{mailbox:?} [{since:?}, {until:?})"
            );
        }
        // 0x40 from received_at 333: its first 999 memberships are out
        // of range, ahead of the 101 in range, so a page is cut by its
        // storage reads and the walk resumes by token.
        let (count, cut) = tdb_total(m, e, 3, Some(&mb), Some(333), None, real);
        assert_eq!(count, pg_total(&world, Some(&mb), Some(333), None));
        assert_eq!(count, 101);
        assert!(cut, "no page was cut");

        // Account 4: 30 emails of successive ids from all zeros, the
        // first at the least time, the last at the greatest, the others
        // three a received_at from 10; 0x40 holds every other email.
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s4_mailboxes",
                vec![a(id(4)), arr(&[mb.clone(), qb.clone()])],
            )],
        ));
        let at = |n: u16| match n {
            0 => i64::MIN,
            29 => i64::MAX,
            n => 10 + i64::from(n / 3),
        };
        let mut small_world = vec![];
        for n in 0..30u16 {
            emails(m, e, 4, &id(0xB6), &id(0x76), at(n), 1, &[nid(0, n)]);
            let boxes = if n % 2 == 0 { vec![mb.clone()] } else { vec![] };
            if n % 2 == 0 {
                ok(m.txn(
                    e,
                    OWNER,
                    &[(
                        "s4_members",
                        vec![a(id(4)), a(mb.clone()), arr(&[nid(0, n)])],
                    )],
                ));
            }
            small_world.push(Counted { at: at(n), boxes });
        }
        let ends = [
            None,
            Some(i64::MIN),
            Some(i64::MIN + 1),
            Some(10),
            Some(11),
            Some(14),
            Some(15),
            Some(19),
            Some(i64::MAX),
        ];
        for mailbox in [None, Some(&mb), Some(&qb)] {
            for since in ends {
                for until in ends {
                    assert_eq!(
                        tdb_total(m, e, 4, mailbox, since, until, ("_8", 8)).0,
                        pg_total(&small_world, mailbox, since, until),
                        "{mailbox:?} [{since:?}, {until:?})"
                    );
                }
            }
        }
    });
}

// ---- Thread/get ---------------------------------------------------------------

/// Snapshot::thread_emails' query: `(received_at, id) > after` ORDER
/// BY received_at, id LIMIT `limit`, each row's id, received_at and
/// changed.
fn pg_thread(world: &[(i64, V)], after: Option<&(i64, V)>, limit: usize) -> Vec<Vec<V>> {
    let mut rows: Vec<&(i64, V)> = world
        .iter()
        .filter(|x| after.is_none_or(|w| *x > w))
        .collect();
    rows.sort();
    rows.iter()
        .take(limit)
        .map(|(at, x)| vec![x.clone(), V::T(*at), V::U(1)])
        .collect()
}

#[test]
fn thread_pages_are_postgres_s() {
    with_world(64, |m, db, e| {
        account(m, e, 4);
        plain_blob(m, db, e, 4, &id(0xB7), b"thread");
        let (th, other, empty) = (id(0x7A), id(0x7B), id(0x7C));
        // Thread 0x7A: 300 emails of successive ids, three a received_at,
        // the all-zero id at the least time and the all-ones id at the
        // greatest, the one key with no successor; 0x7B's 60 emails
        // share the received_ats; 0x7C has none.
        let top = V::By(vec![0xFF; 16]);
        let mut world = vec![(i64::MIN, zeros()), (i64::MAX, top.clone())];
        emails(m, e, 4, &id(0xB7), &th, i64::MIN, 1, &[zeros()]);
        emails(m, e, 4, &id(0xB7), &th, i64::MAX, 1, &[top]);
        for k in 0..100u16 {
            let ids: Vec<V> = (0..3).map(|j| nid(0xE7, 3 * k + j)).collect();
            emails(m, e, 4, &id(0xB7), &th, i64::from(k), 1, &ids);
            world.extend(ids.iter().map(|x| (i64::from(k), x.clone())));
            if k < 20 {
                let theirs: Vec<V> = (0..3).map(|j| nid(0xE8, 3 * k + j)).collect();
                emails(m, e, 4, &id(0xB7), &other, i64::from(k), 1, &theirs);
            }
        }
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s4_threads",
                vec![a(id(4)), u(9), arr(std::slice::from_ref(&empty))],
            )],
        ));
        // The port: from the successor of `after`'s id (the least time
        // and all zeros for none), the first `limit` rows.
        // Past the greatest key there is nothing to read.
        let tdb = |m: &mut Mta<'_>, after: Option<&(i64, V)>, limit: usize| -> Vec<Vec<V>> {
            let (at, start) = match after {
                None => (i64::MIN, zeros()),
                Some((at, x)) => match (successor(x.by()), at.checked_add(1)) {
                    (Some(next), _) => (*at, V::By(next)),
                    (None, Some(later)) => (later, zeros()),
                    (None, None) => return vec![],
                },
            };
            let mut rows = m.query(
                e,
                FRONTEND,
                "thread_emails",
                &[a(id(4)), a(th.clone()), t(at), a(start)],
            );
            rows.truncate(limit);
            rows
        };
        let mut sorted = world.clone();
        sorted.sort();
        let mut afters: Vec<Option<(i64, V)>> = vec![None];
        for k in [0usize, 1, 2, 3, 4, 150, 255, 256, 257, 299, 300, 301] {
            afters.push(Some(sorted[k].clone()));
        }
        afters.push(Some((50, V::By(vec![0xFF; 16]))));
        for after in &afters {
            for limit in [1, 2, 3, 4, 100, 257] {
                assert_eq!(
                    tdb(m, after.as_ref(), limit),
                    pg_thread(&world, after.as_ref(), limit),
                    "after {after:?} limit {limit}"
                );
            }
        }
        // A whole walk at MAX_THREAD_EMAILS 256.
        let mut after: Option<(i64, V)> = None;
        let mut seen = vec![];
        loop {
            let rows = tdb(m, after.as_ref(), 257);
            let more = rows.len() > 256;
            seen.extend(rows.iter().take(256).map(|r| (r[1].t(), r[0].clone())));
            if !more {
                break;
            }
            after = seen.last().cloned();
        }
        assert_eq!(seen, sorted);
        // The thread's row: an empty thread is found, an absent one not.
        let state = |m: &mut Mta<'_>, x: &V| {
            m.query(e, FRONTEND, "thread_state", &[a(id(4)), a(x.clone())])
        };
        assert_eq!(state(m, &th), vec![vec![V::U(1)]]);
        assert_eq!(state(m, &empty), vec![vec![V::U(9)]]);
        assert_eq!(state(m, &id(0x7D)), vec![] as Vec<Vec<V>>);
        assert_eq!(tdb(m, None, 257).len(), 257);
        let none = m.query(
            e,
            FRONTEND,
            "thread_emails",
            &[a(id(4)), a(empty), t(i64::MIN), a(zeros())],
        );
        assert!(none.is_empty());
    });
}

// ---- EmailSubmission/get and /query ----------------------------------------------

/// query_submissions' `.. send_at >= $3 AND send_at < $4 ORDER BY
/// send_at ASC|DESC, id ASC LIMIT p OFFSET 0, p, 2p ..`: each page's
/// ids.
fn pg_submissions(
    world: &[(i64, V)],
    desc: bool,
    since: i64,
    until: i64,
    page: usize,
) -> Vec<Vec<V>> {
    let mut hits: Vec<&(i64, V)> = world
        .iter()
        .filter(|(at, _)| *at >= since && *at < until)
        .collect();
    hits.sort_by(|x, y| {
        let at = if desc { y.0.cmp(&x.0) } else { x.0.cmp(&y.0) };
        at.then_with(|| x.1.cmp(&y.1))
    });
    hits.chunks(page)
        .map(|c| c.iter().map(|r| r.1.clone()).collect())
        .collect()
}

/// td-mta's walk of those pages by keyset over identity `ident`.
fn tdb_submissions(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    ident: &V,
    desc: bool,
    since: i64,
    until: i64,
    page: usize,
) -> Vec<Vec<V>> {
    let Some(upper) = until.checked_sub(1) else {
        return vec![];
    };
    let lower = since;
    let mut run = |name: &str, rest: Vec<A>| -> Vec<Vec<V>> {
        let mut v = vec![a(id(4)), a(ident.clone())];
        v.extend(rest);
        let mut rows = m.query(e, FRONTEND, name, &v);
        rows.truncate(page);
        rows
    };
    let mut pages = vec![];
    let mut last: Option<(i64, V)> = None;
    loop {
        let rows = if desc {
            let mut rows = vec![];
            let top = match &last {
                None => Some(upper),
                Some((at, x)) => {
                    rows = run("submission_page_desc_tie", vec![t(*at), a(x.clone())]);
                    at.checked_sub(1)
                }
            };
            // Below the least time there is nothing to read.
            if let Some(top) = top.filter(|_| rows.len() < page) {
                rows.extend(run("submission_page_desc", vec![t(top), t(lower)]));
            }
            rows.truncate(page);
            rows
        } else {
            let position = match &last {
                None => Some((lower, zeros())),
                Some((at, x)) => match (successor(x.by()), at.checked_add(1)) {
                    (Some(next), _) => Some((*at, V::By(next))),
                    (None, Some(later)) => Some((later, zeros())),
                    (None, None) => None,
                },
            };
            match position {
                Some((at, after)) => run("submission_page_asc", vec![t(at), a(after), t(upper)]),
                None => vec![],
            }
        };
        if rows.is_empty() {
            return pages;
        }
        let end = rows.last().unwrap();
        last = Some((end[1].t(), end[0].clone()));
        pages.push(rows.iter().map(|r| r[0].clone()).collect());
        assert!(pages.len() <= 2000);
    }
}

#[test]
fn submission_reads_are_postgres_s() {
    with_world(96, |m, db, e| {
        account(m, e, 4);
        plain_blob(m, db, e, 4, &id(0xB8), b"sent");
        let (mine, theirs) = (id(0x1D), id(0x1E));
        // Identity 0x1D: 1,100 submissions of successive ids, four a
        // send_at (n / 4); 0x1E's 40 share the send_ats.
        let mut world = vec![];
        let mut calls: Vec<(&str, Vec<A>)> = vec![];
        for k in 0..275u16 {
            let ids: Vec<V> = (0..4).map(|j| nid(0x5A, 4 * k + j)).collect();
            world.extend(ids.iter().map(|x| (i64::from(k), x.clone())));
            calls.push((
                "s4_submissions",
                vec![
                    a(id(4)),
                    a(mine.clone()),
                    a(id(0xB8)),
                    t(i64::from(k)),
                    arr(&ids),
                ],
            ));
            if k < 10 {
                let ids: Vec<V> = (0..4).map(|j| nid(0x5B, 4 * k + j)).collect();
                calls.push((
                    "s4_submissions",
                    vec![
                        a(id(4)),
                        a(theirs.clone()),
                        a(id(0xB8)),
                        t(i64::from(k)),
                        arr(&ids),
                    ],
                ));
            }
        }
        for c in calls.chunks(128) {
            ok(m.txn(e, OWNER, c));
        }
        // PostgreSQL's pages of 1,025, the most query_submissions asks:
        // the whole identity in two, both ways.
        for desc in [false, true] {
            let want = pg_submissions(&world, desc, i64::MIN, i64::MAX, 1025);
            assert_eq!(want.len(), 2);
            assert_eq!(
                tdb_submissions(m, e, &mine, desc, i64::MIN, i64::MAX, 1025),
                want,
                "desc {desc}"
            );
        }
        // Pages of 3 at and either side of each bound, after inclusive
        // and before not.
        let ends = [i64::MIN, 0, 1, 2, 3, 100, 101, 274, 275, i64::MAX];
        for desc in [false, true] {
            for since in ends {
                for until in ends {
                    if since >= until {
                        continue;
                    }
                    let want = pg_submissions(&world, desc, since, until, 3);
                    if want.len() > 20 {
                        continue;
                    }
                    assert_eq!(
                        tdb_submissions(m, e, &mine, desc, since, until, 3),
                        want,
                        "desc {desc} [{since}, {until})"
                    );
                }
            }
        }
        // calculateTotal: the ascending pages' rows counted.
        for (since, until) in [(i64::MIN, i64::MAX), (1, 3), (100, 275), (274, i64::MAX)] {
            let n: usize = tdb_submissions(m, e, &mine, false, since, until, 1025)
                .iter()
                .map(Vec::len)
                .sum();
            let want = world
                .iter()
                .filter(|(at, _)| *at >= since && *at < until)
                .count();
            assert_eq!(n, want, "[{since}, {until})");
        }
        // EmailSubmission/get's row; a missing id has none.
        let row = m.query(e, FRONTEND, "submission_row", &[a(id(4)), a(nid(0x5A, 9))]);
        assert_eq!(
            row,
            vec![vec![
                nid(0x5A, 9),
                nid(0x5A, 9),
                mine.clone(),
                V::T(2),
                V::U(4)
            ]]
        );
        let none = m.query(
            e,
            FRONTEND,
            "submission_row",
            &[a(id(4)), a(nid(0x5A, 2000))],
        );
        assert!(none.is_empty());
    });
}

// ---- the metadata audit -------------------------------------------------------

/// A keyset walk of one audit query: `first` the arguments after the
/// account, `next` those continuing past a whole page's last row.
fn audit_walk(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    name: &str,
    limit: usize,
    first: Vec<A>,
    next: impl Fn(&[V]) -> Option<Vec<A>>,
) -> Vec<Vec<V>> {
    let mut out = vec![];
    let mut position = first;
    loop {
        let mut args = vec![a(id(4))];
        args.extend(position);
        let (rows, _) = pages_as(m, e, OWNER, name, &args);
        assert!(rows.len() <= limit);
        let whole = rows.len() == limit;
        out.extend(rows);
        if !whole {
            return out;
        }
        match next(out.last().unwrap()) {
            Some(p) => position = p,
            None => return out,
        }
    }
}

/// The successor of a 16-byte id as an argument.
fn succ(v: &V) -> Option<A> {
    successor(v.by()).map(|b| a(V::By(b)))
}

#[test]
fn the_metadata_audit_reads_what_postgres_reads() {
    with_world(128, |m, db, e| {
        account(m, e, 4);
        account(m, e, 5);
        let body: &[u8] = b"audited";
        plain_blob(m, db, e, 4, &id(0xB9), body);
        plain_blob(m, db, e, 5, &id(0xB9), body);
        // Account 4: 300 emails from the all-zero id in four mailboxes,
        // each with four keywords, one of 255 bytes and one above it;
        // an SMTP email with 1,000 receipt recipients; 1,030 threads;
        // 300 anchors; 300 submissions and 300 recipients; 1,030 leases;
        // 300 imports. Account 5 has one of each, which must not show.
        let mails: Vec<V> = (0..300).map(|n| nid(0, n)).collect();
        emails(m, e, 4, &id(0xB9), &id(0x79), 5, 2, &mails);
        emails(m, e, 5, &id(0xB9), &id(0x79), 5, 2, &mails[..1]);
        let boxes: Vec<V> = (0..4).map(|n| nid(0x40, n)).collect();
        ok(m.txn(e, OWNER, &[("s4_mailboxes", vec![a(id(4)), arr(&boxes)])]));
        for c in mails.chunks(100) {
            let calls: Vec<(&str, Vec<A>)> = boxes
                .iter()
                .map(|b| ("s4_members", vec![a(id(4)), a(b.clone()), arr(c)]))
                .collect();
            ok(m.txn(e, OWNER, &calls));
        }
        let words = [txt("$seen"), txt("a"), V::S("z".repeat(255)), txt("{")];
        for c in mails.chunks(128) {
            let calls: Vec<(&str, Vec<A>)> = c
                .iter()
                .map(|x| ("s2_keywords", vec![a(id(4)), a(x.clone()), arr(&words)]))
                .collect();
            ok(m.txn(e, OWNER, &calls));
        }
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s4_smtp_email",
                vec![a(id(4)), a(id(0xEF)), a(id(0xB9)), a(id(0x79)), u(1000)],
            )],
        ));
        let addresses: Vec<V> = (0..1000)
            .map(|n| txt(&format!("r{n}@example.org")))
            .collect();
        ok(m.txn(
            e,
            OWNER,
            &[("s2_smtp", vec![a(id(4)), a(id(0xEF)), arr(&addresses)])],
        ));
        let threads: Vec<V> = (0..1030).map(|n| nid(0x80, n)).collect();
        for c in threads.chunks(1024) {
            ok(m.txn(e, OWNER, &[("s4_threads", vec![a(id(4)), u(3), arr(c)])]));
        }
        let mut anchors: Vec<V> = (0..299).map(|n| txt(&format!("<m{n:03}@x>"))).collect();
        anchors.push(V::S("w".repeat(1004)));
        for c in anchors.chunks(256) {
            ok(m.txn(
                e,
                OWNER,
                &[("s4_anchors", vec![a(id(4)), a(zeros()), arr(c)])],
            ));
        }
        let subs: Vec<V> = (0..300).map(|n| nid(0x50, n)).collect();
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s4_submissions",
                vec![a(id(4)), a(id(0x1D)), a(id(0xB9)), t(7), arr(&subs)],
            )],
        ));
        let ordinals: Vec<V> = (0..256).map(V::U).collect();
        ok(m.txn(
            e,
            OWNER,
            &[
                (
                    "s2_ordinals",
                    vec![a(id(4)), a(subs[0].clone()), u(1), null(), arr(&ordinals)],
                ),
                (
                    "s2_ordinals",
                    vec![
                        a(id(4)),
                        a(subs[1].clone()),
                        u(1),
                        t(9),
                        arr(&ordinals[..44]),
                    ],
                ),
            ],
        ));
        let leased: Vec<V> = (0..1030).map(|n| nid(0xA0, n)).collect();
        for c in leased.chunks(1024) {
            ok(with_bodies(
                m,
                db,
                e,
                &[body],
                &[("s4_blobs", vec![a(id(4)), a(blob(body)), arr(c)])],
            ));
            ok(m.txn(
                e,
                OWNER,
                &[("s4_leases", vec![a(id(4)), a(id(DEVICE)), t(8), arr(c)])],
            ));
        }
        let mut calls: Vec<(&str, Vec<A>)> = vec![];
        for n in 0..300u16 {
            let object = format!("object {}", 299 - n);
            calls.push((
                "seed_import",
                vec![
                    a(id(4)),
                    a(id(if n < 150 { 0x11 } else { 0x12 })),
                    u(if n % 2 == 0 { 1 } else { 3 }),
                    a(V::By(td_db::checksum::sha256(object.as_bytes()).to_vec())),
                    a(V::By(b"source".to_vec())),
                    a(V::By(object.into_bytes())),
                    a(nid(0x60, n)),
                    if n % 2 == 0 { null() } else { a(id(0xB9)) },
                    a(bytes(0x33, 32)),
                ],
            ));
        }
        for c in calls.chunks(128) {
            ok(m.txn(e, OWNER, c));
        }
        // The model: PostgreSQL's view reads each table's rows of the
        // account in key order, every column; the dumps here are those
        // rows, one page of all of them.
        let dump = |m: &mut Mta<'_>, name: &str| m.query(e, OWNER, name, &[a(id(4))]);
        let emails_all = dump(m, "d2_emails");
        assert_eq!(emails_all.len(), 301);
        let got = audit_walk(m, e, "audit_emails", 256, vec![a(zeros())], |r| {
            succ(&r[0]).map(|x| vec![x])
        });
        assert_eq!(got, emails_all);
        let members = dump(m, "dump_memberships");
        assert_eq!(members.len(), 1200);
        let got = audit_walk(
            m,
            e,
            "audit_memberships",
            1024,
            vec![a(zeros()), a(zeros())],
            |r| match successor(r[1].by()) {
                Some(b) => Some(vec![a(r[0].clone()), a(V::By(b))]),
                None => succ(&r[0]).map(|x| vec![x, a(zeros())]),
            },
        );
        assert_eq!(got, members);
        let keywords = dump(m, "dump_keywords");
        assert_eq!(keywords.len(), 1200);
        let got = audit_walk(m, e, "audit_keywords", 1024, vec![a(zeros()), s("")], |r| {
            Some(vec![a(r[0].clone()), a(r[1].clone())])
        });
        assert_eq!(got, keywords);
        let threads_all = dump(m, "d2_threads");
        assert_eq!(threads_all.len(), 1031);
        let got = audit_walk(m, e, "audit_threads", 1024, vec![a(zeros())], |r| {
            succ(&r[0]).map(|x| vec![x])
        });
        assert_eq!(got, threads_all);
        let anchors_all = dump(m, "d2_anchors");
        assert_eq!(anchors_all.len(), 300);
        let got = audit_walk(m, e, "audit_anchors", 256, vec![s(""), a(zeros())], |r| {
            Some(vec![a(r[0].clone()), a(r[1].clone())])
        });
        assert_eq!(got, anchors_all);
        let subs_all = dump(m, "d4_submissions");
        assert_eq!(subs_all.len(), 300);
        let got = audit_walk(m, e, "audit_submissions", 256, vec![a(zeros())], |r| {
            succ(&r[0]).map(|x| vec![x])
        });
        assert_eq!(got, subs_all);
        let recipients = dump(m, "d4_recipients");
        assert_eq!(recipients.len(), 300);
        let got = audit_walk(m, e, "audit_recipients", 256, vec![a(zeros()), u(0)], |r| {
            Some(vec![a(r[0].clone()), u(r[1].u() + 1)])
        });
        assert_eq!(got, recipients);
        let leases = dump(m, "d4_leases");
        assert_eq!(leases.len(), 1030);
        let got = audit_walk(m, e, "audit_leases", 1024, vec![a(zeros())], |r| {
            succ(&r[0]).map(|x| vec![x])
        });
        assert_eq!(got, leases);
        let imports = dump(m, "d4_imports");
        assert_eq!(imports.len(), 300);
        let got = audit_walk(
            m,
            e,
            "audit_imports",
            256,
            vec![a(V::By(vec![0; 16])), u(0), a(V::By(vec![0; 32]))],
            |r| match successor(r[2].by()) {
                Some(next) => Some(vec![a(r[0].clone()), a(r[1].clone()), a(V::By(next))]),
                None => Some(vec![
                    a(r[0].clone()),
                    u(r[1].u() + 1),
                    a(V::By(vec![0; 32])),
                ]),
            },
        );
        assert_eq!(got, imports);
        // The view's own order, (instance, kind, source_account,
        // source_object): td-mta's sort of what it read.
        let mut pg = imports.clone();
        pg.sort_by(|x, y| (&x[0], &x[1], &x[3], &x[4]).cmp(&(&y[0], &y[1], &y[3], &y[4])));
        let mut port = got.clone();
        port.sort_by(|x, y| (&x[0], &x[1], &x[3], &x[4]).cmp(&(&y[0], &y[1], &y[3], &y[4])));
        assert_eq!(port, pg);
        assert_ne!(got, pg, "source_ref's order is the view's");
        // An SMTP email's receipt recipients: 1,000, the limit's most, as
        // the view's ORDER BY ordinal; another email's none.
        let receipts = m.query(
            e,
            FRONTEND,
            "audit_receipt_recipients",
            &[a(id(4)), a(id(0xEF))],
        );
        let want: Vec<Vec<V>> = dump(m, "d2_smtp")
            .into_iter()
            .map(|r| vec![r[1].clone(), r[2].clone()])
            .collect();
        assert_eq!(receipts.len(), 1000);
        assert_eq!(receipts, want);
        let none = m.query(
            e,
            FRONTEND,
            "audit_receipt_recipients",
            &[a(id(4)), a(zeros())],
        );
        assert!(none.is_empty());
        // get: a page from an id whose first row has it.
        let first = &m.query(e, FRONTEND, "audit_emails", &[a(id(4)), a(nid(0, 7))])[0];
        assert_eq!(first, &emails_all[7]);
    });
}

// ---- writes: the shared harness ---------------------------------------------------

/// Run `f` over a fresh store holding 4a's fixture, its clock too.
fn with_clock(
    mib: u64,
    f: impl FnOnce(&mut Mta<'_>, &SDb<'_>, &mut Eng<'_>, &td_db::sim::SimClock),
) {
    let src = source();
    let sch = schema(&src);
    let p = plans(&sch);
    with_store(mib, |db, e, clock| {
        let cat = bootstrap(e, &sch);
        let mut m = Mta::new(&sch, &p, &cat);
        fixture(&mut m, db, e);
        f(&mut m, db, e, clock);
    });
}

fn begin(acct: u8, old: u64, advance: bool) -> (&'static str, Vec<A>) {
    (
        "publish_begin",
        vec![
            a(id(acct)),
            u(old),
            a(V::B(advance)),
            u(1),
            a(id(VERSION)),
            a(id(DEVICE)),
        ],
    )
}

/// Every table these writes touch, for one account, each in key order:
/// what a refused Txn must leave as it was.
const STATE: &[&str] = &[
    "d2_account",
    "d2_mailboxes",
    "dump_changes",
    "d4_mailbox_receipts",
    "d2_emails",
    "d2_blobs",
    "d2_blob_ids",
    "d2_threads",
    "d2_anchors",
    "d2_usage",
    "d2_interpretations",
    "dump_memberships",
    "dump_keywords",
    "d4_draft_receipts",
    "dump_flag_receipts",
];

type State = BTreeMap<&'static str, Vec<Vec<V>>>;

/// A Txn's calls.
type Calls = Vec<(&'static str, Vec<A>)>;

/// A filing's (source, destination).
type Movement<'a> = Option<(&'a V, &'a V)>;

/// A blob of the observe cases: its number, whether an email and a
/// submission reference it, and its lease (device, expiry).
type Spec = (u16, bool, bool, Option<(V, i64)>);

fn state(m: &mut Mta<'_>, e: &Eng<'_>, acct: u8) -> State {
    STATE
        .iter()
        .map(|d| (*d, m.query(e, OWNER, d, &[a(id(acct))])))
        .collect()
}

/// `row` added to a dump ordered by its first `key` columns.
fn add(st: &mut State, dump: &'static str, key: usize, row: Vec<V>) {
    let rows = st.get_mut(dump).unwrap();
    rows.push(row);
    rows.sort_by(|x, y| x[..key].cmp(&y[..key]));
}

/// Column `col` of the row of `dump` whose first column is `first`
/// set to `v`.
fn set(st: &mut State, dump: &'static str, first: &V, col: usize, v: V) {
    let row = st
        .get_mut(dump)
        .unwrap()
        .iter_mut()
        .find(|r| &r[0] == first)
        .unwrap();
    row[col] = v;
}

fn sequence_of(st: &State) -> u64 {
    st["d2_account"][0][0].u()
}

fn refused_at(m: &Mta<'_>, call: u16, code: &str) -> End {
    End::Refused(call, m.code(code))
}

// ---- Mailbox/set: folder creation -----------------------------------------------

/// One result of a creation, as apply_create gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Made {
    Created(V),
    Invalid,
    Exists,
}

/// apply_create's results: a name the account holds at top level
/// (`SELECT name .. parent_id IS NULL AND name=ANY($2)`) or earlier in
/// the batch is AlreadyExists, an empty one (prepare's invalid name)
/// InvalidName; the rest are created in order.
fn pg_create(boxes: &[(V, String, Option<V>)], entries: &[(String, V)]) -> Vec<Made> {
    let mut names: Vec<&str> = vec![];
    entries
        .iter()
        .map(|(name, x)| {
            let top = boxes.iter().any(|b| b.2.is_none() && &b.1 == name);
            if name.is_empty() {
                Made::Invalid
            } else if top || names.contains(&name.as_str()) {
                Made::Exists
            } else {
                names.push(name);
                Made::Created(x.clone())
            }
        })
        .collect()
}

/// publish's 17-byte result entries.
fn encode(results: &[Made]) -> V {
    let mut b = vec![];
    for r in results {
        match r {
            Made::Created(x) => {
                b.push(1);
                b.extend_from_slice(x.by());
            }
            Made::Invalid => {
                b.push(2);
                b.extend_from_slice(&[0; 16]);
            }
            Made::Exists => {
                b.push(3);
                b.extend_from_slice(&[0; 16]);
            }
        }
    }
    V::By(b)
}

/// The account's mailboxes as mailbox_list reads them in the snapshot:
/// (id, name, parent).
fn listed(m: &mut Mta<'_>, e: &Eng<'_>, acct: u8) -> Vec<(V, String, Option<V>)> {
    m.query(e, FRONTEND, "mailbox_list", &[a(id(acct))])
        .into_iter()
        .map(|r| {
            let V::S(name) = &r[1] else { panic!() };
            let parent = if r[2] == V::N {
                None
            } else {
                Some(r[2].clone())
            };
            (r[0].clone(), name.clone(), parent)
        })
        .collect()
}

/// td-mta's port of a creation: the sequence and mailbox_list in one
/// snapshot decide the results as apply_create did; then the Txn of
/// publish_begin, a mailbox_create a created folder and the receipt.
fn plan_create(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    acct: u8,
    op: &V,
    entries: &[(String, V)],
) -> (Vec<Made>, u64, Calls) {
    let old = m.query(e, FRONTEND, "account_state", &[a(id(acct))])[0][0].u();
    let results = pg_create(&listed(m, e, acct), entries);
    let made: Vec<(&String, &V)> = entries
        .iter()
        .zip(&results)
        .filter(|(_, r)| matches!(r, Made::Created(_)))
        .map(|((name, x), _)| (name, x))
        .collect();
    let next = old + u64::from(!made.is_empty());
    let mut calls = vec![begin(acct, old, !made.is_empty())];
    for (n, (name, x)) in made.iter().enumerate() {
        calls.push((
            "mailbox_create",
            vec![a(id(acct)), u(next), u(n as u64), a((*x).clone()), s(name)],
        ));
    }
    calls.push((
        "mailbox_receipt_add",
        vec![
            a(id(acct)),
            u(next),
            a(op.clone()),
            a(bytes(0xD1, 32)),
            u(old),
            a(encode(&results)),
        ],
    ));
    (results, next, calls)
}

/// The model's state after PostgreSQL's publish of `results` at
/// `next` from `before`.
fn created_state(
    before: &State,
    entries: &[(String, V)],
    results: &[Made],
    op: &V,
    next: u64,
) -> State {
    let mut st = before.clone();
    let old = sequence_of(before);
    let mut n = 0;
    for ((name, x), r) in entries.iter().zip(results) {
        if let Made::Created(_) = r {
            add(
                &mut st,
                "d2_mailboxes",
                1,
                vec![
                    x.clone(),
                    txt(name),
                    V::N,
                    V::N,
                    V::U(0),
                    V::B(true),
                    V::U(next),
                ],
            );
            add(
                &mut st,
                "dump_changes",
                2,
                vec![V::U(next), V::U(n), V::U(1), V::U(1), x.clone()],
            );
            n += 1;
        }
    }
    st.get_mut("d2_account").unwrap()[0][0] = V::U(next);
    add(
        &mut st,
        "d4_mailbox_receipts",
        1,
        vec![
            op.clone(),
            bytes(0xD1, 32),
            V::U(old),
            V::U(next),
            encode(results),
            V::T(NOW),
        ],
    );
    st
}

fn entries(xs: &[(&str, V)]) -> Vec<(String, V)> {
    xs.iter().map(|(n, x)| (n.to_string(), x.clone())).collect()
}

/// An account of its own at sequence 100 with the fixture's device and
/// `boxes` top-level mailboxes, for the capacity cases.
fn folder_account(m: &mut Mta<'_>, e: &mut Eng<'_>, acct: u8, boxes: u16) {
    account(m, e, acct);
    ok(m.txn(
        e,
        OWNER,
        &[("seed_device", vec![a(id(acct)), a(id(DEVICE))])],
    ));
    if boxes > 0 {
        let ids: Vec<V> = (0..boxes).map(|n| nid(0x40 + acct, n)).collect();
        ok(m.txn(e, OWNER, &[("s4_mailboxes", vec![a(id(acct)), arr(&ids)])]));
    }
}

#[test]
fn folders_are_created_as_postgres_creates_them() {
    with_clock(64, |m, _, e, _| {
        // A child named "Child" under Archive: not a top-level name.
        ok(m.txn(
            e,
            OWNER,
            &[(
                "seed_mailbox",
                vec![
                    a(id(ACCOUNT)),
                    a(id(0x60)),
                    s("Child"),
                    a(id(ARCHIVE)),
                    null(),
                    u(1),
                ],
            )],
        ));
        let batch = entries(&[
            ("Work", id(0x61)),
            ("", id(0x62)),
            ("Inbox", id(0x63)),
            ("Work", id(0x64)),
            ("Child", id(0x65)),
            ("Archive2", id(0x66)),
        ]);
        let op = id(0xC1);
        let before = state(m, e, ACCOUNT);
        let (results, next, calls) = plan_create(m, e, ACCOUNT, &op, &batch);
        assert_eq!(
            results,
            [
                Made::Created(id(0x61)),
                Made::Invalid,
                Made::Exists,
                Made::Exists,
                Made::Created(id(0x65)),
                Made::Created(id(0x66)),
            ]
        );
        assert_eq!(ok(m.txn(e, FRONTEND, &calls)), [vec![V::U(11)]]);
        assert_eq!(
            state(m, e, ACCOUNT),
            created_state(&before, &batch, &results, &op, next)
        );
        // The receipt answers the operation as receipt() reads it.
        assert_eq!(
            m.query(
                e,
                FRONTEND,
                "mailbox_receipt",
                &[a(id(ACCOUNT)), a(op.clone())]
            ),
            vec![vec![bytes(0xD1, 32), V::U(10), V::U(11), encode(&results)]]
        );
        // A batch that creates nothing: publish_begin keeps the sequence
        // and the receipt is at next == old.
        let none = entries(&[("", id(0x67)), ("Work", id(0x68))]);
        let op2 = id(0xC2);
        let before = state(m, e, ACCOUNT);
        let (results, next, calls) = plan_create(m, e, ACCOUNT, &op2, &none);
        assert_eq!(results, [Made::Invalid, Made::Exists]);
        assert_eq!(next, 11);
        assert_eq!(ok(m.txn(e, FRONTEND, &calls)), [vec![V::U(11)]]);
        assert_eq!(
            state(m, e, ACCOUNT),
            created_state(&before, &none, &results, &op2, 11)
        );
        // A deletion's Txn: 4a's mailbox_destroy and the receipt, result
        // 4 and the id.
        let before = state(m, e, ACCOUNT);
        let mut destroyed = vec![4u8];
        destroyed.extend_from_slice(id(EMPTY).by());
        ok(m.txn(
            e,
            FRONTEND,
            &[
                begin(ACCOUNT, 11, true),
                ("mailbox_destroy", vec![a(id(ACCOUNT)), u(12), a(id(EMPTY))]),
                (
                    "mailbox_receipt_add",
                    vec![
                        a(id(ACCOUNT)),
                        u(12),
                        a(id(0xC3)),
                        a(bytes(0xD2, 32)),
                        u(11),
                        a(V::By(destroyed.clone())),
                    ],
                ),
            ],
        ));
        let mut want = before.clone();
        want.get_mut("d2_mailboxes")
            .unwrap()
            .retain(|r| r[0] != id(EMPTY));
        add(
            &mut want,
            "dump_changes",
            2,
            vec![V::U(12), V::U(0), V::U(1), V::U(3), id(EMPTY)],
        );
        want.get_mut("d2_account").unwrap()[0][0] = V::U(12);
        add(
            &mut want,
            "d4_mailbox_receipts",
            1,
            vec![
                id(0xC3),
                bytes(0xD2, 32),
                V::U(11),
                V::U(12),
                V::By(destroyed),
                V::T(NOW),
            ],
        );
        assert_eq!(state(m, e, ACCOUNT), want);
    });
}

#[test]
fn a_folder_creation_s_guards_refuse_and_apply_nothing() {
    with_clock(64, |m, _, e, _| {
        let create = |next: u64, n: u64, x: V, name: &str| {
            (
                "mailbox_create",
                vec![a(id(ACCOUNT)), u(next), u(n), a(x), s(name)],
            )
        };
        let receipt = |next: u64, old: u64, results: V| {
            (
                "mailbox_receipt_add",
                vec![
                    a(id(ACCOUNT)),
                    u(next),
                    a(id(0xC9)),
                    a(bytes(0xD1, 32)),
                    u(old),
                    a(results),
                ],
            )
        };
        let one = |x: &V| encode(&[Made::Created(x.clone())]);
        // A kind 1 tombstone and a kind 3 one, by s2_change.
        ok(m.txn(
            e,
            OWNER,
            &[
                (
                    "s2_change",
                    vec![a(id(ACCOUNT)), u(9), u(0), u(1), u(3), a(id(0x6A))],
                ),
                (
                    "s2_change",
                    vec![a(id(ACCOUNT)), u(9), u(1), u(3), u(3), a(id(0x6B))],
                ),
            ],
        ));
        let before = state(m, e, ACCOUNT);
        let cases: Vec<(&str, Calls, End)> = vec![
            (
                "a used mailbox id",
                vec![
                    begin(ACCOUNT, 10, true),
                    create(11, 0, id(INBOX), "New"),
                    receipt(11, 10, one(&id(INBOX))),
                ],
                refused_at(m, 1, "capacity"),
            ),
            (
                "a destroyed mailbox's id",
                vec![
                    begin(ACCOUNT, 10, true),
                    create(11, 0, id(0x6A), "New"),
                    receipt(11, 10, one(&id(0x6A))),
                ],
                refused_at(m, 1, "capacity"),
            ),
            (
                "an ordinal gap",
                vec![
                    begin(ACCOUNT, 10, true),
                    create(11, 0, id(0x70), "A"),
                    create(11, 2, id(0x71), "B"),
                    receipt(11, 10, one(&id(0x70))),
                ],
                refused_at(m, 2, "integrity"),
            ),
            (
                "a first ordinal past 0",
                vec![
                    begin(ACCOUNT, 10, true),
                    create(11, 1, id(0x70), "A"),
                    receipt(11, 10, one(&id(0x70))),
                ],
                refused_at(m, 1, "integrity"),
            ),
            (
                "another write's change as the predecessor",
                vec![
                    begin(ACCOUNT, 10, true),
                    ("mailbox_destroy", vec![a(id(ACCOUNT)), u(11), a(id(EMPTY))]),
                    create(11, 1, id(0x70), "A"),
                    receipt(11, 10, one(&id(0x70))),
                ],
                refused_at(m, 2, "integrity"),
            ),
            (
                "a repeated ordinal: the change key, undeclared (code 0)",
                vec![
                    begin(ACCOUNT, 10, true),
                    create(11, 0, id(0x70), "A"),
                    create(11, 0, id(0x71), "B"),
                    receipt(11, 10, one(&id(0x70))),
                ],
                End::Refused(2, 0),
            ),
            (
                "no publish_begin",
                vec![
                    create(11, 0, id(0x70), "A"),
                    receipt(11, 10, one(&id(0x70))),
                ],
                refused_at(m, 0, "stale"),
            ),
            (
                "a later call's collision undoes the earlier",
                vec![
                    begin(ACCOUNT, 10, true),
                    create(11, 0, id(0x70), "A"),
                    create(11, 1, id(0x71), "B"),
                    create(11, 2, id(ARCHIVE), "C"),
                    receipt(11, 10, one(&id(0x70))),
                ],
                refused_at(m, 3, "capacity"),
            ),
            (
                "a receipt two past its old sequence",
                vec![
                    begin(ACCOUNT, 10, true),
                    create(11, 0, id(0x70), "A"),
                    receipt(11, 9, one(&id(0x70))),
                ],
                refused_at(m, 2, "integrity"),
            ),
        ];
        for (what, calls, want) in cases {
            assert_eq!(m.txn(e, FRONTEND, &calls), want, "{what}");
            assert_eq!(state(m, e, ACCOUNT), before, "{what}");
        }
        // A kind 3 tombstone does not collide.
        ok(m.txn(
            e,
            FRONTEND,
            &[
                begin(ACCOUNT, 10, true),
                create(11, 0, id(0x6B), "Kept"),
                receipt(11, 10, one(&id(0x6B))),
            ],
        ));

        // MAX_MAILBOXES: 250 mailboxes and six created commit; a seventh
        // after them, or seven at once, is Quota with nothing written,
        // refused by the call that would write the 257th.
        for acct in [3, 4, 5] {
            folder_account(m, e, acct, 250);
        }
        let batch = |acct: u8, k: u16| -> Vec<(String, V)> {
            (0..k)
                .map(|n| (format!("new {n}"), nid(0x90 + acct, n)))
                .collect()
        };
        let (_, _, calls) = plan_create(m, e, 3, &id(0xC4), &batch(3, 6));
        ok(m.txn(e, FRONTEND, &calls));
        assert_eq!(listed(m, e, 3).len(), 256);
        let before = state(m, e, 3);
        let mut one_more = batch(3, 7);
        one_more.drain(..6);
        let (_, _, calls) = plan_create(m, e, 3, &id(0xC5), &one_more);
        assert_eq!(m.txn(e, FRONTEND, &calls), refused_at(m, 1, "quota"));
        assert_eq!(state(m, e, 3), before);
        let before = state(m, e, 4);
        let (_, _, calls) = plan_create(m, e, 4, &id(0xC6), &batch(4, 7));
        assert_eq!(m.txn(e, FRONTEND, &calls), refused_at(m, 7, "quota"));
        assert_eq!(state(m, e, 4), before);
        // A batch's creations split across calls are counted all the
        // same: at 255, two creations refuse at the second.
        let (_, _, calls) = plan_create(m, e, 5, &id(0xC7), &batch(5, 5));
        ok(m.txn(e, FRONTEND, &calls));
        assert_eq!(listed(m, e, 5).len(), 255);
        let before = state(m, e, 5);
        let mut two = batch(5, 7);
        two.drain(..5);
        let (_, _, calls) = plan_create(m, e, 5, &id(0xC8), &two);
        assert_eq!(m.txn(e, FRONTEND, &calls), refused_at(m, 2, "quota"));
        assert_eq!(state(m, e, 5), before);
    });
}

/// td-mta's largest creation, MAX_CREATES 256 folders, is one Txn of
/// 258 calls, inside its call and visit bounds, its 4,352-byte receipt
/// row in td-db's overflow pages; 229 and 230 entries, either side of
/// the inline limit, commit as PostgreSQL's.
#[test]
fn the_largest_folder_creation_is_one_txn() {
    with_clock(64, |m, _, e, _| {
        let batch = |acct: u8, k: u16| -> Vec<(String, V)> {
            (0..k)
                .map(|n| (format!("folder {n}"), nid(0x90 + acct, n)))
                .collect()
        };
        for acct in [5, 6, 7] {
            folder_account(m, e, acct, 0);
        }
        for (acct, op, k, len) in [
            (5, 0xC7, 256, 4352),
            (6, 0xC8, 229, 3893),
            (7, 0xC9, 230, 3910),
        ] {
            let before = state(m, e, acct);
            let (results, next, calls) = plan_create(m, e, acct, &id(op), &batch(acct, k));
            assert_eq!(calls.len(), usize::from(k) + 2);
            assert_eq!(encode(&results).by().len(), len);
            ok(m.txn(e, FRONTEND, &calls));
            assert_eq!(
                state(m, e, acct),
                created_state(&before, &batch(acct, k), &results, &id(op), next)
            );
            assert_eq!(listed(m, e, acct).len(), usize::from(k));
        }
    });
}

#[test]
fn folder_receipts_sweep_one_page() {
    with_clock(64, |m, _, e, _| {
        for (age, range) in [
            (60_000, 0..512),
            (60_000, 512..1024),
            (60_001, 1024..1088),
            (60_002, 1088..1089),
        ] {
            let ops = A::Arr(range.map(|n| nid(0xEE, n)).collect());
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "s4_mailbox_receipts",
                    vec![a(id(ACCOUNT)), t(NOW - age), ops],
                )],
            ));
        }
        let batch = entries(&[("Fresh", id(0x77))]);
        let (_, _, calls) = plan_create(m, e, ACCOUNT, &id(1), &batch);
        ok(m.txn(e, FRONTEND, &calls));
        let left = m.all(e, OWNER, "d4_mailbox_receipts", &[a(id(ACCOUNT))]);
        assert_eq!(left.len(), 1026);
        let at = |age| left.iter().filter(|r| r[5] == V::T(NOW - age)).count();
        assert_eq!(at(60_000), 1024);
        assert_eq!(at(60_001), 1);
        assert_eq!(at(0), 1);
        let batch = entries(&[("Another", id(0x78))]);
        let (_, _, calls) = plan_create(m, e, ACCOUNT, &id(2), &batch);
        ok(m.txn(e, FRONTEND, &calls));
        let left = m.all(e, OWNER, "d4_mailbox_receipts", &[a(id(ACCOUNT))]);
        let at = |age| left.iter().filter(|r| r[5] == V::T(NOW - age)).count();
        assert_eq!(at(60_001), 0);
        assert_eq!(at(60_000), 1024);
    });
}

// ---- Email/set create: drafts ---------------------------------------------------

/// A draft as postgres_drafts::prepare leaves it.
#[derive(Clone)]
struct Draft {
    op: V,
    email: V,
    blob: V,
    body: Vec<u8>,
    candidate: V,
    mailbox: V,
    message_id: String,
    anchors: Vec<String>,
    sources: Vec<V>,
}

fn draft(n: u8) -> Draft {
    Draft {
        op: id(0xD0 + n),
        email: id(0x90 + n),
        blob: id(0xA0 + n),
        body: format!("Message-ID: <d{n}@x>\r\n\r\ndraft {n}").into_bytes(),
        candidate: id(0x80 + n),
        mailbox: id(DRAFTS),
        message_id: format!("<d{n}@x>"),
        anchors: vec![],
        sources: vec![],
    }
}

const BODY_CAP: u64 = 10_000;
const BLOB_CAP: u64 = 100;

/// td-mta's port of publish: select_thread by 4a's thread_anchor in
/// the snapshot (the first requested Message-ID found), then the Txn of
/// publish_begin, draft_attachments when there are sources,
/// draft_create, the interpretation's receive_interpretations and the
/// receipt.
fn plan_draft(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    d: &Draft,
    caps: (u64, u64),
) -> (V, bool, Vec<(&'static str, Vec<A>)>) {
    let old = m.query(e, FRONTEND, "account_state", &[a(id(ACCOUNT))])[0][0].u();
    let found = d.anchors.iter().find_map(|x| {
        m.query(e, FRONTEND, "thread_anchor", &[a(id(ACCOUNT)), s(x)])
            .first()
            .map(|r| r[1].clone())
    });
    let (thread, fresh) = match found {
        Some(t) => (t, false),
        None => (d.candidate.clone(), true),
    };
    let next = old + 1;
    let acct = || a(id(ACCOUNT));
    let mut calls = vec![begin(ACCOUNT, old, true)];
    if !d.sources.is_empty() {
        calls.push((
            "draft_attachments",
            vec![acct(), u(next), a(id(DEVICE)), arr(&d.sources)],
        ));
    }
    calls.push((
        "draft_create",
        vec![
            acct(),
            u(next),
            a(d.email.clone()),
            a(thread.clone()),
            a(V::B(fresh)),
            a(d.mailbox.clone()),
            a(d.blob.clone()),
            a(blob(&d.body)),
            u(d.body.len() as u64),
            a(sha(&d.body)),
            s(&d.message_id),
            u(caps.0),
            u(caps.1),
        ],
    ));
    calls.push((
        "receive_interpretations",
        vec![
            arr(&[id(ACCOUNT)]),
            a(d.email.clone()),
            a(d.blob.clone()),
            u(1),
            u(d.body.len() as u64),
            a(sha(&d.body)),
            u(20),
            a(blob(b"draft parts")),
            a(V::By(vec![9; 32])),
            a(bytes(0x7A, 32)),
        ],
    ));
    calls.push((
        "draft_receipt_add",
        vec![
            acct(),
            u(next),
            a(d.op.clone()),
            a(bytes(0xDD, 32)),
            a(d.email.clone()),
            a(d.blob.clone()),
            a(thread.clone()),
            a(d.mailbox.clone()),
            u(d.body.len() as u64),
            u(old),
        ],
    ));
    (thread, fresh, calls)
}

/// The model's state after PostgreSQL's publish of `d` into `thread`.
fn drafted_state(before: &State, d: &Draft, thread: &V, fresh: bool) -> State {
    let mut st = before.clone();
    let old = sequence_of(before);
    let next = old + 1;
    let len = d.body.len() as u64;
    add(&mut st, "d2_blob_ids", 1, vec![d.blob.clone()]);
    add(
        &mut st,
        "d2_blobs",
        1,
        vec![
            d.blob.clone(),
            V::U(len),
            sha(&d.body),
            V::T(NOW),
            V::U(next),
            blob(&d.body),
        ],
    );
    if fresh {
        add(&mut st, "d2_threads", 1, vec![thread.clone(), V::U(next)]);
    } else {
        set(&mut st, "d2_threads", thread, 1, V::U(next));
    }
    let mut email = vec![
        d.email.clone(),
        d.blob.clone(),
        thread.clone(),
        V::T(NOW),
        V::U(2),
    ];
    email.extend([V::N, V::N, V::N, V::N, V::N, V::N, V::N, V::U(next)]);
    add(&mut st, "d2_emails", 1, email);
    add(
        &mut st,
        "dump_memberships",
        2,
        vec![d.email.clone(), d.mailbox.clone(), V::U(next)],
    );
    for k in ["$draft", "$seen"] {
        add(
            &mut st,
            "dump_keywords",
            2,
            vec![d.email.clone(), txt(k), V::U(next)],
        );
    }
    add(
        &mut st,
        "d2_anchors",
        2,
        vec![txt(&d.message_id), d.email.clone(), V::U(next)],
    );
    set(&mut st, "d2_mailboxes", &d.mailbox, 6, V::U(next));
    for row in [
        vec![V::U(next), V::U(0), V::U(3), V::U(1), d.email.clone()],
        vec![
            V::U(next),
            V::U(1),
            V::U(2),
            V::U(if fresh { 1 } else { 2 }),
            thread.clone(),
        ],
        vec![V::U(next), V::U(2), V::U(1), V::U(2), d.mailbox.clone()],
    ] {
        add(&mut st, "dump_changes", 2, row);
    }
    let usage = &mut st.get_mut("d2_usage").unwrap()[0];
    usage[0] = V::U(usage[0].u() + len);
    usage[1] = V::U(usage[1].u() + 1);
    st.get_mut("d2_account").unwrap()[0][0] = V::U(next);
    add(
        &mut st,
        "d2_interpretations",
        1,
        vec![
            d.blob.clone(),
            V::U(1),
            V::U(len),
            sha(&d.body),
            V::U(20),
            blob(b"draft parts"),
            V::By(vec![9; 32]),
            bytes(0x7A, 32),
        ],
    );
    add(
        &mut st,
        "d4_draft_receipts",
        1,
        vec![
            d.op.clone(),
            bytes(0xDD, 32),
            d.email.clone(),
            d.blob.clone(),
            thread.clone(),
            d.mailbox.clone(),
            V::U(len),
            V::T(NOW),
            V::U(old),
            V::U(next),
        ],
    );
    st
}

/// One draft Txn with its body and part table uploaded.
fn send_draft(
    m: &mut Mta<'_>,
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    d: &Draft,
    calls: &[(&str, Vec<A>)],
) -> End {
    let tickets = [upload(db, &d.body), upload(db, b"draft parts")];
    let ups: Vec<Upload<'_>> = tickets
        .iter()
        .map(|tk| Upload {
            add: tk.add(),
            trigrams: None,
        })
        .collect();
    m.txn_op(e, FRONTEND, [0; 16], calls, &ups)
}

/// Account 1's usage and an anchor of email 1 (thread 50).
fn draft_world(m: &mut Mta<'_>, e: &mut Eng<'_>) {
    ok(m.txn(
        e,
        OWNER,
        &[
            ("seed_usage", vec![a(id(ACCOUNT)), u(100), u(6), u(0), u(0)]),
            ("s2_anchor", vec![a(id(ACCOUNT)), s("<a@x>"), a(id(1))]),
        ],
    ));
}

#[test]
fn a_draft_is_created_as_postgres_creates_it() {
    with_clock(64, |m, db, e, _| {
        draft_world(m, e);
        // A reply: its In-Reply-To names email 1's anchor, so the draft
        // joins thread 50.
        let mut reply = draft(1);
        reply.anchors = vec!["<none@x>".into(), "<a@x>".into()];
        let before = state(m, e, ACCOUNT);
        let (thread, fresh, calls) = plan_draft(m, e, &reply, (BODY_CAP, BLOB_CAP));
        assert_eq!((&thread, fresh), (&id(50), false));
        assert_eq!(
            ok(send_draft(m, db, e, &reply, &calls)),
            [vec![V::U(11)], vec![V::T(NOW)]]
        );
        assert_eq!(
            state(m, e, ACCOUNT),
            drafted_state(&before, &reply, &thread, false)
        );
        // Its receipt, as receipt() reads it.
        assert_eq!(
            m.query(
                e,
                FRONTEND,
                "draft_receipt",
                &[a(id(ACCOUNT)), a(reply.op.clone())]
            ),
            vec![vec![
                bytes(0xDD, 32),
                reply.email.clone(),
                reply.blob.clone(),
                id(50),
                id(DRAFTS),
                V::U(reply.body.len() as u64),
                V::T(NOW),
                V::U(10),
                V::U(11),
            ]]
        );
        // A new conversation: no anchor found, a new thread.
        let mut fresh_draft = draft(2);
        fresh_draft.anchors = vec!["<none@x>".into()];
        let before = state(m, e, ACCOUNT);
        let (thread, fresh, calls) = plan_draft(m, e, &fresh_draft, (BODY_CAP, BLOB_CAP));
        assert_eq!((&thread, fresh), (&fresh_draft.candidate, true));
        ok(send_draft(m, db, e, &fresh_draft, &calls));
        assert_eq!(
            state(m, e, ACCOUNT),
            drafted_state(&before, &fresh_draft, &thread, true)
        );
        // The draft is a thread's anchor for a later reply.
        let mut later = draft(3);
        later.anchors = vec!["<d2@x>".into()];
        let (thread, fresh, _) = plan_draft(m, e, &later, (BODY_CAP, BLOB_CAP));
        assert_eq!((thread, fresh), (fresh_draft.candidate.clone(), false));
    });
}

#[test]
fn a_draft_s_guards_refuse_and_apply_nothing() {
    with_clock(64, |m, db, e, _| {
        draft_world(m, e);
        ok(m.txn(
            e,
            OWNER,
            &[
                (
                    "s2_change",
                    vec![a(id(ACCOUNT)), u(9), u(0), u(3), u(3), a(id(0x9E))],
                ),
                (
                    "s2_change",
                    vec![a(id(ACCOUNT)), u(9), u(1), u(2), u(3), a(id(0x8E))],
                ),
            ],
        ));
        let len = draft(1).body.len() as u64;
        let create = |calls: &[(&'static str, Vec<A>)]| {
            calls.iter().position(|c| c.0 == "draft_create").unwrap() as u16
        };
        let before = state(m, e, ACCOUNT);
        // (what, the draft, (body cap, blob cap), the refusal's call
        // name and code)
        type Case = (&'static str, Draft, (u64, u64), &'static str, &'static str);
        let with = |f: &dyn Fn(&mut Draft)| {
            let mut d = draft(1);
            f(&mut d);
            d
        };
        let cases: Vec<Case> = vec![
            (
                "no mailbox",
                with(&|d| d.mailbox = id(0x5F)),
                (BODY_CAP, BLOB_CAP),
                "draft_create",
                "missing",
            ),
            (
                "a used email id",
                with(&|d| d.email = id(2)),
                (BODY_CAP, BLOB_CAP),
                "draft_create",
                "conflict",
            ),
            (
                "a destroyed email's id",
                with(&|d| d.email = id(0x9E)),
                (BODY_CAP, BLOB_CAP),
                "draft_create",
                "conflict",
            ),
            (
                "a used thread id",
                with(&|d| d.candidate = id(51)),
                (BODY_CAP, BLOB_CAP),
                "draft_create",
                "conflict",
            ),
            (
                "a destroyed thread's id",
                with(&|d| d.candidate = id(0x8E)),
                (BODY_CAP, BLOB_CAP),
                "draft_create",
                "conflict",
            ),
            (
                "a used blob id",
                with(&|d| d.blob = id(3)),
                (BODY_CAP, BLOB_CAP),
                "draft_create",
                "conflict",
            ),
            (
                "a byte past the body quota",
                draft(1),
                (100 + len - 1, BLOB_CAP),
                "draft_create",
                "quota",
            ),
            (
                "the blob quota reached",
                draft(1),
                (BODY_CAP, 6),
                "draft_create",
                "quota",
            ),
        ];
        for (what, d, caps, at, code) in cases {
            let (_, _, calls) = plan_draft(m, e, &d, caps);
            let call = calls.iter().position(|c| c.0 == at).unwrap() as u16;
            assert_eq!(
                send_draft(m, db, e, &d, &calls),
                refused_at(m, call, code),
                "{what}"
            );
            assert_eq!(state(m, e, ACCOUNT), before, "{what}");
        }
        // An existing thread gone since: Integrity.
        let mut gone = draft(1);
        gone.anchors = vec!["<a@x>".into()];
        let (_, _, mut calls) = plan_draft(m, e, &gone, (BODY_CAP, BLOB_CAP));
        let at = create(&calls);
        calls[at as usize].1[3] = a(id(0x5E));
        assert_eq!(
            send_draft(m, db, e, &gone, &calls),
            refused_at(m, at, "integrity")
        );
        // Stale: a write after another publication.
        let (_, _, mut calls) = plan_draft(m, e, &draft(1), (BODY_CAP, BLOB_CAP));
        calls.remove(0);
        assert_eq!(
            send_draft(m, db, e, &draft(1), &calls),
            refused_at(m, 0, "stale")
        );
        // A receipt not one past its old sequence.
        let (_, _, mut calls) = plan_draft(m, e, &draft(1), (BODY_CAP, BLOB_CAP));
        let last = calls.len() - 1;
        calls[last].1[9] = u(11);
        assert_eq!(
            send_draft(m, db, e, &draft(1), &calls),
            refused_at(m, last as u16, "integrity")
        );
        assert_eq!(state(m, e, ACCOUNT), before);
        // The body quota reached exactly, and the blob count one under its
        // cap, commit.
        let (_, _, calls) = plan_draft(m, e, &draft(1), (100 + len, 7));
        ok(send_draft(m, db, e, &draft(1), &calls));
        // admit()'s exception: a charge of 0 bytes passes over its cap.
        let mut empty = draft(4);
        empty.body = vec![];
        let (_, _, calls) = plan_draft(m, e, &empty, (0, BLOB_CAP));
        ok(send_draft(m, db, e, &empty, &calls));
    });
}

#[test]
fn draft_receipts_sweep_one_page() {
    with_clock(64, |m, db, e, _| {
        draft_world(m, e);
        for (age, range) in [
            (60_000, 0..512),
            (60_000, 512..1024),
            (60_001, 1024..1088),
            (60_002, 1088..1089),
        ] {
            let ops = A::Arr(range.map(|n| nid(0xEE, n)).collect());
            ok(m.txn(
                e,
                OWNER,
                &[("s4_draft_receipts", vec![a(id(ACCOUNT)), t(NOW - age), ops])],
            ));
        }
        let d = draft(1);
        let (_, _, calls) = plan_draft(m, e, &d, (BODY_CAP, BLOB_CAP));
        ok(send_draft(m, db, e, &d, &calls));
        let left = m.all(e, OWNER, "d4_draft_receipts", &[a(id(ACCOUNT))]);
        assert_eq!(left.len(), 1026);
        let at = |age| left.iter().filter(|r| r[7] == V::T(NOW - age)).count();
        assert_eq!(at(60_000), 1024);
        assert_eq!(at(60_001), 1);
        assert_eq!(at(0), 1);
        let d = draft(2);
        let (_, _, calls) = plan_draft(m, e, &d, (BODY_CAP, BLOB_CAP));
        ok(send_draft(m, db, e, &d, &calls));
        let left = m.all(e, OWNER, "d4_draft_receipts", &[a(id(ACCOUNT))]);
        let at = |age| left.iter().filter(|r| r[7] == V::T(NOW - age)).count();
        assert_eq!(at(60_001), 0);
        assert_eq!(at(60_000), 1024);
    });
}

/// publish's attachment check: a source blob is the draft's when an
/// email or a submission references it, or the presenting device's
/// lease of it is unexpired at the clock.
#[test]
fn a_draft_s_attachments_are_authorized_as_postgres_authorizes_them() {
    with_clock(64, |m, db, e, _| {
        draft_world(m, e);
        let body: &[u8] = b"attachment";
        let other = id(0x31);
        // (number, by email, by submission, lease)
        let spec: Vec<Spec> = vec![
            (1, true, false, None),
            (2, false, true, None),
            (3, false, false, Some((id(DEVICE), NOW + 1))),
            (4, false, false, Some((id(DEVICE), NOW))),
            (5, false, false, Some((other.clone(), NOW + 1000))),
            (6, false, false, Some((id(DEVICE), NOW - 1))),
            (7, false, false, None),
        ];
        let mut world = vec![];
        for (n, by_email, by_submission, lease) in spec {
            let x = nid(0xB1, n);
            plain_blob(m, db, e, ACCOUNT, &x, body);
            if by_email {
                emails(m, e, ACCOUNT, &x, &nid(0x70, n), 1, 1, &[nid(0xE1, n)]);
            }
            if by_submission {
                ok(m.txn(
                    e,
                    OWNER,
                    &[(
                        "s4_submissions",
                        vec![
                            a(id(ACCOUNT)),
                            a(id(0x99)),
                            a(x.clone()),
                            t(1),
                            arr(&[nid(0x51, n)]),
                        ],
                    )],
                ));
            }
            if let Some((owner, expires)) = &lease {
                ok(m.txn(
                    e,
                    OWNER,
                    &[(
                        "s4_leases",
                        vec![
                            a(id(ACCOUNT)),
                            a(owner.clone()),
                            t(*expires),
                            arr(std::slice::from_ref(&x)),
                        ],
                    )],
                ));
            }
            world.push(Observe {
                id: x,
                by_email,
                by_submission,
                lease,
            });
        }
        let before = state(m, e, ACCOUNT);
        let mut asked: Vec<V> = world.iter().map(|b| b.id.clone()).collect();
        asked.push(nid(0xB1, 8));
        let (yes, no): (Vec<V>, Vec<V>) = asked
            .iter()
            .cloned()
            .partition(|x| pg_observe(&world, x, &id(DEVICE), NOW) != Observed::Missing);
        assert_eq!(yes, [nid(0xB1, 1), nid(0xB1, 2), nid(0xB1, 3)]);
        for x in &no {
            let mut d = draft(1);
            d.sources = vec![x.clone()];
            let (_, _, calls) = plan_draft(m, e, &d, (BODY_CAP, BLOB_CAP));
            assert_eq!(
                send_draft(m, db, e, &d, &calls),
                refused_at(m, 1, "missing"),
                "{x:?}"
            );
            assert_eq!(state(m, e, ACCOUNT), before, "{x:?}");
        }
        for (k, x) in yes.iter().enumerate() {
            let mut d = draft(5 + k as u8);
            d.sources = vec![x.clone()];
            let (_, _, calls) = plan_draft(m, e, &d, (BODY_CAP, BLOB_CAP));
            assert!(
                matches!(send_draft(m, db, e, &d, &calls), End::Committed(_)),
                "{x:?}"
            );
        }
        // The three authorized together, in one call.
        let mut d = draft(2);
        d.sources = vec![nid(0xB1, 1), nid(0xB1, 2), nid(0xB1, 3)];
        let (_, _, calls) = plan_draft(m, e, &d, (BODY_CAP, BLOB_CAP));
        assert!(matches!(
            send_draft(m, db, e, &d, &calls),
            End::Committed(_)
        ));
    });
}

// ---- Email/set filing ----------------------------------------------------------

/// filing::apply over the account's rows: (the results byte, whether
/// the sequence advances), and the rows it writes into `st` at
/// old + 1. 1 is Updated, 2 NotFound, 3 InvalidMailbox, as
/// publish_record's.
fn pg_filing(st: &mut State, email: &V, movement: Option<(&V, &V)>) -> (u8, bool) {
    let old = sequence_of(st);
    let next = old + 1;
    if !st["d2_emails"].iter().any(|r| &r[0] == email) {
        return (2, false);
    }
    let has = |st: &State, k: &str| {
        st["dump_keywords"]
            .iter()
            .any(|r| &r[0] == email && r[1] == txt(k))
    };
    let (draft, seen) = (has(st, "$draft"), has(st, "$seen"));
    let unread_changes = draft && !seen;
    let held: Vec<V> = st["dump_memberships"]
        .iter()
        .filter(|r| &r[0] == email)
        .map(|r| r[1].clone())
        .collect();
    let mut mailboxes: Vec<V> = if unread_changes { held.clone() } else { vec![] };
    let mut insert_destination = false;
    if let Some((source, destination)) = movement {
        let exists = st["d2_mailboxes"].iter().any(|r| &r[0] == destination);
        if !exists || !held.contains(source) {
            return (3, false);
        }
        if !unread_changes {
            mailboxes.push(source.clone());
        }
        insert_destination = !held.contains(destination);
        if insert_destination {
            mailboxes.push(destination.clone());
        }
    }
    if !draft && mailboxes.is_empty() {
        return (1, false);
    }
    if let Some((source, destination)) = movement {
        st.get_mut("dump_memberships")
            .unwrap()
            .retain(|r| !(&r[0] == email && &r[1] == source));
        if insert_destination {
            add(
                st,
                "dump_memberships",
                2,
                vec![email.clone(), destination.clone(), V::U(next)],
            );
        }
    }
    if draft {
        st.get_mut("dump_keywords")
            .unwrap()
            .retain(|r| !(&r[0] == email && r[1] == txt("$draft")));
    }
    set(st, "d2_emails", email, 12, V::U(next));
    add(
        st,
        "dump_changes",
        2,
        vec![V::U(next), V::U(0), V::U(3), V::U(2), email.clone()],
    );
    // row_number() OVER (ORDER BY id) of the updated mailboxes.
    mailboxes.sort();
    for (n, b) in mailboxes.iter().enumerate() {
        set(st, "d2_mailboxes", b, 6, V::U(next));
        add(
            st,
            "dump_changes",
            2,
            vec![V::U(next), V::U(n as u64 + 1), V::U(1), V::U(2), b.clone()],
        );
    }
    st.get_mut("d2_account").unwrap()[0][0] = V::U(next);
    (1, true)
}

/// td-mta's port: the reads in one snapshot decide as apply does,
/// then one Txn of 4a's statements.
fn plan_filing(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    op: &V,
    email: &V,
    movement: Option<(&V, &V)>,
) -> (u8, Vec<(&'static str, Vec<A>)>) {
    let acct = || a(id(ACCOUNT));
    let old = m.query(e, FRONTEND, "account_state", &[acct()])[0][0].u();
    let one = || arr(std::slice::from_ref(email));
    let receipt = |next: u64, result: u8| {
        (
            "flag_receipt_add",
            vec![
                acct(),
                u(next),
                a(op.clone()),
                a(bytes(0xF1, 32)),
                u(old),
                a(V::By(vec![result])),
            ],
        )
    };
    let quiet = |result: u8| {
        (
            result,
            vec![begin(ACCOUNT, old, false), receipt(old, result)],
        )
    };
    if m.query(e, FRONTEND, "emails_changed", &[acct(), one()])
        .is_empty()
    {
        return quiet(2);
    }
    let words = m.query(e, FRONTEND, "filing_keywords", &[acct(), a(email.clone())]);
    let has = |k: &str| words.iter().any(|r| r[0] == txt(k));
    let (draft, seen) = (has("$draft"), has("$seen"));
    let unread_changes = draft && !seen;
    let held: Vec<V> = m
        .query(e, FRONTEND, "email_memberships", &[acct(), one()])
        .into_iter()
        .map(|r| r[1].clone())
        .collect();
    let mut touched: Vec<V> = if unread_changes { held.clone() } else { vec![] };
    let mut insert_destination = false;
    if let Some((source, destination)) = movement {
        let target = m.query(
            e,
            FRONTEND,
            "mailbox_rows",
            &[acct(), arr(std::slice::from_ref(destination))],
        );
        if target.is_empty() || !held.contains(source) {
            return quiet(3);
        }
        if !unread_changes {
            touched.push(source.clone());
        }
        insert_destination = !held.contains(destination);
        if insert_destination {
            touched.push(destination.clone());
        }
    }
    if !draft && touched.is_empty() {
        return quiet(1);
    }
    let next = old + 1;
    let mut calls = vec![begin(ACCOUNT, old, true)];
    if let Some((source, destination)) = movement {
        calls.push((
            "memberships_remove",
            vec![acct(), u(next), a(source.clone()), one()],
        ));
        if insert_destination {
            calls.push((
                "memberships_add",
                vec![acct(), u(next), a(destination.clone()), one()],
            ));
        }
    }
    if draft {
        calls.push(("keywords_remove", vec![acct(), u(next), s("$draft"), one()]));
    }
    calls.push(("emails_touch", vec![acct(), u(next), one()]));
    if !touched.is_empty() {
        touched.sort();
        calls.push((
            "mailboxes_touch",
            vec![acct(), u(next), u(1), arr(&touched)],
        ));
    }
    calls.push(receipt(next, 1));
    (1, calls)
}

#[test]
fn filing_is_postgres_s_from_4a_s_statements() {
    with_clock(64, |m, _, e, _| {
        // Email 4: a draft already read; email 6: an unread draft whose
        // 300 other keywords sort before `$draft`, past a page of 257.
        let ahead: Vec<V> = (0..300).map(|n| txt(&format!("!k{n:03}"))).collect();
        ok(m.txn(
            e,
            OWNER,
            &[("s2_keywords", vec![a(id(ACCOUNT)), a(id(6)), arr(&ahead)])],
        ));
        ok(m.txn(
            e,
            OWNER,
            &[
                (
                    "s2_keywords",
                    vec![
                        a(id(ACCOUNT)),
                        a(id(4)),
                        arr(&[txt("$draft"), txt("$seen")]),
                    ],
                ),
                (
                    "s2_keywords",
                    vec![a(id(ACCOUNT)), a(id(6)), arr(&[txt("$draft")])],
                ),
            ],
        ));
        let (inbox, archive, drafts) = (id(INBOX), id(ARCHIVE), id(DRAFTS));
        let absent = id(0x5F);
        let cases: Vec<(&str, V, Movement<'_>, u8, bool)> = vec![
            ("a move", id(1), Some((&inbox, &archive)), 1, true),
            (
                "into a mailbox it holds",
                id(3),
                Some((&inbox, &archive)),
                1,
                true,
            ),
            (
                "an unread draft's move",
                id(5),
                Some((&drafts, &inbox)),
                1,
                true,
            ),
            ("a read draft kept in place", id(4), None, 1, true),
            ("an unread draft kept in place", id(6), None, 1, true),
            (
                "from a mailbox into itself",
                id(2),
                Some((&inbox, &inbox)),
                1,
                true,
            ),
            ("no email", id(99), None, 2, false),
            (
                "from a mailbox it is not in",
                id(1),
                Some((&inbox, &drafts)),
                3,
                false,
            ),
            (
                "into no mailbox",
                id(3),
                Some((&archive, &absent)),
                3,
                false,
            ),
            ("nothing to do", id(1), None, 1, false),
        ];
        for (n, (what, email, movement, result, advances)) in cases.into_iter().enumerate() {
            let op = nid(0xF0, n as u16);
            let before = state(m, e, ACCOUNT);
            let mut want = before.clone();
            assert_eq!(
                pg_filing(&mut want, &email, movement),
                (result, advances),
                "{what}"
            );
            let old = sequence_of(&before);
            let next = sequence_of(&want);
            add(
                &mut want,
                "dump_flag_receipts",
                1,
                vec![
                    op.clone(),
                    bytes(0xF1, 32),
                    V::U(old),
                    V::U(next),
                    V::By(vec![result]),
                    V::T(NOW),
                ],
            );
            let (got, calls) = plan_filing(m, e, &op, &email, movement);
            assert_eq!(got, result, "{what}");
            assert_eq!(ok(m.txn(e, FRONTEND, &calls)), [vec![V::U(next)]], "{what}");
            assert_eq!(state(m, e, ACCOUNT), want, "{what}");
        }
        // A source membership gone since the snapshot: Integrity, the
        // Txn undone.
        let before = state(m, e, ACCOUNT);
        let (_, mut calls) = plan_filing(m, e, &id(0xF9), &id(3), Some((&archive, &inbox)));
        assert_eq!(calls[1].0, "memberships_remove");
        calls[1].1[2] = a(id(EMPTY));
        assert_eq!(m.txn(e, FRONTEND, &calls), refused_at(m, 1, "integrity"));
        assert_eq!(state(m, e, ACCOUNT), before);
    });
}
