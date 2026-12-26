//! Slice 4d's second part: the upload publication and lease
//! reclamation, submission receipts, queue expiry, EmailSubmission/set's
//! cancel, retention and failure notices, each held to a model written
//! from the PostgreSQL code it replaces.

use super::exec::*;
use super::hard::SEED2;
use super::queue::SEED5;
use super::statements::*;
use td_db_server::exec::Upload;

const SEED6: &str = "
command s6_usage(account bytes(16), body u64, blobs u64, upload u64,
                 queue u64, submissions u64) for owner {
    insert account_usage (account, body_bytes, blob_count, upload_bytes,
            queue_bytes, queue_submissions)
        values ($account, $body, $blobs, $upload, $queue, $submissions)
        on conflict update set body_bytes = $body, blob_count = $blobs,
            upload_bytes = $upload, queue_bytes = $queue,
            queue_submissions = $submissions;
}
command s6_blobs(account bytes(16), length u64, body blob,
                 ids [bytes(16); 256]) for owner {
    for x in $ids {
        insert blob_ids (account, id) values ($account, x);
        insert blobs (account, id, length, digest, created_at, changed, body)
            values ($account, x, $length,
                x'5555555555555555555555555555555555555555555555555555555555555555',
                0, 5, $body);
    }
}
command s6_leases(account bytes(16), expires time, ids [bytes(16); 256])
        for owner {
    for x in $ids {
        insert leases (account, blob_id, device_id, expires_at, uses, changed)
            values ($account, x, x'1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e',
                $expires, 1, 5);
    }
}
command s6_upload_receipts(account bytes(16), at time, ids [bytes(16); 1024])
        for owner {
    for x in $ids {
        insert upload_receipts (account, operation, request_digest, blob_id,
                length, created_at, expires_at, old_sequence, new_sequence)
            values ($account, x,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                x, 1, $at, $at, 1, 2);
    }
}
command s6_submission_receipts(account bytes(16), submission bytes(16),
                               send time, ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert submission_receipts (account, operation, request_digest,
                submission_id, blob_id, length, send_at, expires_at,
                old_sequence, new_sequence)
            values ($account, x,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                $submission, x, 1, $send, $send, 1, 2);
    }
}
command s6_cancel_receipts(account bytes(16), submission bytes(16),
                           created time, ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert submission_cancel_receipts (account, operation, request_digest,
                submission_id, recipient_count, changed_count, completed_at,
                old_sequence, new_sequence, created_at)
            values ($account, x,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                $submission, 1, 0, 0, 1, 1, $created);
    }
}
command s6_expiry_receipt(account bytes(16), operation bytes(16),
                          submission bytes(16), published time) for owner {
    insert submission_expiry_receipts (account, operation, request_digest,
            submission_id, recipient_count, cutoff_at, published_at,
            old_sequence, new_sequence)
        values ($account, $operation,
            x'8888888888888888888888888888888888888888888888888888888888888888',
            $submission, 1, 0, $published, 1, 2);
}
command s6_progress(published time?) for owner {
    insert queue_expiry_progress (singleton, published_at)
        values (true, $published)
        on conflict update set published_at = $published;
}
command s6_noticed(account bytes(16), completed time?, notification u8,
                   ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert submissions (account, id, email_id, thread_id, identity_id,
                transmitted_blob_id, reverse_path, send_at, expires_at,
                recipient_count, completed_at, notification,
                notification_email_id, changed)
            values ($account, x, x, x, x, x'01010101010101010101010101010101',
                'me@example.org', 0, 99999999999, 1, $completed,
                $notification,
                case when $notification = 2 then x else null end, 5);
        insert submission_routes (account, submission_id, submitting_profile,
                route_name, destination)
            values ($account, x, 'default', 'smtp',
                x'd0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0');
    }
}
command s6_replies(account bytes(16), submission bytes(16), ordinal u32,
                   rcpt text(4096)?, data text(4096)?, diagnostic text(512))
        for owner {
    update recipients set rcpt_reply = $rcpt, data_reply = $data,
            diagnostic = $diagnostic
        where account = $account and submission_id = $submission
            and ordinal = $ordinal;
}
query d6_leases(account bytes(16)) for owner {
    select blob_id, device_id, expires_at, uses, changed from leases
    where account = $account order by key limit 4096
}
query d6_upload_receipts(account bytes(16)) for owner {
    select operation, request_digest, blob_id, length, created_at, expires_at,
        old_sequence, new_sequence
    from upload_receipts where account = $account order by key limit 4096
}
query d6_submission_receipts(account bytes(16)) for owner {
    select operation, request_digest, submission_id, blob_id, length, send_at,
        expires_at, old_sequence, new_sequence
    from submission_receipts where account = $account order by key limit 4096
}
query d6_cancel_receipts(account bytes(16)) for owner {
    select operation, request_digest, submission_id, recipient_count,
        changed_count, completed_at, old_sequence, new_sequence, created_at
    from submission_cancel_receipts where account = $account
    order by key limit 4096
}
query d6_expiry_receipts(account bytes(16)) for owner {
    select operation, request_digest, submission_id, recipient_count,
        cutoff_at, published_at, old_sequence, new_sequence
    from submission_expiry_receipts where account = $account
    order by key limit 4096
}
query d6_progress() for owner {
    select published_at from queue_expiry_progress order by key limit 2
}
query d6_submissions(account bytes(16)) for owner {
    select id, completed_at, notification, notification_email_id, changed
    from submissions where account = $account order by key limit 4096
}
query d6_routes(account bytes(16)) for owner {
    select submission_id from submission_routes where account = $account
    order by key limit 4096
}
query d6_all_recipients(account bytes(16)) for owner {
    select submission_id, ordinal, state, uncertain, attempt_id,
        attempt_count, last_attempt_at, phase, next_attempt_at, rcpt_reply,
        data_reply, reason, diagnostic, changed
    from recipients where account = $account order by key limit 4096
}
";

/// The test schema: td-mta's, 4a's and 4d's seeding statements, these.
fn source() -> String {
    format!("{}{SEED}{SEED2}{SEED5}{SEED6}", crate::SCHEMA)
}

fn with_world(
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

/// One call of a Txn.
type Call = (&'static str, Vec<A>);

const ROUTE: &str = "smtp";
const DEST: u8 = 0xD0;
const BOOT: u8 = 0xA1;
const OPER: u8 = 0xA2;
const SUB: u8 = 0x90;
const ATT: u8 = 0xAB;
const LATE: i64 = NOW + 10_000_000;
const TTL: i64 = 86_400_000;
const LIFETIME: i64 = 432_000_000;
const BODY: &[u8] = b"body";

fn acct() -> A {
    a(id(ACCOUNT))
}

fn dest(n: u8) -> V {
    bytes(n, 32)
}

fn digest(n: u8) -> V {
    bytes(n, 32)
}

fn enc(ordinals: &[u32]) -> V {
    V::By(ordinals.iter().flat_map(|o| o.to_be_bytes()).collect())
}

fn body() -> V {
    V::Blob(td_db::checksum::sha256(BODY))
}

/// 16-byte ids from a number: two big-endian bytes, then `tag`.
fn nid(n: u16, tag: u8) -> V {
    let mut v = vec![tag; 16];
    v[0] = (n >> 8) as u8;
    v[1] = n as u8;
    V::By(v)
}

fn nids(range: std::ops::Range<u16>, tag: u8) -> A {
    A::Arr(range.map(|n| nid(n, tag)).collect())
}

fn dump(m: &mut Mta<'_>, e: &Eng<'_>, name: &str) -> Vec<Vec<V>> {
    m.query(e, OWNER, name, &[acct()])
}

fn ids_of(vs: &[V]) -> A {
    A::Arr(vs.to_vec())
}

/// A Txn whose calls may name BODY's upload.
fn txn_up(m: &mut Mta<'_>, e: &mut Eng<'_>, db: &SDb<'_>, role: &str, calls: &[Call]) -> End {
    let tk = upload(db, BODY);
    let up = [Upload {
        add: tk.add(),
        trigrams: None,
    }];
    m.txn_op(e, role, [0; 16], calls, &up)
}

fn usage(body: u64, blobs: u64, upload: u64, queue: u64, subs: u64) -> Call {
    (
        "s6_usage",
        vec![acct(), u(body), u(blobs), u(upload), u(queue), u(subs)],
    )
}

fn blobs(length: u64, ids: A) -> Call {
    ("s6_blobs", vec![acct(), u(length), a(body()), ids])
}

/// 4a's publish_begin for the fixture's device.
fn begin_front(old: u64, advance: bool) -> Call {
    (
        "publish_begin",
        vec![
            acct(),
            u(old),
            a(V::B(advance)),
            u(1),
            a(id(VERSION)),
            a(id(DEVICE)),
        ],
    )
}

fn relay_begin(old: u64, at: i64) -> Call {
    begin_reserved(old, at, None)
}

/// relay_begin naming the attempt whose final reservation the Txn
/// consumes, if any.
fn begin_reserved(old: u64, at: i64, reserved: Option<u8>) -> Call {
    (
        "relay_begin",
        vec![
            acct(),
            u(old),
            s(ROUTE),
            a(dest(DEST)),
            u(1),
            a(id(VERSION)),
            u(1),
            a(id(BOOT)),
            a(id(OPER)),
            t(at),
            reserved.map_or(null(), |x| a(id(x))),
        ],
    )
}

fn relay_hold(at: i64) -> Call {
    (
        "relay_hold",
        vec![
            acct(),
            s(ROUTE),
            a(dest(DEST)),
            u(1),
            a(id(VERSION)),
            u(1),
            a(id(BOOT)),
            a(id(OPER)),
            t(at),
        ],
    )
}

/// The owner of generation 1, its clock `last`, live until NOW + 30,000.
fn seed_owner(m: &mut Mta<'_>, e: &mut Eng<'_>, last: i64) {
    ok(m.txn(
        e,
        OWNER,
        &[(
            "seed_owner",
            vec![
                acct(),
                s(ROUTE),
                a(dest(DEST)),
                u(1),
                a(id(BOOT)),
                a(id(OPER)),
                t(last),
                t(NOW + 30_000),
            ],
        )],
    ));
}

/// s5_submission: `count` recipients, routed to ROUTE and DEST.
fn submission(n: V, count: u64, expires: i64, completed: Option<i64>, notification: u64) -> Call {
    (
        "s5_submission",
        vec![
            acct(),
            a(n),
            u(count),
            t(expires),
            completed.map_or(null(), t),
            u(notification),
        ],
    )
}

/// s5_recipient: (ordinal, state, uncertain, attempt, phase, next,
/// rcpt, reason).
#[allow(clippy::too_many_arguments)]
fn recipient(
    sub: V,
    ordinal: u64,
    state: u64,
    uncertain: bool,
    attempt: Option<u8>,
    phase: u64,
    next: Option<i64>,
    rcpt: Option<&str>,
    reason: u64,
) -> Call {
    (
        "s5_recipient",
        vec![
            acct(),
            a(sub),
            u(ordinal),
            u(state),
            a(V::B(uncertain)),
            attempt.map_or(null(), |x| a(id(x))),
            u(phase),
            next.map_or(null(), t),
            rcpt.map_or(null(), s),
            u(reason),
        ],
    )
}

fn attempt(n: u8, sub: V, generation: u64, active: bool) -> Call {
    (
        "s5_attempt",
        vec![
            acct(),
            a(id(n)),
            a(sub),
            s(ROUTE),
            u(generation),
            t(NOW - 100),
            a(enc(&[0])),
            a(V::B(active)),
        ],
    )
}

/// Every page of `name` as `role`, counting the cuts.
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

/// The tables the statements here may write, for "nothing applied".
fn world_state(m: &mut Mta<'_>, e: &Eng<'_>) -> Vec<Vec<Vec<V>>> {
    let mut out: Vec<Vec<Vec<V>>> = [
        "d2_account",
        "d2_usage",
        "d2_blobs",
        "d2_blob_ids",
        "d2_emails",
        "d2_threads",
        "d2_mailboxes",
        "d2_anchors",
        "dump_memberships",
        "d6_leases",
        "d6_upload_receipts",
        "d6_submission_receipts",
        "d6_cancel_receipts",
        "d6_expiry_receipts",
        "d6_submissions",
        "d6_routes",
        "d6_all_recipients",
        "d5_attempts",
        "d5_reservations",
        "d5_phase_receipts",
        "d5_rcpt_receipts",
        "d5_command_receipts",
        "d5_acceptance_receipts",
        "d5_refusal_receipts",
        "d5_recovery_receipts",
        "d5_health_receipts",
        "d5_changes",
    ]
    .iter()
    .map(|d| dump(m, e, d))
    .collect();
    out.push(m.query(e, OWNER, "d6_progress", &[]));
    out
}

/// Each case refuses as wanted and leaves the world as it was.
fn refusals(
    m: &mut Mta<'_>,
    e: &mut Eng<'_>,
    db: &SDb<'_>,
    role: &str,
    cases: Vec<(&str, Vec<Call>, End)>,
) {
    let before = world_state(m, e);
    for (what, calls, want) in cases {
        assert_eq!(txn_up(m, e, db, role, &calls), want, "{what}");
        assert_eq!(world_state(m, e), before, "{what}");
    }
}

fn with(mut calls: Vec<Call>, i: usize, call: Call) -> Vec<Call> {
    calls[i] = call;
    calls
}

fn arg(mut call: Call, i: usize, x: A) -> Call {
    call.1[i] = x;
    call
}

// ---- uploads ---------------------------------------------------------------

fn upload_call(next: u64, blob: u8, bytes: u64, caps: [u64; 3]) -> Call {
    (
        "upload_publish",
        vec![
            acct(),
            u(next),
            a(id(DEVICE)),
            a(id(blob)),
            a(body()),
            u(bytes),
            a(digest(0x77)),
            t(TTL),
            u(caps[0]),
            u(caps[1]),
            u(caps[2]),
        ],
    )
}

fn upload_receipt_call(next: u64, op: u8, blob: u8, length: u64, old: u64) -> Call {
    (
        "upload_receipt_add",
        vec![
            acct(),
            u(next),
            a(id(op)),
            a(digest(op)),
            a(id(blob)),
            u(length),
            u(old),
        ],
    )
}

/// publish()'s Txn: publish_begin, upload_publish and the receipt.
fn upload_txn(old: u64, op: u8, blob: u8, bytes: u64, caps: [u64; 3]) -> Vec<Call> {
    vec![
        begin_front(old, true),
        upload_call(old + 1, blob, bytes, caps),
        upload_receipt_call(old + 1, op, blob, bytes, old),
    ]
}

#[test]
fn an_upload_publishes_what_postgres_publishes() {
    with_world(48, |m, db, e, _| {
        ok(m.txn(e, OWNER, &[usage(1000, 10, 0, 0, 0)]));
        let q = |m: &Mta<'_>, n: &str| End::Refused(0, m.code(n));
        let at = |m: &Mta<'_>, call: u16, n: &str| End::Refused(call, m.code(n));
        let caps = [1500, 11, 500];
        let cases = vec![
            // admit(): each cap one short of the charge.
            (
                "the body cap one byte short",
                upload_txn(10, 0x61, 0x60, 500, [1499, 11, 500]),
                at(m, 1, "quota"),
            ),
            (
                "the blob count at its cap",
                upload_txn(10, 0x61, 0x60, 500, [1500, 10, 500]),
                at(m, 1, "quota"),
            ),
            (
                "the upload cap one byte short",
                upload_txn(10, 0x61, 0x60, 500, [1500, 11, 499]),
                at(m, 1, "quota"),
            ),
            // write_blob's ON CONFLICT DO NOTHING: an email's blob id.
            (
                "a used blob id",
                with(
                    upload_txn(10, 0x61, 0x60, 500, caps),
                    1,
                    upload_call(11, 1, 500, caps),
                ),
                at(m, 1, "conflict"),
            ),
            (
                "a stale sequence",
                with(
                    upload_txn(10, 0x61, 0x60, 500, caps),
                    0,
                    begin_front(9, true),
                ),
                q(m, "stale"),
            ),
            (
                "the receipt's old sequence not next - 1",
                with(
                    upload_txn(10, 0x61, 0x60, 500, caps),
                    2,
                    upload_receipt_call(11, 0x61, 0x60, 500, 9),
                ),
                at(m, 2, "integrity"),
            ),
            (
                "the receipt of a blob this Txn did not lease",
                with(
                    upload_txn(10, 0x61, 0x60, 500, caps),
                    2,
                    upload_receipt_call(11, 0x61, 0x62, 500, 10),
                ),
                at(m, 2, "integrity"),
            ),
            (
                "the writes without publish_begin",
                upload_txn(10, 0x61, 0x60, 500, caps)[1..].to_vec(),
                q(m, "stale"),
            ),
        ];
        refusals(m, e, db, FRONTEND, cases);
        // At every cap exactly it commits. PostgreSQL's publish: the
        // blob created at the admission's clock, the lease for the
        // device until created_at + ttl with three uses, the usage
        // [bytes, 1, bytes, 0, 0], the sequence, and the receipt.
        let got = ok(txn_up(
            m,
            e,
            db,
            FRONTEND,
            &upload_txn(10, 0x61, 0x60, 500, caps),
        ));
        assert_eq!(got, [vec![V::U(11)], vec![V::T(NOW), V::T(NOW + TTL)]]);
        assert_eq!(dump(m, e, "d2_account"), [vec![V::U(11), V::U(0)]]);
        assert_eq!(
            dump(m, e, "d2_usage"),
            [vec![V::U(1500), V::U(11), V::U(500), V::U(0), V::U(0)]]
        );
        let blob = dump(m, e, "d2_blobs")
            .into_iter()
            .find(|r| r[0] == id(0x60))
            .unwrap();
        assert_eq!(
            blob,
            [
                id(0x60),
                V::U(500),
                digest(0x77),
                V::T(NOW),
                V::U(11),
                body()
            ]
        );
        assert!(dump(m, e, "d2_blob_ids").contains(&vec![id(0x60)]));
        assert_eq!(
            dump(m, e, "d6_leases"),
            [vec![
                id(0x60),
                id(DEVICE),
                V::T(NOW + TTL),
                V::U(3),
                V::U(11)
            ]]
        );
        let receipt = [vec![
            digest(0x61),
            id(0x60),
            V::U(500),
            V::T(NOW),
            V::T(NOW + TTL),
            V::U(10),
            V::U(11),
        ]];
        assert_eq!(
            m.query(e, FRONTEND, "upload_receipt", &[acct(), a(id(0x61))]),
            receipt
        );
        // admit()'s exception: a charge of 0 bytes passes over full body
        // and upload caps; the blob count still binds, at its cap.
        assert_eq!(
            txn_up(
                m,
                e,
                db,
                FRONTEND,
                &upload_txn(11, 0x63, 0x64, 0, [0, 11, 0])
            ),
            at(m, 1, "quota")
        );
        ok(txn_up(
            m,
            e,
            db,
            FRONTEND,
            &upload_txn(11, 0x63, 0x64, 0, [0, 12, 0]),
        ));
        assert_eq!(
            dump(m, e, "d2_usage"),
            [vec![V::U(1500), V::U(12), V::U(500), V::U(0), V::U(0)]]
        );
    });
}

#[test]
fn upload_receipts_sweep_one_page() {
    with_world(48, |m, db, e, _| {
        ok(m.txn(e, OWNER, &[usage(0, 0, 0, 0, 0)]));
        let caps = [1 << 30, 1 << 20, 1 << 30];
        for (age, range) in [
            (60_000, 0..1024),
            (60_001, 1024..1088),
            (60_002, 1088..1089),
        ] {
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "s6_upload_receipts",
                    vec![acct(), t(NOW - age), nids(range, 0x31)],
                )],
            ));
        }
        ok(txn_up(
            m,
            e,
            db,
            FRONTEND,
            &upload_txn(10, 0x61, 0x60, 5, caps),
        ));
        let left = m.all(e, OWNER, "d6_upload_receipts", &[a(id(ACCOUNT))]);
        assert_eq!(left.len(), 1026);
        let at = |age| left.iter().filter(|r| r[4] == V::T(NOW - age)).count();
        assert_eq!(at(60_000), 1024);
        assert_eq!(at(60_001), 1);
        assert_eq!(at(0), 1);
        ok(txn_up(
            m,
            e,
            db,
            FRONTEND,
            &upload_txn(11, 0x62, 0x63, 5, caps),
        ));
        let left = m.all(e, OWNER, "d6_upload_receipts", &[a(id(ACCOUNT))]);
        let at = |age| left.iter().filter(|r| r[4] == V::T(NOW - age)).count();
        assert_eq!(at(60_001), 0);
        assert_eq!(at(60_000), 1024);
    });
}

// ---- lease reclamation -----------------------------------------------------

#[test]
fn lease_reclamation_is_postgres_s() {
    with_world(48, |m, db, e, _| {
        seed_owner(m, e, NOW - 10);
        // Blobs of 100 bytes: 0x70 nothing else reaches, 0x71 an
        // email's, 0x72 a submission's, 0x73 leased past the clock.
        ok(txn_up(
            m,
            e,
            db,
            OWNER,
            &[
                blobs(100, ids(&[0x70, 0x71, 0x72, 0x73])),
                usage(10_000, 20, 400, 100, 1),
                ("s6_leases", vec![acct(), t(NOW - 5), ids(&[0x70])]),
                ("s6_leases", vec![acct(), t(NOW), ids(&[0x71])]),
                ("s6_leases", vec![acct(), t(NOW - 1), ids(&[0x72])]),
                ("s6_leases", vec![acct(), t(NOW + 1), ids(&[0x73])]),
                (
                    "s2_emails",
                    vec![acct(), a(id(0x71)), a(id(0x50)), t(10), u(5), ids(&[0x7E])],
                ),
                submission(id(SUB), 1, LATE, None, 0),
                ("s2_retransmit", vec![acct(), a(id(SUB)), a(id(0x72))]),
            ],
        ));
        // reclaim's SELECT at the clock: `expires_at<=$2` takes 0x71 at
        // exactly the clock, ORDER BY expires_at, blob_id.
        let leases = m.query(e, RELAY, "expired_leases", &[acct(), t(NOW)]);
        assert_eq!(
            leases,
            [
                vec![id(0x70), V::T(NOW - 5), V::U(100)],
                vec![id(0x72), V::T(NOW - 1), V::U(100)],
                vec![id(0x71), V::T(NOW), V::U(100)],
            ]
        );
        let reclaim = |names: &[u8]| ("lease_reclaim", vec![acct(), ids(names)]);
        let integrity = End::Refused(1, m.code("integrity"));
        refusals(
            m,
            e,
            db,
            RELAY,
            vec![
                (
                    "a lease not yet expired",
                    vec![relay_hold(NOW), reclaim(&[0x70, 0x73])],
                    End::Refused(1, m.code("stale")),
                ),
                (
                    "a blob with no lease",
                    vec![relay_hold(NOW), reclaim(&[0x70, 0x7E])],
                    End::Refused(1, m.code("stale")),
                ),
            ],
        );
        // release()'s guards, the first blob's work undone with them:
        // upload bytes short of the second's length, and a retirement
        // that would leave body bytes below the queue's.
        ok(m.txn(e, OWNER, &[usage(10_000, 20, 150, 100, 1)]));
        refusals(
            m,
            e,
            db,
            RELAY,
            vec![(
                "upload bytes short of a length",
                vec![relay_hold(NOW), reclaim(&[0x70, 0x71])],
                integrity.clone(),
            )],
        );
        ok(m.txn(e, OWNER, &[usage(1_000, 20, 400, 950, 1)]));
        refusals(
            m,
            e,
            db,
            RELAY,
            vec![(
                "body bytes below the queue's after the retirement",
                vec![relay_hold(NOW), reclaim(&[0x72, 0x70])],
                integrity,
            )],
        );
        // reclaim: each lease deleted, its length out of upload_bytes,
        // and retire_blobs/release for the bodies nothing else reaches:
        // 0x70 only, its length and count out of body_bytes and
        // blob_count; blob_ids keeps every id.
        ok(m.txn(e, OWNER, &[usage(10_000, 20, 400, 100, 1)]));
        ok(m.txn(e, RELAY, &[relay_hold(NOW), reclaim(&[0x70, 0x72, 0x71])]));
        assert_eq!(
            dump(m, e, "d2_usage"),
            [vec![V::U(9_900), V::U(19), V::U(100), V::U(100), V::U(1)]]
        );
        assert_eq!(
            dump(m, e, "d6_leases"),
            [vec![
                id(0x73),
                bytes(0x1E, 16),
                V::T(NOW + 1),
                V::U(1),
                V::U(5)
            ]]
        );
        let held: Vec<V> = dump(m, e, "d2_blobs")
            .into_iter()
            .map(|r| r[0].clone())
            .collect();
        assert!(!held.contains(&id(0x70)));
        for kept in [0x71, 0x72, 0x73] {
            assert!(held.contains(&id(kept)), "{kept:x}");
        }
        assert!(dump(m, e, "d2_blob_ids").contains(&vec![id(0x70)]));
        // The frontend's refused upload commits its reclamation alone,
        // after publish_begin with `advance` false: the sequence kept.
        ok(txn_up(
            m,
            e,
            db,
            OWNER,
            &[
                blobs(100, ids(&[0x74])),
                ("s6_leases", vec![acct(), t(NOW - 2), ids(&[0x74])]),
            ],
        ));
        ok(m.txn(e, FRONTEND, &[begin_front(10, false), reclaim(&[0x74])]));
        assert_eq!(dump(m, e, "d2_account"), [vec![V::U(10), V::U(0)]]);
        assert_eq!(
            dump(m, e, "d2_usage"),
            [vec![V::U(9_800), V::U(18), V::U(0), V::U(100), V::U(1)]]
        );
    });
}

#[test]
fn expired_leases_are_the_oldest_64() {
    with_world(48, |m, db, e, _| {
        // 70 expired leases at 35 times, two a time, and one live:
        // LIMIT 64 of ORDER BY expires_at, blob_id.
        let all: Vec<V> = (0..71).map(|n| nid(n, 0x75)).collect();
        let mut calls = vec![blobs(7, ids_of(&all))];
        for (n, x) in all.iter().enumerate() {
            let at = if n == 70 {
                NOW + 1
            } else {
                NOW - 100 + (69 - n as i64) / 2
            };
            calls.push((
                "s6_leases",
                vec![acct(), t(at), ids_of(std::slice::from_ref(x))],
            ));
        }
        ok(txn_up(m, e, db, OWNER, &calls));
        let mut model: Vec<(i64, V)> = all[..70]
            .iter()
            .enumerate()
            .map(|(n, x)| (NOW - 100 + (69 - n as i64) / 2, x.clone()))
            .collect();
        model.sort();
        let want: Vec<Vec<V>> = model[..64]
            .iter()
            .map(|(at, x)| vec![x.clone(), V::T(*at), V::U(7)])
            .collect();
        assert_eq!(
            m.query(e, FRONTEND, "expired_leases", &[acct(), t(NOW)]),
            want
        );
    });
}

// ---- submission receipts ---------------------------------------------------

/// publish()'s Txn: publish_begin, the recipients, submission_publish and
/// the receipt.
fn submit(old: u64, op: u8, sub: u8, blob: u8, rcpts: &[&str]) -> Vec<Call> {
    let next = old + 1;
    vec![
        begin_front(old, true),
        (
            "recipients_add",
            vec![
                acct(),
                u(next),
                a(id(sub)),
                u(0),
                A::Arr(rcpts.iter().map(|r| txt(r)).collect()),
            ],
        ),
        (
            "submission_publish",
            vec![
                acct(),
                u(next),
                a(id(sub)),
                a(id(1)),
                a(id(50)),
                a(id(0x43)),
                a(id(blob)),
                a(body()),
                u(4),
                a(digest(0x77)),
                s("me@example.org"),
                s("default"),
                s(ROUTE),
                a(dest(DEST)),
                u(1 << 30),
                u(1 << 20),
                u(1 << 30),
                u(1 << 20),
            ],
        ),
        submission_receipt_call(next, op, sub, blob, old),
    ]
}

fn submission_receipt_call(next: u64, op: u8, sub: u8, blob: u8, old: u64) -> Call {
    (
        "submission_receipt_add",
        vec![
            acct(),
            u(next),
            a(id(op)),
            a(digest(op)),
            a(id(sub)),
            a(id(blob)),
            u(4),
            u(old),
        ],
    )
}

#[test]
fn submission_receipts_are_postgres_s() {
    with_world(48, |m, db, e, _| {
        ok(m.txn(e, OWNER, &[usage(0, 0, 0, 0, 0)]));
        let integrity = End::Refused(3, m.code("integrity"));
        refusals(
            m,
            e,
            db,
            FRONTEND,
            vec![
                (
                    "the receipt of another submission",
                    with(
                        submit(10, 0x61, 0x41, 0x42, &["a@x.org"]),
                        3,
                        submission_receipt_call(11, 0x61, 0x44, 0x42, 10),
                    ),
                    integrity.clone(),
                ),
                (
                    "the receipt of another blob",
                    with(
                        submit(10, 0x61, 0x41, 0x42, &["a@x.org"]),
                        3,
                        submission_receipt_call(11, 0x61, 0x41, 0x45, 10),
                    ),
                    integrity.clone(),
                ),
                (
                    "the receipt's old sequence not next - 1",
                    with(
                        submit(10, 0x61, 0x41, 0x42, &["a@x.org"]),
                        3,
                        submission_receipt_call(11, 0x61, 0x41, 0x42, 9),
                    ),
                    integrity,
                ),
            ],
        );
        // PostgreSQL's receipt: the submission's sendAt, the admission's
        // clock, and its expiry LIFETIME_MS later.
        let got = ok(txn_up(
            m,
            e,
            db,
            FRONTEND,
            &submit(10, 0x61, 0x41, 0x42, &["a@x.org"]),
        ));
        assert_eq!(got[1], [V::T(NOW), V::T(NOW + LIFETIME)]);
        assert_eq!(
            m.query(e, FRONTEND, "submission_receipt", &[acct(), a(id(0x61))]),
            [vec![
                digest(0x61),
                id(0x41),
                id(0x42),
                V::U(4),
                V::T(NOW),
                V::T(NOW + LIFETIME),
                V::U(10),
                V::U(11),
            ]]
        );
        // A receipt naming a submission an earlier Txn published.
        refusals(
            m,
            e,
            db,
            FRONTEND,
            vec![(
                "the receipt of an earlier publication",
                vec![
                    begin_front(11, true),
                    submission_receipt_call(12, 0x62, 0x41, 0x42, 11),
                ],
                End::Refused(1, m.code("integrity")),
            )],
        );
        for (age, range) in [
            (60_000, 0..1024),
            (60_001, 1024..1088),
            (60_002, 1088..1089),
        ] {
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "s6_submission_receipts",
                    vec![acct(), a(id(0x41)), t(NOW - age), nids(range, 0x32)],
                )],
            ));
        }
        ok(txn_up(
            m,
            e,
            db,
            FRONTEND,
            &submit(11, 0x63, 0x46, 0x47, &["b@x.org"]),
        ));
        let left = m.all(e, OWNER, "d6_submission_receipts", &[a(id(ACCOUNT))]);
        assert_eq!(left.len(), 1027);
        let at = |age| left.iter().filter(|r| r[5] == V::T(NOW - age)).count();
        assert_eq!(at(60_000), 1024);
        assert_eq!(at(60_001), 1);
        assert_eq!(at(0), 2);
        ok(txn_up(
            m,
            e,
            db,
            FRONTEND,
            &submit(12, 0x64, 0x48, 0x49, &["c@x.org"]),
        ));
        let left = m.all(e, OWNER, "d6_submission_receipts", &[a(id(ACCOUNT))]);
        let at = |age| left.iter().filter(|r| r[5] == V::T(NOW - age)).count();
        assert_eq!(at(60_001), 0);
        assert_eq!(at(60_000), 1024);
    });
}

// ---- queue expiry ----------------------------------------------------------

/// The owner row of generation 1 with its clock `last` and lease
/// `expires`.
fn owner_set(m: &mut Mta<'_>, e: &mut Eng<'_>, last: i64, expires: i64) {
    ok(m.txn(
        e,
        OWNER,
        &[(
            "s5_owner_set",
            vec![
                acct(),
                s(ROUTE),
                u(1),
                a(id(BOOT)),
                a(id(OPER)),
                t(last),
                t(expires),
            ],
        )],
    ));
}

/// Move the store clock from `from` to `now`, the owner's clock 10 ms
/// behind it and its lease 30 s ahead.
fn move_to(m: &mut Mta<'_>, e: &mut Eng<'_>, clock: &td_db::sim::SimClock, from: i64, now: i64) {
    clock.advance_ms(u64::try_from(now - from).unwrap());
    m.expires_ms = u64::try_from(now).unwrap() + 3_600_000;
    owner_set(m, e, now - 10, now + 30_000);
}

fn ordinals(os: &[u32]) -> A {
    A::Arr(os.iter().map(|&o| V::U(o.into())).collect())
}

fn expire_call(next: u64, sub: V, at: i64, attempt: Option<u8>, os: &[u32]) -> Call {
    (
        "submission_expire",
        vec![
            acct(),
            u(next),
            a(sub),
            s(ROUTE),
            a(dest(DEST)),
            t(at),
            attempt.map_or(null(), |x| a(id(x))),
            ordinals(os),
        ],
    )
}

fn expiry_receipt_call(next: u64, op: u8, sub: V, n: u64, at: i64, old: u64) -> Call {
    (
        "expiry_receipt_stage",
        vec![
            acct(),
            u(next),
            a(id(op)),
            a(digest(op)),
            a(sub),
            u(n),
            t(at),
            u(old),
        ],
    )
}

fn expiry_publish(old: u64, at: i64) -> Call {
    ("expiry_batch_publish", vec![acct(), u(old), t(at)])
}

/// One submission without a reserved subset.
fn expiry_item(old: u64, op: u8, sub: V, at: i64, os: &[u32]) -> [Call; 3] {
    [
        relay_begin(old, at),
        expire_call(old + 1, sub.clone(), at, None, os),
        expiry_receipt_call(old + 1, op, sub, os.len() as u64, at, old),
    ]
}

fn expiry_txn(old: u64, op: u8, sub: V, at: i64, os: &[u32]) -> Vec<Call> {
    let mut calls = Vec::from(expiry_item(old, op, sub, at, os));
    calls.push(expiry_publish(old, at));
    calls
}

/// The recipient UPDATE of publish(), on a d5_recipients row: `state=CASE
/// WHEN uncertain=1 OR phase=3 THEN 7 ELSE 5 END, uncertain=CASE .. THEN 1
/// ELSE 0 END, phase=CASE WHEN attempt_count=0 THEN 0 ELSE 4 END,
/// next_attempt_at=NULL, reason=6, diagnostic='', changed=$3`.
fn expired(row: &[V], next: u64) -> Vec<V> {
    let mut r = row.to_vec();
    let hold = r[2].b() || r[6].u() == 3;
    r[1] = V::U(if hold { 7 } else { 5 });
    r[2] = V::B(hold);
    r[6] = V::U(if r[4].u() == 0 { 0 } else { 4 });
    r[7] = V::N;
    r[10] = V::U(6);
    r[11] = txt("");
    r[12] = V::U(next);
    r
}

/// PostgreSQL's pending: `state IN (1,2,3) OR (state=7 AND
/// next_attempt_at IS NOT NULL)`, on a d5_recipients row.
fn pending(row: &[V]) -> bool {
    matches!(row[1].u(), 1..=3) || (row[1].u() == 7 && row[7] != V::N)
}

fn recipients_of(m: &mut Mta<'_>, e: &Eng<'_>, sub: V) -> Vec<Vec<V>> {
    m.query(e, OWNER, "d5_recipients", &[acct(), a(sub)])
}

/// A d5_recipients row as expiry_recipients and expiry_reserved project
/// it: without the diagnostic.
fn projected(row: &[V]) -> Vec<V> {
    let mut r = row.to_vec();
    r.remove(11);
    r
}

#[test]
fn an_expiry_publishes_what_postgres_publishes() {
    with_world(48, |m, db, e, clock| {
        seed_owner(m, e, NOW - 10);
        let sub = id(SUB);
        let r = |o, st, unc, att, ph, next, rcpt, reason| {
            recipient(id(SUB), o, st, unc, att, ph, next, rcpt, reason)
        };
        ok(txn_up(
            m,
            e,
            db,
            OWNER,
            &[
                ("s6_progress", vec![null()]),
                submission(sub.clone(), 6, NOW - 100, None, 0),
                r(0, 1, false, None, 0, Some(NOW - 50), None, 0),
                r(1, 3, false, Some(0xA9), 4, Some(NOW + 5), None, 3),
                r(2, 7, true, Some(0xA9), 4, Some(NOW + 5), None, 9),
                r(3, 2, false, Some(ATT), 1, None, None, 0),
                r(4, 4, false, Some(0xA9), 4, None, Some("250 ok"), 0),
                r(5, 7, true, Some(0xA9), 4, None, None, 9),
                (
                    "s6_replies",
                    vec![acct(), a(sub.clone()), u(1), null(), null(), s("timed out")],
                ),
                attempt(ATT, sub.clone(), 1, true),
                attempt(0xA9, sub.clone(), 1, false),
            ],
        ));
        let before = recipients_of(m, e, sub.clone());
        // publish()'s recipient SELECT: the pending rows, without a
        // reservation (expiry_subset finds none).
        assert!(m
            .query(e, RELAY, "expiry_subset", &[acct(), a(sub.clone())])
            .is_empty());
        let want: Vec<Vec<V>> = before
            .iter()
            .filter(|r| pending(r))
            .map(|r| projected(r))
            .collect();
        assert_eq!(want.len(), 4);
        assert_eq!(
            m.query(e, RELAY, "expiry_recipients", &[acct(), a(sub.clone())]),
            want
        );
        // The cutoff `at` 5 ms before the commit's clock, which
        // completes the submission and publishes the receipt.
        let at = NOW - 5;
        // relay_begin's next, and the receipt's published_at.
        assert_eq!(
            ok(m.txn(
                e,
                RELAY,
                &expiry_txn(10, 0x61, sub.clone(), at, &[0, 1, 2, 3]),
            )),
            [vec![V::U(11)], vec![V::T(NOW)]]
        );
        let model: Vec<Vec<V>> = before
            .iter()
            .map(|r| {
                if pending(r) {
                    expired(r, 11)
                } else {
                    r.clone()
                }
            })
            .collect();
        assert_eq!(recipients_of(m, e, sub.clone()), model);
        // Nothing pending: completed_at the commit's clock, notification
        // 0 to 1; the attempt with none in flight inactive.
        assert_eq!(
            dump(m, e, "d6_submissions")[0],
            [sub.clone(), V::T(NOW), V::U(1), V::N, V::U(11)]
        );
        assert_eq!(
            dump(m, e, "d5_attempts"),
            [vec![id(0xA9), V::B(false)], vec![id(ATT), V::B(false)]]
        );
        assert_eq!(
            dump(m, e, "d5_changes"),
            [vec![V::U(11), V::U(0), V::U(5), V::U(2), sub.clone()]]
        );
        // receipt()'s read.
        assert_eq!(
            m.query(e, RELAY, "expiry_receipt", &[acct(), a(id(0x61))]),
            [vec![
                digest(0x61),
                sub.clone(),
                V::U(4),
                V::T(at),
                V::T(NOW),
                V::U(10),
                V::U(11),
            ]]
        );
        assert!(m
            .query(e, RELAY, "expiry_receipt", &[acct(), a(id(0x62))])
            .is_empty());
        assert_eq!(m.query(e, RELAY, "expiry_progress", &[]), [vec![V::T(NOW)]]);

        // 101 queued: LIMIT 100 takes 0 to 99, one stays pending, so the
        // submission stays open and its notification 0.
        let wide = id(0x91);
        move_to(m, e, clock, NOW, NOW + 2_000);
        ok(m.txn(
            e,
            OWNER,
            &[
                submission(wide.clone(), 101, NOW, None, 0),
                (
                    "s2_ordinals",
                    vec![
                        acct(),
                        a(wide.clone()),
                        u(1),
                        t(NOW),
                        ordinals(&(0..101).collect::<Vec<u32>>()),
                    ],
                ),
            ],
        ));
        let before = recipients_of(m, e, wide.clone());
        let page = m.query(e, RELAY, "expiry_recipients", &[acct(), a(wide.clone())]);
        let want: Vec<Vec<V>> = before[..100].iter().map(|r| projected(r)).collect();
        assert_eq!(page, want);
        let first: Vec<u32> = (0..100).collect();
        ok(m.txn(
            e,
            RELAY,
            &expiry_txn(11, 0x62, wide.clone(), NOW + 1_990, &first),
        ));
        let mut model: Vec<Vec<V>> = before[..100].iter().map(|r| expired(r, 12)).collect();
        model.push(before[100].clone());
        assert_eq!(recipients_of(m, e, wide.clone()), model);
        assert_eq!(
            dump(m, e, "d6_submissions")[1],
            [wide.clone(), V::N, V::U(0), V::N, V::U(12)]
        );

        // A reserved subset: two recipients in flight at
        // AcceptancePossible for the active attempt 0xAC, its reservation
        // consumed, both to state 7 uncertain; the queued third stays
        // pending. A reservation of another submission's attempt, with a
        // lesser id, does not end expiry_subset's LIMIT 1.
        let held = id(0x92);
        move_to(m, e, clock, NOW + 2_000, NOW + 4_000);
        let h = |o, st, unc, att, ph, next, rcpt| {
            recipient(id(0x92), o, st, unc, att, ph, next, rcpt, 0)
        };
        ok(m.txn(
            e,
            OWNER,
            &[
                submission(held.clone(), 3, NOW, None, 0),
                h(0, 2, false, Some(0xAC), 3, None, Some("250 ok")),
                h(1, 2, false, Some(0xAC), 3, None, Some("250 ok")),
                h(2, 1, false, None, 0, Some(NOW), None),
                attempt(0xAC, held.clone(), 1, true),
                ("s5_reservation", vec![acct(), a(id(0xAC)), a(enc(&[0, 1]))]),
                attempt(0xA0, sub.clone(), 1, false),
                ("s5_reservation", vec![acct(), a(id(0xA0)), a(enc(&[0]))]),
                attempt(0xAD, held.clone(), 1, false),
                ("s5_reservation", vec![acct(), a(id(0xAD)), a(enc(&[2]))]),
            ],
        ));
        assert_eq!(
            m.query(e, RELAY, "expiry_subset", &[acct(), a(held.clone())]),
            [vec![id(0xAC), enc(&[0, 1]), V::B(true)]]
        );
        let before = recipients_of(m, e, held.clone());
        assert_eq!(
            m.query(
                e,
                RELAY,
                "expiry_reserved",
                &[acct(), a(held.clone()), a(id(0xAC))]
            ),
            before[..2].iter().map(|r| projected(r)).collect::<Vec<_>>()
        );
        let at = NOW + 3_995;
        ok(m.txn(
            e,
            RELAY,
            &[
                begin_reserved(12, at, Some(0xAC)),
                (
                    "attempt_consume",
                    vec![acct(), u(13), a(id(0xAC)), a(enc(&[0, 1]))],
                ),
                expire_call(13, held.clone(), at, Some(0xAC), &[0, 1]),
                expiry_receipt_call(13, 0x63, held.clone(), 2, at, 12),
                expiry_publish(12, at),
            ],
        ));
        let model = vec![
            expired(&before[0], 13),
            expired(&before[1], 13),
            before[2].clone(),
        ];
        assert_eq!(model[0][1], V::U(7));
        assert_eq!(recipients_of(m, e, held.clone()), model);
        assert_eq!(
            dump(m, e, "d5_reservations"),
            [vec![id(0xA0), enc(&[0])], vec![id(0xAD), enc(&[2])]]
        );
        let attempts = dump(m, e, "d5_attempts");
        assert!(attempts.contains(&vec![id(0xAC), V::B(false)]));
        assert_eq!(
            dump(m, e, "d6_submissions")[2],
            [held, V::N, V::U(0), V::N, V::U(13)]
        );
    });
}

#[test]
fn an_expiry_s_guards_refuse_and_apply_nothing() {
    with_world(48, |m, db, e, _| {
        seed_owner(m, e, NOW - 20_000);
        let sub = id(SUB);
        let q =
            |o, st, att, ph, next, rcpt| recipient(id(SUB), o, st, false, att, ph, next, rcpt, 0);
        let queued = |n: u8, o| recipient(id(n), o, 1, false, None, 0, Some(NOW), None, 0);
        ok(m.txn(
            e,
            OWNER,
            &[
                ("s6_progress", vec![null()]),
                // Due exactly at the cutoff NOW - 5.
                submission(sub.clone(), 4, NOW - 5, None, 0),
                q(0, 1, None, 0, Some(NOW), None),
                q(1, 4, Some(0xA9), 4, None, Some("250 ok")),
                q(2, 2, Some(ATT), 3, None, Some("250 ok")),
                q(3, 1, None, 0, Some(NOW), None),
                attempt(ATT, sub.clone(), 1, true),
                ("s5_reservation", vec![acct(), a(id(ATT)), a(enc(&[2]))]),
                submission(id(0x91), 1, NOW - 4, None, 0),
                queued(0x91, 0),
                submission(id(0x92), 1, NOW - 100, Some(NOW - 50), 0),
                queued(0x92, 0),
                submission(id(0x93), 2, NOW - 100, None, 0),
                queued(0x93, 0),
                submission(id(0x94), 2, NOW - 100, None, 0),
                queued(0x94, 0),
                queued(0x94, 5),
                submission(id(0x95), 1, NOW - 15_000, None, 0),
                queued(0x95, 0),
            ],
        ));
        let at = NOW - 5;
        let base = || expiry_txn(10, 0x61, id(SUB), at, &[0, 3]);
        let call1 = |m: &Mta<'_>, n: &str| End::Refused(1, m.code(n));
        let other = |n: u8, os: &[u32]| expiry_txn(10, 0x61, id(n), at, os);
        let cases = vec![
            (
                "another destination",
                with(
                    base(),
                    1,
                    arg(
                        expire_call(11, sub.clone(), at, None, &[0, 3]),
                        4,
                        a(dest(0xD1)),
                    ),
                ),
                call1(m, "missing"),
            ),
            (
                "not due: expires a millisecond after the cutoff",
                other(0x91, &[0]),
                call1(m, "not_due"),
            ),
            (
                "a completed submission",
                other(0x92, &[0]),
                call1(m, "not_due"),
            ),
            (
                "an accepted recipient",
                with(base(), 1, expire_call(11, sub.clone(), at, None, &[0, 1])),
                call1(m, "integrity"),
            ),
            (
                "an absent recipient",
                with(base(), 1, expire_call(11, sub.clone(), at, None, &[0, 9])),
                call1(m, "integrity"),
            ),
            (
                "AcceptancePossible without its reservation",
                with(base(), 1, expire_call(11, sub.clone(), at, None, &[2])),
                call1(m, "integrity"),
            ),
            (
                "a queued recipient under the attempt",
                with(base(), 1, expire_call(11, sub.clone(), at, Some(ATT), &[0])),
                call1(m, "integrity"),
            ),
            (
                "another attempt's subset",
                with(
                    base(),
                    1,
                    expire_call(11, sub.clone(), at, Some(0xEE), &[2]),
                ),
                call1(m, "integrity"),
            ),
            (
                "the totals: a count unlike recipient_count",
                other(0x93, &[0]),
                call1(m, "integrity"),
            ),
            (
                "the totals: an ordinal past recipient_count",
                other(0x94, &[0]),
                call1(m, "integrity"),
            ),
            (
                "a stale sequence",
                with(base(), 0, relay_begin(9, at)),
                End::Refused(0, m.code("stale")),
            ),
            (
                "the receipt's old sequence not next - 1",
                with(
                    base(),
                    2,
                    expiry_receipt_call(11, 0x61, sub.clone(), 2, at, 9),
                ),
                End::Refused(2, m.code("integrity")),
            ),
            (
                "the token expired: the commit's clock 10 s past the cutoff",
                expiry_txn(10, 0x61, id(0x95), NOW - 10_000, &[0]),
                End::Refused(2, m.code("clock")),
            ),
        ];
        refusals(m, e, db, RELAY, cases);
        // The rate limit: a publication less than 1,000 ms before the
        // cutoff refuses; at 1,000 ms it does not.
        ok(m.txn(e, OWNER, &[("s6_progress", vec![t(at - 999)])]));
        refusals(
            m,
            e,
            db,
            RELAY,
            vec![(
                "published 999 ms before",
                base(),
                End::Refused(3, m.code("rate_limited")),
            )],
        );
        ok(m.txn(e, OWNER, &[("s6_progress", vec![t(at - 1_000)])]));
        // Even at the former receipt cap the reserved subset commits.
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s5_expiry_receipts",
                vec![acct(), t(at - 1_000), nids(0..1024, 0x33)],
            )],
        ));
        let before = recipients_of(m, e, sub.clone());
        ok(m.txn(
            e,
            RELAY,
            &[
                begin_reserved(10, at, Some(ATT)),
                (
                    "attempt_consume",
                    vec![acct(), u(11), a(id(ATT)), a(enc(&[2]))],
                ),
                expire_call(11, sub.clone(), at, Some(ATT), &[2]),
                expiry_receipt_call(11, 0x62, sub.clone(), 1, at, 10),
                expiry_publish(10, at),
            ],
        ));
        let mut model = before.clone();
        model[2] = expired(&before[2], 11);
        assert_eq!(recipients_of(m, e, sub.clone()), model);
        assert!(dump(m, e, "d5_reservations").is_empty());
        assert_eq!(dump(m, e, "d5_attempts"), [vec![id(ATT), V::B(false)]]);
        assert_eq!(dump(m, e, "d6_submissions")[0][1], V::N);
    });
}

#[test]
fn a_reserved_expiry_passes_the_headroom() {
    // postgres_sequence::next counts the claims the Txn consumes: past
    // u64::MAX - 1,025, a plain expiry refuses Capacity, and one naming
    // the attempt whose reservation it consumes advances.
    with_world(48, |m, db, e, _| {
        seed_owner(m, e, NOW - 10);
        let sub = id(SUB);
        let past = u64::MAX - 1_024;
        ok(m.txn(
            e,
            OWNER,
            &[
                ("s6_progress", vec![null()]),
                submission(sub.clone(), 2, NOW - 5, None, 0),
                recipient(
                    sub.clone(),
                    0,
                    2,
                    false,
                    Some(ATT),
                    3,
                    None,
                    Some("250 ok"),
                    0,
                ),
                recipient(sub.clone(), 1, 1, false, None, 0, Some(NOW), None, 0),
                attempt(ATT, sub.clone(), 1, true),
                ("s5_reservation", vec![acct(), a(id(ATT)), a(enc(&[0]))]),
                ("s5_sequence", vec![acct(), u(past)]),
            ],
        ));
        let at = NOW - 5;
        let reserved = |head: Call| {
            vec![
                head,
                (
                    "attempt_consume",
                    vec![acct(), u(past + 1), a(id(ATT)), a(enc(&[0]))],
                ),
                expire_call(past + 1, sub.clone(), at, Some(ATT), &[0]),
                expiry_receipt_call(past + 1, 0x61, sub.clone(), 1, at, past),
                expiry_publish(past, at),
            ]
        };
        let capacity = End::Refused(0, m.code("capacity"));
        refusals(
            m,
            e,
            db,
            RELAY,
            vec![
                (
                    "a plain expiry past the headroom",
                    expiry_txn(past, 0x61, sub.clone(), at, &[1]),
                    capacity.clone(),
                ),
                (
                    "the reserved subset without naming its attempt",
                    reserved(relay_begin(past, at)),
                    capacity.clone(),
                ),
                (
                    "naming an attempt without a reservation",
                    reserved(begin_reserved(past, at, Some(0xEE))),
                    capacity,
                ),
            ],
        );
        ok(m.txn(e, RELAY, &reserved(begin_reserved(past, at, Some(ATT)))));
        assert_eq!(dump(m, e, "d2_account")[0][0], V::U(past + 1));
        assert!(dump(m, e, "d5_reservations").is_empty());
    });
}

#[test]
fn an_expiry_without_its_progress_row_is_refused() {
    // publish()'s `SELECT published_at .. WHERE singleton FOR UPDATE`
    // finds no row: Integrity, not an unlimited rate.
    with_world(48, |m, db, e, _| {
        seed_owner(m, e, NOW - 10);
        ok(m.txn(
            e,
            OWNER,
            &[
                submission(id(SUB), 1, NOW - 5, None, 0),
                recipient(id(SUB), 0, 1, false, None, 0, Some(NOW), None, 0),
            ],
        ));
        assert!(m.query(e, OWNER, "d6_progress", &[]).is_empty());
        refusals(
            m,
            e,
            db,
            RELAY,
            vec![(
                "no progress row",
                expiry_txn(10, 0x61, id(SUB), NOW - 5, &[0]),
                End::Refused(3, m.code("integrity")),
            )],
        );
    });
}

#[test]
fn an_expiry_of_no_recipients_cannot_be_sent() {
    // publish() refuses NotDue when its recipient read is empty; td-mta
    // decides that from the snapshot, and td-db's client encodes no
    // empty array argument (gap 2), so submission_expire never runs with
    // none: a call of none is no frame, one of one is.
    with_world(48, |m, _, _, _| {
        let call = |os: &[u32]| expire_call(11, id(SUB), NOW - 5, None, os).1;
        assert_eq!(
            m.encodes("submission_expire", &call(&[])),
            Err("Range(\"array length\")".to_string())
        );
        assert_eq!(m.encodes("submission_expire", &call(&[0])), Ok(()));
    });
}

#[test]
fn sustained_expiry_batches_sweep_while_publishing() {
    with_world(128, |m, _, e, clock| {
        seed_owner(m, e, NOW - 10);
        ok(m.txn(e, OWNER, &[("s6_progress", vec![null()])]));
        ok(m.txn(
            e,
            OWNER,
            &[
                submission(id(0xF1), 1, LATE, None, 0),
                in_state(id(0xF1), 0, 1, Some(NOW)),
                attempt(0xF2, id(0xF1), 1, true),
                ("s5_reservation", vec![acct(), a(id(0xF2)), a(enc(&[0]))]),
            ],
        ));
        let mut now = NOW;
        // Publish 1,040 distinct submissions one full batch a second.
        // Age that backlog out and keep publishing until it is gone.
        for batch in 0..147u16 {
            let next = now + if batch == 130 { 3_600_001 } else { 1000 };
            move_to(m, e, clock, now, next);
            now = next;
            let first = batch * 8;
            let mut seed = vec![];
            let mut calls = vec![];
            for i in first..first + 8 {
                let sub = nid(i, 0x91);
                seed.push(submission(sub.clone(), 1, now - 1, None, 0));
                seed.push(in_state(sub.clone(), 0, 1, Some(now)));
                let mut item = expiry_item(10 + u64::from(i), 0x61, sub, now, &[0]);
                item[2].1[2] = a(nid(i, 0x61));
                calls.extend(item);
            }
            calls.push(expiry_publish(10 + u64::from(first), now));
            ok(m.txn(e, OWNER, &seed));
            ok(m.txn(e, RELAY, &calls));
            if batch >= 129 {
                let rows = m.all(e, OWNER, "d6_expiry_receipts", &[acct()]);
                let removed = ((batch - 129) * 64).min(1040);
                let ids: Vec<_> = rows.into_iter().map(|row| row[0].clone()).collect();
                let want: Vec<_> = (removed..first + 8).map(|i| nid(i, 0x61)).collect();
                assert_eq!(ids, want);
                assert_eq!(dump(m, e, "d5_reservations"), [vec![id(0xF2), enc(&[0])]]);
            }
        }
    });
}

#[test]
fn expiry_refuses_a_recovered_clock_collision() {
    for retained in [1, 8, 9] {
        with_world(48, |m, db, e, clock| {
            seed_owner(m, e, NOW - 10);
            // recovery_release clears the progress row but keeps receipts.
            ok(m.txn(
                e,
                OWNER,
                &[
                    ("s6_progress", vec![null()]),
                    (
                        "s5_expiry_receipts",
                        vec![acct(), t(NOW), nids(0..retained, 0x35)],
                    ),
                    submission(id(0x91), 1, NOW, None, 0),
                    in_state(id(0x91), 0, 1, Some(NOW)),
                ],
            ));
            let calls = expiry_txn(10, 0x61, id(0x91), NOW, &[0]);
            let refusal = End::Refused(3, m.code("integrity"));
            refusals(
                m,
                e,
                db,
                RELAY,
                vec![("same millisecond", calls.clone(), refusal)],
            );
            move_to(m, e, clock, NOW, NOW + 1);
            ok(m.txn(e, RELAY, &calls));
        });
    }
}

#[test]
fn expiry_matches_one_receipt_to_each_change() {
    with_world(48, |m, db, e, _| {
        seed_owner(m, e, NOW - 10);
        let at = NOW - 5;
        let plain = id(0x91);
        let held = id(0x92);
        ok(m.txn(
            e,
            OWNER,
            &[
                ("s6_progress", vec![null()]),
                submission(plain.clone(), 2, at, None, 0),
                in_state(plain.clone(), 0, 1, Some(NOW)),
                in_state(plain.clone(), 1, 1, Some(NOW)),
                submission(held.clone(), 1, at, None, 0),
                recipient(
                    held.clone(),
                    0,
                    2,
                    false,
                    Some(ATT),
                    3,
                    None,
                    Some("250 ok"),
                    0,
                ),
                attempt(ATT, held.clone(), 1, true),
                ("s5_reservation", vec![acct(), a(id(ATT)), a(enc(&[0]))]),
            ],
        ));
        let single = expiry_txn(10, 0x61, plain.clone(), at, &[0, 1]);
        let mut calls = single[..3].to_vec();
        calls.extend([
            begin_reserved(11, at, Some(ATT)),
            (
                "attempt_consume",
                vec![acct(), u(12), a(id(ATT)), a(enc(&[0]))],
            ),
            expire_call(12, held.clone(), at, Some(ATT), &[0]),
            expiry_receipt_call(12, 0x62, held.clone(), 1, at, 11),
            expiry_publish(10, at),
        ]);
        let mut duplicate = single.clone();
        duplicate.insert(3, expiry_receipt_call(11, 0x63, plain, 2, at, 10));
        let mut missing = calls.clone();
        missing.remove(6);
        let mut substituted = missing.clone();
        substituted.insert(3, expiry_receipt_call(11, 0x63, id(0x91), 2, at, 10));
        let mut empty = single.clone();
        empty.remove(2);
        let mut trailing = single.clone();
        trailing.insert(3, relay_begin(11, at));
        let mut gap = single[..3].to_vec();
        gap.extend([
            relay_begin(11, at),
            begin_reserved(12, at, Some(ATT)),
            (
                "attempt_consume",
                vec![acct(), u(13), a(id(ATT)), a(enc(&[0]))],
            ),
            expire_call(13, held.clone(), at, Some(ATT), &[0]),
            expiry_receipt_call(13, 0x62, held.clone(), 1, at, 12),
            expiry_publish(10, at),
        ]);
        let bad = |i| End::Refused(i, m.code("integrity"));
        let cases = vec![
            (
                "cutoff before due time",
                with(
                    with(
                        single.clone(),
                        2,
                        expiry_receipt_call(11, 0x61, id(0x91), 2, at - 1, 10),
                    ),
                    3,
                    expiry_publish(10, at - 1),
                ),
                bad(2),
            ),
            ("trailing advance", trailing, bad(4)),
            ("gap between submissions", gap, bad(8)),
            (
                "wrong recipient count",
                with(
                    single.clone(),
                    2,
                    expiry_receipt_call(11, 0x61, id(0x91), 1, at, 10),
                ),
                bad(2),
            ),
            (
                "starting too early",
                with(single.clone(), 3, expiry_publish(9, at)),
                bad(3),
            ),
            ("missing the last receipt", missing, bad(6)),
            ("duplicate sequence", duplicate, bad(4)),
            ("duplicate instead of last receipt", substituted, bad(7)),
            ("no receipt", empty, bad(2)),
            (
                "wrong submission",
                with(single, 2, expiry_receipt_call(11, 0x61, held, 2, at, 10)),
                bad(2),
            ),
        ];
        refusals(m, e, db, RELAY, cases);
        ok(m.txn(e, RELAY, &calls));
        assert!(dump(m, e, "d5_reservations").is_empty());
        assert_eq!(dump(m, e, "d6_expiry_receipts").len(), 2);
        assert_eq!(recipients_of(m, e, id(0x92))[0][1], V::U(7));
    });
}

#[test]
fn expiry_shares_one_clock_admission_across_submissions() {
    with_world(64, |m, db, e, clock| {
        seed_owner(m, e, NOW - 10);
        ok(m.txn(e, OWNER, &[("s6_progress", vec![null()])]));
        let at = NOW - 5;
        let mut calls = Vec::new();
        for i in 0..9u8 {
            let sub = id(0x91 + i);
            let n = if i == 7 { 94 } else { 1 };
            let mut seed = vec![submission(sub.clone(), 1000, at - 1, None, 0)];
            if i == 7 {
                seed.push(attempt(0xA9, sub.clone(), 1, true));
            }
            for ordinal in 0..1000 {
                seed.push(if i == 7 && ordinal == 0 {
                    in_state(sub.clone(), ordinal, 2, None)
                } else if ordinal < n {
                    in_state(sub.clone(), ordinal, 1, Some(NOW))
                } else {
                    in_state(sub.clone(), ordinal, 4, None)
                });
            }
            for chunk in seed.chunks(100) {
                ok(m.txn(e, OWNER, chunk));
            }
            calls.extend(expiry_item(10 + u64::from(i), 0x61 + i, sub, at, &[0]));
        }
        calls.push(expiry_publish(10, at));
        refusals(
            m,
            e,
            db,
            RELAY,
            vec![(
                "nine submissions",
                calls.clone(),
                End::Refused(27, m.code("integrity")),
            )],
        );
        calls.truncate(21);
        calls.extend(expiry_item(
            17,
            0x68,
            id(0x98),
            at,
            &(0..93).collect::<Vec<_>>(),
        ));
        calls.push(expiry_publish(10, at));
        let mut excess = calls.clone();
        excess[22] = expire_call(18, id(0x98), at, None, &(0..94).collect::<Vec<_>>());
        excess[23] = expiry_receipt_call(18, 0x68, id(0x98), 94, at, 17);
        let mut mixed = calls.clone();
        mixed[2] = expiry_receipt_call(11, 0x61, id(0x91), 1, at - 1, 10);
        let mut extra = calls.clone();
        extra.insert(24, expiry_receipt_call(18, 0x69, id(0x98), 93, at, 17));
        let mut wrong = calls.clone();
        wrong[24] = expiry_publish(11, at);
        let end = End::Refused(24, m.code("integrity"));
        refusals(
            m,
            e,
            db,
            RELAY,
            vec![
                (
                    "nine receipts",
                    extra,
                    End::Refused(25, m.code("integrity")),
                ),
                ("101 recipients", excess, end.clone()),
                ("different cutoffs", mixed, end.clone()),
                ("missing the first sequence", wrong, end),
            ],
        );
        ok(m.txn(e, RELAY, &calls));
        let receipts = dump(m, e, "d6_expiry_receipts");
        let submissions = dump(m, e, "d6_submissions");
        assert_eq!(receipts.len(), 8);
        for (i, row) in receipts.iter().enumerate() {
            let old = 10 + i as u64;
            assert_eq!(row[2], id(0x91 + i as u8));
            assert_eq!(row[3], V::U(if i == 7 { 93 } else { 1 }));
            assert_eq!(row[6..], [V::U(old), V::U(old + 1)]);
            assert_eq!(submissions[i][4], V::U(old + 1));
            if i < 7 {
                assert_eq!(submissions[i][1..3], [V::T(NOW), V::U(1)]);
            }
        }
        assert_eq!(submissions[7][1..3], [V::N, V::U(0)]);
        assert_eq!(recipients_of(m, e, id(0x98))[93][1], V::U(1));
        assert_eq!(dump(m, e, "d5_attempts"), [vec![id(0xA9), V::B(false)]]);
        assert_eq!(m.query(e, RELAY, "expiry_progress", &[]), [vec![V::T(NOW)]]);
        let mut again = expiry_item(18, 0x71, id(0x98), at, &[93]).to_vec();
        again.extend(expiry_item(19, 0x72, id(0x99), at, &[0]));
        again.push(expiry_publish(18, at));
        refusals(
            m,
            e,
            db,
            RELAY,
            vec![(
                "a second batch at the same cutoff",
                again,
                End::Refused(6, m.code("rate_limited")),
            )],
        );
        move_to(m, e, clock, NOW, NOW + 1000);
        ok(m.txn(e, RELAY, &expiry_txn(18, 0x71, id(0x98), NOW + 1000, &[93])));
        assert_eq!(
            dump(m, e, "d6_submissions")[7][1..3],
            [V::T(NOW + 1000), V::U(1)]
        );
    });
}

#[test]
fn expiry_receipts_and_the_token_are_postgres_s() {
    with_world(48, |m, _db, e, clock| {
        // An hour and more on, so that receipts an hour old have a
        // non-negative publication time.
        let t0 = NOW + 4_000_000;
        seed_owner(m, e, NOW - 10);
        clock.advance_ms(4_000_000);
        m.expires_ms = u64::try_from(t0).unwrap() + 3_600_000;
        owner_set(m, e, t0 - 20_000, t0 + 30_000);
        let queued = |n: u8| recipient(id(n), 0, 1, false, None, 0, Some(t0), None, 0);
        ok(m.txn(
            e,
            OWNER,
            &[
                ("s6_progress", vec![null()]),
                submission(id(0x91), 1, t0 - 15_000, None, 0),
                queued(0x91),
                submission(id(0x92), 1, t0 - 15_000, None, 0),
                queued(0x92),
                (
                    "s5_expiry_receipts",
                    vec![acct(), t(t0 - 3_600_000), nids(0..1024, 0x33)],
                ),
            ],
        ));
        // The oldest sorts last by id. Of the next 64 tied receipts
        // only the last should remain beside the 1,024 exactly an hour old.
        ok(m.txn(
            e,
            OWNER,
            &[
                (
                    "s5_expiry_receipts",
                    vec![acct(), t(t0 - 3_600_002), nids(1024..1025, 0x35)],
                ),
                (
                    "s5_expiry_receipts",
                    vec![acct(), t(t0 - 3_600_001), nids(0..64, 0x34)],
                ),
            ],
        ));
        ok(m.txn(e, RELAY, &expiry_txn(10, 0x61, id(0x91), t0 - 5, &[0])));
        let check = |m: &mut Mta<'_>, e: &Eng<'_>, mut want: Vec<V>| {
            want.sort();
            let rows = dump(m, e, "d6_expiry_receipts");
            let ids: Vec<_> = rows.into_iter().map(|r| r[0].clone()).collect();
            assert_eq!(ids, want);
        };
        let mut want: Vec<_> = (0..1024).map(|i| nid(i, 0x33)).collect();
        want.extend([nid(63, 0x34), id(0x61)]);
        check(m, e, want);
        // validate_expiry's token: the commit's clock 9,999 ms after the
        // cutoff commits (10,000 refused in the guards test).
        clock.advance_ms(12_000);
        let at = t0 + 12_000 - 9_999;
        ok(m.txn(e, RELAY, &expiry_txn(11, 0x62, id(0x92), at, &[0])));
        let mut want: Vec<_> = (63..1024).map(|i| nid(i, 0x33)).collect();
        want.extend([id(0x61), id(0x62)]);
        check(m, e, want);
        assert_eq!(
            m.query(e, RELAY, "expiry_progress", &[]),
            [vec![V::T(t0 + 12_000)]]
        );
        let mut now = t0 + 12_000;
        let mut live = vec![id(0x61), id(0x62)];
        for page in 1..=17u8 {
            // The last short page reaches the first publication at
            // exactly an hour. Then pass the second by one millisecond.
            let next = match page {
                16 => t0 + 3_600_000,
                17 => t0 + 12_000 + 3_600_001,
                _ => now + 1000,
            };
            move_to(m, e, clock, now, next);
            now = next;
            let sub = id(0x92 + page);
            ok(m.txn(
                e,
                OWNER,
                &[
                    submission(sub.clone(), 1, t0 - 1, None, 0),
                    queued(0x92 + page),
                ],
            ));
            let op = 0x62 + page;
            ok(m.txn(
                e,
                RELAY,
                &expiry_txn(11 + u64::from(page), op, sub, now, &[0]),
            ));
            if page == 17 {
                live.drain(..2);
            }
            live.push(id(op));
            let mut want = live.clone();
            want.extend((63 + 64 * u16::from(page)..1024).map(|i| nid(i, 0x33)));
            check(m, e, want);
        }
    });
}

/// One expiry candidate's seed: its id, expires_at, completion, route,
/// destination and recipients' (state, next) pairs.
type Seeded = (
    V,
    i64,
    Option<i64>,
    &'static str,
    u8,
    Vec<(u64, Option<i64>)>,
);

/// A recipient of `sub` at `ordinal` in `state`, `next` its retry.
fn in_state(sub: V, ordinal: u64, state: u64, next: Option<i64>) -> Call {
    match state {
        1 => recipient(sub, ordinal, 1, false, None, 0, next, None, 0),
        2 => recipient(sub, ordinal, 2, false, Some(0xA9), 1, None, None, 0),
        3 => recipient(sub, ordinal, 3, false, Some(0xA9), 4, next, None, 3),
        4 => recipient(
            sub,
            ordinal,
            4,
            false,
            Some(0xA9),
            4,
            None,
            Some("250 ok"),
            0,
        ),
        5 => recipient(sub, ordinal, 5, false, Some(0xA9), 4, None, None, 2),
        6 => recipient(sub, ordinal, 6, false, None, 0, None, None, 7),
        _ => recipient(sub, ordinal, 7, true, Some(0xA9), 4, next, None, 9),
    }
}

/// PostgreSQL's 65-row page past `cursor`, over the model.
fn model_page(all: &[(i64, V)], cursor: Option<&(i64, V)>) -> Vec<(i64, V)> {
    all.iter()
        .filter(|r| cursor.is_none_or(|c| *r > c))
        .take(65)
        .cloned()
        .collect()
}

/// The same page from td-db: past a cursor, its expires_at's tie, then
/// from the next millisecond (checked), up to the cutoff; a page cut by
/// its scan or reads followed by token. Returns the rows and the cuts.
fn td_page(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    at: i64,
    cursor: Option<&(i64, V)>,
) -> (Vec<(i64, V)>, usize) {
    let route = [acct(), s(ROUTE), a(dest(DEST))];
    let mut rows = vec![];
    let mut cuts = 0;
    let lower = match cursor {
        Some((ce, cid)) => {
            let mut args = route.to_vec();
            args.extend([t(*ce), a(cid.clone())]);
            let (r, c) = pages(m, e, RELAY, "expiry_candidates_tie", &args);
            rows.extend(r);
            cuts += c;
            ce.checked_add(1)
        }
        None => Some(i64::MIN),
    };
    if let Some(lower) = lower.filter(|l| rows.len() < 65 && *l <= at) {
        let mut args = route.to_vec();
        args.extend([t(at), t(lower)]);
        let (r, c) = pages(m, e, RELAY, "expiry_candidates", &args);
        rows.extend(r);
        cuts += c;
    }
    let mut out: Vec<(i64, V)> = rows.into_iter().map(|r| (r[1].t(), r[0].clone())).collect();
    out.truncate(65);
    (out, cuts)
}

#[test]
fn expiry_candidates_are_postgres_s() {
    with_world(96, |m, db, e, _| {
        let at = NOW;
        let mut seeds: Vec<Seeded> = vec![];
        // 240 candidates, three at each expires_at, recipients in every
        // state in turn; some with a final recipient before a pending one.
        for i in 0..240u16 {
            let state = [1, 2, 3, 7, 4, 5, 6, 7][usize::from(i % 8)];
            let next = if i % 16 == 15 { None } else { Some(NOW + 5) };
            let mut rs = vec![(state, next)];
            if i % 5 == 0 {
                rs.insert(0, (4, None));
            }
            seeds.push((
                nid(i, 0x50),
                NOW - 1_000 + i64::from(i / 3),
                None,
                ROUTE,
                DEST,
                rs,
            ));
        }
        // The least id, due first; one due exactly at the cutoff and one a
        // millisecond after; completed; another route and destination.
        seeds.push((
            V::By(vec![0; 16]),
            NOW - 2_000,
            None,
            ROUTE,
            DEST,
            vec![(1, Some(NOW))],
        ));
        seeds.push((nid(200, 0x51), at, None, ROUTE, DEST, vec![(1, Some(NOW))]));
        seeds.push((
            nid(201, 0x51),
            at + 1,
            None,
            ROUTE,
            DEST,
            vec![(1, Some(NOW))],
        ));
        seeds.push((
            nid(202, 0x51),
            NOW - 900,
            Some(NOW - 1),
            ROUTE,
            DEST,
            vec![(1, Some(NOW))],
        ));
        seeds.push((
            nid(203, 0x51),
            NOW - 900,
            None,
            "other",
            DEST,
            vec![(1, Some(NOW))],
        ));
        seeds.push((
            nid(204, 0x51),
            NOW - 900,
            None,
            ROUTE,
            0xD1,
            vec![(1, Some(NOW))],
        ));
        for (n, expires, completed, route, d, rs) in &seeds {
            let mut calls = vec![(
                "s2_submissions",
                vec![
                    acct(),
                    a(id(1)),
                    t(0),
                    t(*expires),
                    completed.map_or(null(), t),
                    s(route),
                    a(dest(*d)),
                    ids_of(std::slice::from_ref(n)),
                ],
            )];
            for (o, (state, next)) in rs.iter().enumerate() {
                calls.push(in_state(n.clone(), o as u64, *state, *next));
            }
            ok(m.txn(e, OWNER, &calls));
        }
        // 8,550 completed submissions due before them all, past the
        // scan of 16,384 their index entries and rows take: the first page
        // is cut and resumed by token.
        for chunk in 0..9u16 {
            let lo = chunk * 950;
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "s2_submissions",
                    vec![
                        acct(),
                        a(id(1)),
                        t(0),
                        t(NOW - 5_000),
                        t(NOW - 1),
                        s(ROUTE),
                        a(dest(DEST)),
                        nids(lo..lo + 950, 0x4F),
                    ],
                )],
            ));
        }
        let _ = db;
        // The model: scan's WHERE over the seeds, ORDER BY expires_at, id.
        let mut all: Vec<(i64, V)> = seeds
            .iter()
            .filter(|(_, expires, completed, route, d, rs)| {
                completed.is_none()
                    && *expires <= at
                    && *route == ROUTE
                    && *d == DEST
                    && rs
                        .iter()
                        .any(|(st, next)| matches!(st, 1..=3) || (*st == 7 && next.is_some()))
            })
            .map(|(n, expires, ..)| (*expires, n.clone()))
            .collect();
        all.sort();
        assert!(all.len() > 128, "{}", all.len());
        // Walk both with PostgreSQL's cursor: 65 rows a page, the first
        // 64 kept, the 64th the next cursor while a 65th came.
        let mut cursor: Option<(i64, V)> = None;
        let (mut walked, mut pages_read, mut cut) = (vec![], 0, 0);
        loop {
            let want = model_page(&all, cursor.as_ref());
            let (got, cuts) = td_page(m, e, at, cursor.as_ref());
            assert_eq!(got, want, "page {pages_read}");
            cut += cuts;
            pages_read += 1;
            let keep = want.len().min(64);
            walked.extend(want[..keep].iter().cloned());
            if want.len() <= 64 {
                break;
            }
            cursor = want.get(63).cloned();
        }
        assert_eq!(walked, all);
        assert!(pages_read >= 3);
        assert!(cut > 0, "no page was cut");
    });
}

// ---- EmailSubmission/set's cancel ------------------------------------------

/// publish_inner's Txn when its plan changed recipients: the head (the
/// frontend's publish_begin, or a claim's relay_begin as the owner),
/// submission_cancel, recipients_cancel from each of `firsts`, and the
/// receipt.
fn cancel_txn(old: u64, op: u8, sub: V, frontend: bool, count: u64, firsts: &[u64]) -> Vec<Call> {
    let next = old + 1;
    let mut calls = vec![
        if frontend {
            begin_front(old, true)
        } else {
            relay_begin(old, NOW)
        },
        (
            "submission_cancel",
            vec![acct(), u(next), a(sub.clone()), a(V::B(frontend))],
        ),
    ];
    for first in firsts {
        calls.push((
            "recipients_cancel",
            vec![acct(), u(next), a(sub.clone()), u(*first)],
        ));
    }
    calls.push(cancel_receipt_call(next, op, sub, count, count, old));
    calls
}

fn cancel_receipt_call(next: u64, op: u8, sub: V, count: u64, changed: u64, old: u64) -> Call {
    (
        "cancel_receipt_add",
        vec![
            acct(),
            u(next),
            a(id(op)),
            a(digest(op)),
            a(sub),
            u(count),
            u(changed),
            u(old),
        ],
    )
}

/// snapshot::reserve's planned row, on a d5_recipients row: state 6,
/// uncertain 0, phase `attempt_count==0 ? 0 : 4`, no retry, reason 7, and
/// the UPDATE's changed.
fn canceled(row: &[V], next: u64) -> Vec<V> {
    let mut r = row.to_vec();
    r[1] = V::U(6);
    r[2] = V::B(false);
    r[6] = V::U(if r[4].u() == 0 { 0 } else { 4 });
    r[7] = V::N;
    r[10] = V::U(7);
    r[12] = V::U(next);
    r
}

fn active_of(m: &mut Mta<'_>, e: &Eng<'_>, n: u8) -> bool {
    dump(m, e, "d5_attempts")
        .into_iter()
        .find(|r| r[0] == id(n))
        .unwrap()[1]
        .b()
}

#[test]
fn a_cancel_writes_what_postgres_writes() {
    with_world(48, |m, db, e, _| {
        seed_owner(m, e, NOW - 10);
        let sub = id(SUB);
        let r = |o, st, att, ph, next, reason| {
            recipient(id(SUB), o, st, false, att, ph, next, None, reason)
        };
        ok(m.txn(
            e,
            OWNER,
            &[
                submission(sub.clone(), 5, LATE, None, 0),
                r(0, 1, None, 0, Some(NOW + 5), 0),
                r(1, 3, Some(0xA9), 4, Some(NOW + 5), 3),
                r(2, 2, Some(ATT), 1, None, 0),
                r(3, 5, Some(0xA9), 4, None, 2),
                r(4, 6, None, 0, None, 7),
                (
                    "s6_replies",
                    vec![
                        acct(),
                        a(sub.clone()),
                        u(1),
                        s("421 busy"),
                        null(),
                        s("busy"),
                    ],
                ),
                attempt(ATT, sub.clone(), 1, true),
            ],
        ));
        // The snapshot's reads.
        assert_eq!(
            m.query(e, FRONTEND, "cancel_submission", &[acct(), a(sub.clone())]),
            [vec![
                sub.clone(),
                sub.clone(),
                sub.clone(),
                id(1),
                txt("me@example.org"),
                V::T(0),
                V::T(LATE),
                V::U(5),
                V::N,
                V::U(0),
                V::N,
                V::U(5),
                txt(ROUTE),
                dest(DEST),
            ]]
        );
        let before = recipients_of(m, e, sub.clone());
        let listed: Vec<Vec<V>> = before
            .iter()
            .map(|r| {
                let mut x = r.clone();
                x.insert(1, txt("r@example.org"));
                x
            })
            .collect();
        assert_eq!(
            m.query(e, FRONTEND, "cancel_recipients", &[acct(), a(sub.clone())]),
            listed
        );
        // The frontend's cancel: every recipient planned to state 6, the
        // submission completed at the clock, its change, the receipt. The
        // attempt stays active: its owner is current and its one
        // recipient is in flight at Prepared (the frontend leaves it to
        // the relay).
        let got = ok(m.txn(
            e,
            FRONTEND,
            &cancel_txn(10, 0x61, sub.clone(), true, 5, &[0]),
        ));
        assert_eq!(got.last(), Some(&vec![V::T(NOW)]));
        let model: Vec<Vec<V>> = before.iter().map(|r| canceled(r, 11)).collect();
        assert_eq!(recipients_of(m, e, sub.clone()), model);
        assert_eq!(model[1][8], txt("421 busy"));
        assert_eq!(
            dump(m, e, "d6_submissions"),
            [vec![sub.clone(), V::T(NOW), V::U(0), V::N, V::U(11)]]
        );
        assert!(active_of(m, e, ATT));
        assert_eq!(
            dump(m, e, "d5_changes"),
            [vec![V::U(11), V::U(0), V::U(5), V::U(2), sub.clone()]]
        );
        assert_eq!(
            m.query(e, FRONTEND, "cancel_receipt", &[acct(), a(id(0x61))]),
            [vec![
                digest(0x61),
                sub.clone(),
                V::U(5),
                V::U(5),
                V::T(NOW),
                V::U(10),
                V::U(11),
            ]]
        );
        assert_eq!(dump(m, e, "d6_cancel_receipts")[0][8], V::T(NOW));
        // The attempt's deactivation, `NOT $3 OR NOT EXISTS(current owner)
        // OR EXISTS(recipient of the attempt not in flight at Prepared)`:
        // (submission, attempt, its recipient's phase, generation, the
        // frontend's, deactivated).
        ok(m.txn(
            e,
            OWNER,
            &[("s5_active", vec![acct(), a(id(ATT)), a(V::B(false))])],
        ));
        let cases: &[(u8, u8, u64, u64, bool, bool)] = &[
            (0x91, 0xB1, 2, 1, true, true),
            (0x92, 0xB2, 1, 2, true, true),
            (0x93, 0xB3, 1, 1, false, true),
            (0x94, 0xB4, 1, 1, true, false),
        ];
        let mut old = 11;
        for &(n, att, phase, generation, frontend, off) in cases {
            ok(m.txn(
                e,
                OWNER,
                &[
                    submission(id(n), 1, LATE, None, 0),
                    recipient(id(n), 0, 2, false, Some(att), phase, None, None, 0),
                    attempt(att, id(n), generation, true),
                ],
            ));
            let role = if frontend { FRONTEND } else { OWNER };
            ok(m.txn(e, role, &cancel_txn(old, n, id(n), frontend, 1, &[0])));
            assert_eq!(active_of(m, e, att), !off, "{att:x}");
            ok(m.txn(
                e,
                OWNER,
                &[("s5_active", vec![acct(), a(id(att)), a(V::B(false))])],
            ));
            old += 1;
        }
        // A completed submission whose failed recipient the cancel still
        // changes: completed_at stays the recorded completion.
        ok(m.txn(
            e,
            OWNER,
            &[
                submission(id(0x97), 1, LATE, Some(NOW - 9), 0),
                recipient(id(0x97), 0, 5, false, Some(0xA9), 4, None, None, 2),
            ],
        ));
        let got = ok(m.txn(e, FRONTEND, &cancel_txn(old, 0x77, id(0x97), true, 1, &[0])));
        assert_eq!(got.last(), Some(&vec![V::T(NOW - 9)]));
        old += 1;
        let row = dump(m, e, "d6_submissions")
            .into_iter()
            .find(|r| r[0] == id(0x97))
            .unwrap();
        assert_eq!(row[1..], [V::T(NOW - 9), V::U(0), V::N, V::U(old)]);
        assert_eq!(
            m.query(e, FRONTEND, "cancel_receipt", &[acct(), a(id(0x77))])[0][4],
            V::T(NOW - 9)
        );
        // A cancel that changes nothing (every recipient canceled): its
        // receipt alone at next == old, completed_at the submission's, or
        // the clock for one still open, whose row is untouched.
        ok(m.txn(
            e,
            OWNER,
            &[
                submission(id(0x95), 1, LATE, Some(NOW - 7), 0),
                recipient(id(0x95), 0, 6, false, None, 0, None, None, 7),
                submission(id(0x96), 1, LATE, None, 0),
                recipient(id(0x96), 0, 6, false, None, 0, None, None, 7),
            ],
        ));
        let before = world_state(m, e);
        ok(m.txn(
            e,
            FRONTEND,
            &[
                begin_front(old, false),
                cancel_receipt_call(old, 0x75, id(0x95), 1, 0, old),
            ],
        ));
        ok(m.txn(
            e,
            FRONTEND,
            &[
                begin_front(old, false),
                cancel_receipt_call(old, 0x76, id(0x96), 1, 0, old),
            ],
        ));
        let receipts = dump(m, e, "d6_cancel_receipts");
        let of = |op: u8| receipts.iter().find(|r| r[0] == id(op)).unwrap()[4..8].to_vec();
        assert_eq!(of(0x75), [V::U(0), V::T(NOW - 7), V::U(old), V::U(old)]);
        assert_eq!(of(0x76), [V::U(0), V::T(NOW), V::U(old), V::U(old)]);
        let after = world_state(m, e);
        for (i, (b, a)) in before.iter().zip(&after).enumerate() {
            if i != 12 {
                assert_eq!(b, a, "table {i}");
            }
        }
        let _ = db;
    });
}

#[test]
fn a_cancel_s_guards_refuse_and_apply_nothing() {
    with_world(64, |m, db, e, _| {
        seed_owner(m, e, NOW - 10);
        let sub = id(SUB);
        let one = |n: u8, count, st, unc, att: Option<u8>, ph, next| {
            vec![
                submission(id(n), count, LATE, None, 0),
                recipient(id(n), 0, st, unc, att, ph, next, None, 0),
            ]
        };
        let mut seeds = vec![
            submission(sub.clone(), 3, LATE, None, 0),
            recipient(sub.clone(), 0, 1, false, None, 0, Some(NOW), None, 0),
            recipient(sub.clone(), 1, 1, false, None, 0, Some(NOW), None, 0),
            recipient(sub.clone(), 2, 3, false, Some(0xA9), 4, Some(NOW), None, 3),
        ];
        seeds.extend(one(0x91, 1, 4, false, Some(0xA9), 4, None));
        seeds.extend(one(0x92, 1, 7, true, Some(0xA9), 4, Some(NOW)));
        seeds.extend(one(0x93, 1, 2, false, Some(0xA9), 3, None));
        seeds.extend(one(0x94, 2, 1, false, None, 0, Some(NOW)));
        // Two recipients of recipient_count 2, one at ordinal 2.
        seeds.extend(one(0x98, 2, 1, false, None, 0, Some(NOW)));
        seeds.push(recipient(
            id(0x98),
            2,
            1,
            false,
            None,
            0,
            Some(NOW),
            None,
            0,
        ));
        ok(m.txn(e, OWNER, &seeds));
        let call = |m: &Mta<'_>, i: u16, n: &str| End::Refused(i, m.code(n));
        let base = || cancel_txn(10, 0x61, id(SUB), true, 3, &[0]);
        let cases = vec![
            // snapshot::reserve's CannotUnsend rows: Accepted, uncertain,
            // AcceptancePossible.
            (
                "an accepted recipient",
                cancel_txn(10, 0x61, id(0x91), true, 1, &[0]),
                call(m, 1, "integrity"),
            ),
            (
                "an uncertain recipient",
                cancel_txn(10, 0x61, id(0x92), true, 1, &[0]),
                call(m, 1, "integrity"),
            ),
            (
                "a recipient at AcceptancePossible",
                cancel_txn(10, 0x61, id(0x93), true, 1, &[0]),
                call(m, 1, "integrity"),
            ),
            (
                "recipients short of recipient_count",
                cancel_txn(10, 0x61, id(0x94), true, 2, &[0]),
                call(m, 1, "integrity"),
            ),
            (
                "a recipient at an ordinal past recipient_count",
                cancel_txn(10, 0x61, id(0x98), true, 2, &[0]),
                call(m, 1, "integrity"),
            ),
            (
                "a missing submission",
                cancel_txn(10, 0x61, id(0xEE), true, 3, &[0]),
                call(m, 1, "missing"),
            ),
            (
                "a stale sequence",
                with(base(), 0, begin_front(9, true)),
                call(m, 0, "stale"),
            ),
            (
                "the writes without publish_begin",
                base()[1..].to_vec(),
                call(m, 0, "stale"),
            ),
            (
                "a recipient left unwritten",
                cancel_txn(10, 0x61, id(SUB), true, 3, &[]),
                call(m, 2, "integrity"),
            ),
            (
                "a change receipted as none",
                with(
                    base(),
                    3,
                    cancel_receipt_call(11, 0x61, sub.clone(), 3, 0, 10),
                ),
                call(m, 3, "integrity"),
            ),
            (
                "a part of the recipients receipted",
                with(
                    base(),
                    3,
                    cancel_receipt_call(11, 0x61, sub.clone(), 3, 2, 10),
                ),
                call(m, 3, "integrity"),
            ),
            (
                "no change receipted as one",
                vec![
                    begin_front(10, false),
                    cancel_receipt_call(10, 0x61, sub.clone(), 3, 3, 10),
                ],
                call(m, 1, "integrity"),
            ),
            (
                "no change receipted over recipients not canceled",
                vec![
                    begin_front(10, false),
                    cancel_receipt_call(10, 0x61, sub.clone(), 3, 0, 10),
                ],
                call(m, 1, "integrity"),
            ),
            (
                "the receipt of a missing submission",
                vec![
                    begin_front(10, false),
                    cancel_receipt_call(10, 0x61, id(0xEE), 3, 0, 10),
                ],
                call(m, 1, "missing"),
            ),
        ];
        refusals(m, e, db, FRONTEND, cases);
        for (age, range) in [
            (60_000, 0..1024),
            (60_001, 1024..1088),
            (60_002, 1088..1089),
        ] {
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "s6_cancel_receipts",
                    vec![acct(), a(id(0x91)), t(NOW - age), nids(range, 0x34)],
                )],
            ));
        }
        ok(m.txn(e, FRONTEND, &base()));
        let left = m.all(e, OWNER, "d6_cancel_receipts", &[a(id(ACCOUNT))]);
        assert_eq!(left.len(), 1026);
        let at = |age| left.iter().filter(|r| r[8] == V::T(NOW - age)).count();
        assert_eq!(at(60_000), 1024);
        assert_eq!(at(60_001), 1);
        assert_eq!(at(0), 1);
        // 1,000 recipients, 256 a call: three calls leave 232 unwritten
        // (Integrity); four commit them all.
        let wide = id(0x97);
        let mut seeds = vec![submission(wide.clone(), 1000, LATE, None, 0)];
        for lo in [0u32, 256, 512, 768] {
            let hi = (lo + 256).min(1000);
            seeds.push((
                "s2_ordinals",
                vec![
                    acct(),
                    a(wide.clone()),
                    u(1),
                    t(NOW),
                    ordinals(&(lo..hi).collect::<Vec<u32>>()),
                ],
            ));
        }
        ok(m.txn(e, OWNER, &seeds));
        refusals(
            m,
            e,
            db,
            FRONTEND,
            vec![(
                "232 recipients unwritten",
                cancel_txn(11, 0x62, wide.clone(), true, 1000, &[0, 256, 512]),
                call(m, 5, "integrity"),
            )],
        );
        let before = recipients_of(m, e, wide.clone());
        ok(m.txn(
            e,
            FRONTEND,
            &cancel_txn(11, 0x62, wide.clone(), true, 1000, &[0, 256, 512, 768]),
        ));
        let model: Vec<Vec<V>> = before.iter().map(|r| canceled(r, 12)).collect();
        assert_eq!(recipients_of(m, e, wide.clone()), model);
        let left = m.all(e, OWNER, "d6_cancel_receipts", &[a(id(ACCOUNT))]);
        let at = |age| left.iter().filter(|r| r[8] == V::T(NOW - age)).count();
        assert_eq!(at(60_001), 0);
        assert_eq!(at(60_000), 1024);
        // receipt() refuses an old sequence of 0.
        ok(m.txn(e, OWNER, &[("s5_sequence", vec![acct(), u(0)])]));
        refusals(
            m,
            e,
            db,
            FRONTEND,
            vec![(
                "an old sequence of 0",
                vec![
                    begin_front(0, false),
                    cancel_receipt_call(0, 0x63, sub.clone(), 3, 0, 0),
                ],
                call(m, 1, "integrity"),
            )],
        );
    });
}

// ---- retention -------------------------------------------------------------

/// `after` is `before` with `new` inserted and nothing else changed.
fn grown(what: &str, before: &[Vec<V>], after: &[Vec<V>], new: &[Vec<V>]) {
    let mut left = after.to_vec();
    for row in new {
        let at = left.iter().position(|r| r == row);
        assert!(at.is_some(), "{what}: {row:?} missing from {after:?}");
        if let Some(i) = at {
            left.remove(i);
        }
    }
    assert_eq!(left, before, "{what}");
}

fn retire_call(next: u64, sub: V, ordinal: u64) -> Call {
    (
        "submission_retire",
        vec![acct(), u(next), a(sub), u(ordinal)],
    )
}

fn attempts_call(next: u64, attempts: &[u8]) -> Call {
    ("attempts_retire", vec![acct(), u(next), ids(attempts)])
}

fn blobs_retire(next: u64, blobs: &[u8]) -> Call {
    ("blobs_retire", vec![acct(), u(next), ids(blobs)])
}

#[test]
fn retention_passes_a_submission_with_excess_attempt_history() {
    with_world(64, |m, _, e, _| {
        seed_owner(m, e, NOW - 10);
        let sub = id(0x80);
        let later = id(0x81);
        ok(m.txn(
            e,
            OWNER,
            &[
                usage(100, 1, 0, 4, 2),
                submission(sub.clone(), 1, LATE, Some(NOW - 2), 0),
                submission(later.clone(), 1, LATE, Some(NOW - 1), 0),
            ],
        ));
        let history: Vec<_> = (1..=130)
            .map(|n| attempt(n, sub.clone(), 1, false))
            .collect();
        ok(m.txn(e, OWNER, &history));
        let (got, cuts) = pages(
            m,
            e,
            RELAY,
            "retention_candidates",
            &[acct(), t(NOW), t(i64::MIN), a(id(0))],
        );
        assert!(cuts > 0);
        assert_eq!(got.len(), 2);
        assert_eq!(got[1][0], later);
        // The later submission can retire before the oldest. Drain
        // one full page then single rows to observe 66, 65 and 64.
        ok(m.txn(e, RELAY, &[relay_begin(10, NOW), retire_call(11, later, 0)]));
        let history = [acct(), a(sub.clone())];
        for take in [64, 1, 1] {
            assert_eq!(
                m.all(e, RELAY, "submission_attempt_ids", &history).len(),
                65
            );
            let args = [acct(), s(ROUTE), t(NOW - 3_600_000)];
            let page = m.all(e, RELAY, "reclaim_candidates", &args);
            let ids = A::Arr(page.into_iter().take(take).map(|r| r[0].clone()).collect());
            let got = ok(m.txn(
                e,
                RELAY,
                &[
                    relay_hold(NOW),
                    ("attempts_reclaim", vec![acct(), s(ROUTE), ids]),
                ],
            ));
            assert_eq!(got.len(), take);
        }
        let rest = m.all(e, RELAY, "submission_attempt_ids", &history);
        assert_eq!(rest.len(), 64);
        let ids = A::Arr(rest.into_iter().map(|r| r[0].clone()).collect());
        ok(m.txn(
            e,
            RELAY,
            &[
                relay_begin(11, NOW),
                ("attempts_retire", vec![acct(), u(12), ids]),
                retire_call(12, sub, 0),
            ],
        ));
        assert!(dump(m, e, "d6_submissions").is_empty());
        assert!(m
            .all(e, RELAY, "submission_attempt_ids", &history)
            .is_empty());
    });
}

#[test]
fn retention_still_excludes_an_active_attempt_after_a_cut() {
    with_world(64, |m, _, e, _| {
        seed_owner(m, e, NOW - 10);
        let sub = id(0x80);
        let mut history = vec![submission(sub.clone(), 1, LATE, Some(NOW - 2), 0)];
        history.extend((1..=131).map(|n| attempt(n, sub.clone(), 1, n == 131)));
        history.push(submission(id(0x81), 1, LATE, Some(NOW - 1), 0));
        ok(m.txn(e, OWNER, &history));
        let (got, cuts) = pages(
            m,
            e,
            RELAY,
            "retention_candidates",
            &[acct(), t(NOW), t(i64::MIN), a(id(0))],
        );
        assert!(cuts > 0);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0][0], id(0x81));
    });
}

#[test]
fn retention_candidates_are_postgres_s() {
    with_world(64, |m, db, e, _| {
        seed_owner(m, e, NOW - 10);
        let c = NOW - 100;
        let done =
            |n: u8, at: Option<i64>, notification| submission(id(n), 1, LATE, at, notification);
        let accepted = |n: u8| ("s5_acceptance_receipts", vec![acct(), ids(&[n])]);
        ok(m.txn(
            e,
            OWNER,
            &[
                done(0x80, Some(c - 1), 0),
                done(0x81, Some(c), 0),
                done(0x82, Some(c - 10), 1),
                done(0x83, Some(c - 10), 2),
                done(0x84, None, 0),
                done(0x85, Some(c - 20), 0),
                attempt(0xB5, id(0x85), 1, true),
                // A pending route reset: an accepted attempt of the
                // current owner, no reset receipt.
                done(0x86, Some(c - 20), 0),
                attempt(0xB6, id(0x86), 1, false),
                accepted(0xB6),
                // Its reset receipted.
                done(0x87, Some(c - 20), 0),
                attempt(0xB7, id(0x87), 1, false),
                accepted(0xB7),
                (
                    "s5_health_receipt",
                    vec![acct(), a(id(0xB7)), s(ROUTE), a(dest(DEST)), u(3), u(1)],
                ),
                // An owner since replaced.
                done(0x88, Some(c - 20), 0),
                attempt(0xB8, id(0x88), 2, false),
                accepted(0xB8),
                done(0x89, Some(c - 20), 0),
                attempt(0xB9, id(0x89), 1, false),
                ("s5_reservation", vec![acct(), a(id(0xB9)), a(enc(&[0]))]),
                done(0x8A, Some(c - 30), 0),
                attempt(0xBA, id(0x8A), 1, false),
                done(0x8B, Some(c - 30), 0),
                attempt(0xBB, id(0x8B), 1, false),
                attempt(0xBC, id(0x8B), 1, false),
                ("s5_reservation", vec![acct(), a(id(0xBC)), a(enc(&[0]))]),
            ],
        ));
        // retire_locked's WHERE and ORDER BY completed_at, id.
        let row = |n: u8, age| vec![id(n), V::U(1), V::U(4), id(1), V::T(c - age)];
        let small = vec![
            row(0x8A, 30),
            row(0x87, 20),
            row(0x88, 20),
            row(0x83, 10),
            row(0x80, 1),
        ];
        let (got, _) = pages(
            m,
            e,
            RELAY,
            "retention_candidates",
            &[acct(), t(c), t(i64::MIN), a(id(0))],
        );
        assert_eq!(got, small);
        // 900 submissions pending their notice completed before them all,
        // past the first source's scan of 101, and 70 more candidates:
        // the page is cut, resumed by token, and LIMIT 65 holds across
        // the pages.
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s6_noticed",
                vec![acct(), t(c - 1_000), u(1), nids(0..900, 0x5E)],
            )],
        ));
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s6_noticed",
                vec![acct(), t(c - 500), u(0), nids(0..70, 0x5F)],
            )],
        ));
        let mut model: Vec<Vec<V>> = (0..70)
            .map(|n| vec![nid(n, 0x5F), V::U(1), V::U(4), id(1), V::T(c - 500)])
            .collect();
        model.extend(small);
        model.truncate(65);
        let (got, cuts) = pages(
            m,
            e,
            RELAY,
            "retention_candidates",
            &[acct(), t(c), t(i64::MIN), a(id(0))],
        );
        assert_eq!(got, model);
        assert!(cuts > 0, "no page was cut");
        let _ = db;
    });
}

#[test]
fn retention_skips_a_full_page_of_deferred_submissions() {
    with_world(96, |m, _, e, _| {
        seed_owner(m, e, NOW - 10);
        ok(m.txn(
            e,
            OWNER,
            &[
                usage(1_000, 10, 0, 4, 66),
                (
                    "s6_noticed",
                    vec![acct(), t(NOW - 2), u(0), nids(0..65, 0x5F)],
                ),
                ("s6_noticed", vec![acct(), t(NOW - 1), u(0), ids(&[0])]),
            ],
        ));
        for n in 0..64 {
            let start = n * 65;
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "s6_cancel_receipts",
                    vec![
                        acct(),
                        a(nid(n, 0x5F)),
                        t(NOW),
                        nids(start..start + 65, 0x34),
                    ],
                )],
            ));
        }
        let first = m.all(
            e,
            RELAY,
            "retention_candidates",
            &[acct(), t(NOW), t(i64::MIN), a(id(0))],
        );
        assert_eq!(first.len(), 65);
        for row in &first[..64] {
            let calls = [relay_begin(10, NOW), retire_call(11, row[0].clone(), 0)];
            assert_eq!(m.txn(e, RELAY, &calls), End::Refused(1, m.code("capacity")));
        }
        let next = &first[64];
        let rest = m.all(
            e,
            RELAY,
            "retention_candidates",
            &[acct(), t(NOW), a(next[4].clone()), a(next[0].clone())],
        );
        assert_eq!(rest.len(), 2);
        assert_eq!(&rest[0], next);
        assert_eq!(rest[0][0], nid(64, 0x5F));
        assert_eq!(rest[1][0], id(0));
        ok(m.txn(
            e,
            RELAY,
            &[
                relay_begin(10, NOW),
                retire_call(11, rest[0][0].clone(), 0),
                retire_call(11, rest[1][0].clone(), 1),
            ],
        ));
        // Another worker may have retired a submission between sweeps.
        let sweep = [
            relay_hold(NOW),
            (
                "submission_receipts_sweep",
                vec![acct(), a(next[0].clone())],
            ),
        ];
        assert_eq!(m.txn(e, RELAY, &sweep), End::Refused(1, m.code("stale")));
    });
}

#[test]
fn retirement_drains_receipts_without_orphans() {
    for (slot, family) in ["submission", "cancel", "expiry"].into_iter().enumerate() {
        with_world(64, |m, db, e, clock| {
            seed_owner(m, e, NOW - 10);
            ok(txn_up(
                m,
                e,
                db,
                OWNER,
                &[
                    blobs(100, ids(&[0x70])),
                    usage(1_000, 10, 0, 100, 1),
                    (
                        "s2_submissions",
                        vec![
                            acct(),
                            a(id(0x70)),
                            t(0),
                            t(LATE),
                            t(NOW - 5),
                            s(ROUTE),
                            a(dest(DEST)),
                            ids(&[0x80]),
                        ],
                    ),
                ],
            ));
            let sub = || a(id(0x80));
            let now = 3_600_000;
            move_to(m, e, clock, NOW, now);
            let name = format!("d6_{family}_receipts");
            let count = |m: &mut Mta<'_>, e: &Eng<'_>| m.all(e, OWNER, &name, &[acct()]).len();
            let cutoff = if family == "expiry" { 0 } else { now - 60_000 };
            let seed = |m: &mut Mta<'_>, e: &mut Eng<'_>, range: std::ops::Range<u16>, at| {
                if family == "expiry" {
                    let calls: Vec<_> = range
                        .map(|n| {
                            (
                                "s6_expiry_receipt",
                                vec![acct(), a(nid(n, 0x34)), sub(), t(at)],
                            )
                        })
                        .collect();
                    ok(m.txn(e, OWNER, &calls));
                } else {
                    let insert = if family == "submission" {
                        "s6_submission_receipts"
                    } else {
                        "s6_cancel_receipts"
                    };
                    ok(m.txn(
                        e,
                        OWNER,
                        &[(insert, vec![acct(), sub(), t(at), nids(range, 0x34)])],
                    ));
                }
            };
            seed(m, e, 0..128, cutoff);
            seed(m, e, 128..129, cutoff + 1);
            seed(m, e, 129..193, cutoff + 2);
            let total = 193;
            let retire = |at| [relay_begin(10, at), retire_call(11, id(0x80), 0)];
            let before = count(m, e);
            assert_eq!(before, total);
            assert_eq!(
                m.txn(e, RELAY, &retire(now)),
                End::Refused(1, m.code("capacity")),
                "{family}"
            );
            assert_eq!(count(m, e), total);
            let sweep = |at| {
                [
                    relay_hold(at),
                    ("submission_receipts_sweep", vec![acct(), sub()]),
                ]
            };
            let empty = [vec![V::U(0), V::U(0), V::U(0)]];
            assert_eq!(ok(m.txn(e, RELAY, &sweep(now))), empty);
            assert_eq!(count(m, e), total);
            move_to(m, e, clock, now, now + 1);
            let mut more = empty.clone();
            more[0][slot] = V::U(1);
            assert_eq!(ok(m.txn(e, RELAY, &sweep(now + 1))), more);
            assert_eq!(count(m, e), 129);
            assert_eq!(ok(m.txn(e, RELAY, &sweep(now + 1))), empty);
            assert_eq!(count(m, e), 65);
            assert_eq!(
                m.txn(e, RELAY, &retire(now + 1)),
                End::Refused(1, m.code("capacity"))
            );
            assert_eq!(count(m, e), 65);
            move_to(m, e, clock, now + 1, now + 2);
            assert_eq!(ok(m.txn(e, RELAY, &sweep(now + 2))), empty);
            let kept = m.all(e, OWNER, &name, &[acct()]);
            assert_eq!(kept.len(), 64);
            for (row, n) in kept.iter().zip(129..193) {
                assert_eq!(row[0], nid(n, 0x34));
            }
            ok(m.txn(e, RELAY, &retire(now + 2)));
            assert_eq!(count(m, e), 0);
        });
    }
}

#[test]
fn sustained_no_op_cancels_defer_only_their_submission() {
    with_world(64, |m, db, e, clock| {
        seed_owner(m, e, NOW - 10);
        ok(txn_up(
            m,
            e,
            db,
            OWNER,
            &[
                blobs(100, ids(&[0x70])),
                usage(1_000, 10, 0, 100, 2),
                (
                    "s2_submissions",
                    vec![
                        acct(),
                        a(id(0x70)),
                        t(0),
                        t(LATE),
                        t(NOW - 5),
                        s(ROUTE),
                        a(dest(DEST)),
                        ids(&[0x80, 0x81]),
                    ],
                ),
                recipient(id(0x80), 0, 6, false, None, 0, None, None, 7),
            ],
        ));
        for n in 0..1088 {
            let mut cancel = cancel_receipt_call(10, 0x75, id(0x80), 1, 0, 10);
            cancel.1[2] = a(nid(n, 0x35));
            ok(m.txn(e, FRONTEND, &[begin_front(10, false), cancel]));
        }
        let batch = [
            relay_begin(10, NOW),
            retire_call(11, id(0x81), 0),
            retire_call(11, id(0x80), 1),
        ];
        assert_eq!(m.txn(e, RELAY, &batch), End::Refused(2, m.code("capacity")));
        ok(m.txn(e, RELAY, &batch[..2]));
        assert_eq!(m.all(e, OWNER, "d6_cancel_receipts", &[acct()]).len(), 1088);
        move_to(m, e, clock, NOW, NOW + 60_001);
        let sweep = [
            relay_hold(NOW + 60_001),
            ("submission_receipts_sweep", vec![acct(), a(id(0x80))]),
        ];
        for page in 1..=17 {
            assert_eq!(
                ok(m.txn(e, RELAY, &sweep)),
                [vec![V::U(0), V::U(u64::from(page < 17)), V::U(0)]]
            );
        }
        ok(m.txn(
            e,
            RELAY,
            &[relay_begin(11, NOW + 60_001), retire_call(12, id(0x80), 0)],
        ));
        assert!(dump(m, e, "d6_cancel_receipts").is_empty());
    });
}

#[test]
fn a_retirement_writes_what_postgres_writes() {
    with_world(64, |m, db, e, _| {
        seed_owner(m, e, NOW - 10);
        let (x, y, z) = (0x70, 0x71, 0x72);
        let sub = |b: u8, n: u8| {
            (
                "s2_submissions",
                vec![
                    acct(),
                    a(id(b)),
                    t(0),
                    t(LATE),
                    t(NOW - 5),
                    s(ROUTE),
                    a(dest(DEST)),
                    ids(&[n]),
                ],
            )
        };
        let queued = |n: u8| recipient(id(n), 0, 5, false, None, 0, None, None, 2);
        let each = |name: &'static str, rest: Vec<A>| {
            let mut v = vec![acct()];
            v.extend(rest);
            (name, v)
        };
        let both = ids(&[0xA5, 0xA6, 0xA7, 0xA9]);
        ok(txn_up(
            m,
            e,
            db,
            OWNER,
            &[
                blobs(100, ids(&[x])),
                blobs(50, ids(&[y])),
                blobs(30, ids(&[z])),
                (
                    "s2_emails",
                    vec![acct(), a(id(z)), a(id(0x7E)), t(10), u(5), ids(&[0x7D])],
                ),
                usage(1_000, 10, 0, 300, 4),
                sub(x, 0x80),
                sub(x, 0x81),
                sub(z, 0x82),
                sub(y, 0x83),
                queued(0x80),
                queued(0x81),
                queued(0x82),
                queued(0x83),
                attempt(0xA5, id(0x80), 2, false),
                attempt(0xA6, id(0x80), 2, false),
                attempt(0xA7, id(0x80), 2, false),
                attempt(0xA9, id(0x83), 2, false),
                each("s5_phase_receipts", vec![u(2), both.clone()]),
                each("s5_phase_receipts", vec![u(3), both.clone()]),
                each("s5_rcpt_receipts", vec![both.clone()]),
                each("s5_command_receipts", vec![u(7), both.clone()]),
                each("s5_command_receipts", vec![u(8), both.clone()]),
                each("s5_acceptance_receipts", vec![both.clone()]),
                each("s5_refusal_receipts", vec![both.clone()]),
                each("s5_recovery_receipts", vec![a(id(0xA5)), ids(&[0xC1])]),
                each("s5_recovery_receipts", vec![a(id(0xA9)), ids(&[0xC2])]),
                // Health receipts of action 3, 1 and 2 under the retired
                // attempts' ids, and of 3 under the kept one's.
                each(
                    "s5_health_receipt",
                    vec![a(id(0xA5)), s(ROUTE), a(dest(DEST)), u(3), u(1)],
                ),
                each(
                    "s5_health_receipt",
                    vec![a(id(0xA6)), s(ROUTE), a(dest(DEST)), u(1), u(2)],
                ),
                each(
                    "s5_health_receipt",
                    vec![a(id(0xA7)), s(ROUTE), a(dest(DEST)), u(2), u(3)],
                ),
                each(
                    "s5_health_receipt",
                    vec![a(id(0xA9)), s(ROUTE), a(dest(DEST)), u(3), u(4)],
                ),
                each(
                    "s6_submission_receipts",
                    vec![a(id(0x80)), t(NOW), ids(&[0xD1])],
                ),
                each(
                    "s6_submission_receipts",
                    vec![a(id(0x83)), t(NOW), ids(&[0xD4])],
                ),
                each(
                    "s6_cancel_receipts",
                    vec![a(id(0x80)), t(NOW), ids(&[0xD2])],
                ),
                each(
                    "s6_cancel_receipts",
                    vec![a(id(0x83)), t(NOW), ids(&[0xD5])],
                ),
                each("s6_expiry_receipt", vec![a(id(0xD3)), a(id(0x80)), t(0)]),
                each("s6_expiry_receipt", vec![a(id(0xD6)), a(id(0x83)), t(0)]),
            ],
        ));
        // The snapshot's attempt read.
        assert_eq!(
            m.query(e, RELAY, "submission_attempt_ids", &[acct(), a(id(0x80))]),
            [vec![id(0xA5)], vec![id(0xA6)], vec![id(0xA7)]]
        );
        // The snapshot's candidates (0x83 is one too, past the three
        // taken): their blobs, distinct, are blobs_retire's.
        let (candidates, _) = pages(
            m,
            e,
            RELAY,
            "retention_candidates",
            &[acct(), t(NOW), t(i64::MIN), a(id(0))],
        );
        let taken: Vec<V> = candidates.iter().take(3).map(|r| r[0].clone()).collect();
        assert_eq!(taken, [id(0x80), id(0x81), id(0x82)]);
        assert_eq!(candidates[3][0], id(0x83));
        let mut retiring: Vec<V> = vec![];
        for r in candidates.iter().take(3) {
            if !retiring.contains(&r[3]) {
                retiring.push(r[3].clone());
            }
        }
        assert_eq!(retiring, [id(x), id(z)]);
        let before = world_state(m, e);
        ok(m.txn(
            e,
            RELAY,
            &[
                relay_begin(10, NOW),
                attempts_call(11, &[0xA5, 0xA6, 0xA7]),
                retire_call(11, id(0x80), 0),
                retire_call(11, id(0x81), 1),
                retire_call(11, id(0x82), 2),
                ("blobs_retire", vec![acct(), u(11), ids_of(&retiring)]),
            ],
        ));
        // retire_locked over the model: the retired attempts and their
        // receipts (health of action 1 and 3), the submissions'
        // receipts, recipients, routes and rows; retire_blobs takes x,
        // which nothing reaches now, and keeps z, an email's; release()
        // [100, 1, 0, 100 + 30 (x once, z), 3]; the changes in order.
        let retired = [id(0xA5), id(0xA6), id(0xA7)];
        let subs = [id(0x80), id(0x81), id(0x82)];
        let mut want = before.clone();
        want[0] = vec![vec![V::U(11), V::U(0)]];
        want[1] = vec![vec![V::U(900), V::U(9), V::U(0), V::U(170), V::U(1)]];
        want[2].retain(|r| r[0] != id(x));
        for i in [11, 12, 13] {
            want[i].retain(|r| !subs.contains(&r[2]));
        }
        want[14].retain(|r| !subs.contains(&r[0]));
        want[15].retain(|r| !subs.contains(&r[0]));
        want[16].retain(|r| !subs.contains(&r[0]));
        for i in [17, 19, 20, 21, 22, 23] {
            want[i].retain(|r| !retired.contains(&r[0]));
        }
        want[24].retain(|r| !retired.contains(&r[1]));
        want[25].retain(|r| !(retired.contains(&r[0]) && matches!(r[4].u(), 1 | 3)));
        for (o, s) in subs.iter().enumerate() {
            want[26].push(vec![V::U(11), V::U(o as u64), V::U(5), V::U(3), s.clone()]);
        }
        let after = world_state(m, e);
        for (i, (w, g)) in want.iter().zip(&after).enumerate() {
            assert_eq!(g, w, "table {i}");
        }
        assert_eq!(after[25].len(), 2);
    });
}

#[test]
fn a_retirement_passes_an_attempt_reclaimed_since_its_snapshot() {
    // attempts_reclaim follows relay_hold, which keeps the sequence, and
    // takes the inactive attempts retention's snapshot named: the
    // retirement's Txn still commits.
    with_world(48, |m, db, e, _| {
        seed_owner(m, e, NOW - 10);
        ok(txn_up(
            m,
            e,
            db,
            OWNER,
            &[
                blobs(100, ids(&[0x70])),
                usage(1_000, 10, 0, 100, 1),
                (
                    "s2_submissions",
                    vec![
                        acct(),
                        a(id(0x70)),
                        t(0),
                        t(LATE),
                        t(NOW - 5),
                        s(ROUTE),
                        a(dest(DEST)),
                        ids(&[0x80]),
                    ],
                ),
                attempt(0xA5, id(0x80), 2, false),
            ],
        ));
        let snapshot = m.query(e, RELAY, "submission_attempt_ids", &[acct(), a(id(0x80))]);
        assert_eq!(snapshot, [vec![id(0xA5)]]);
        let reclaimed = ok(m.txn(
            e,
            RELAY,
            &[
                relay_hold(NOW),
                ("attempts_reclaim", vec![acct(), s(ROUTE), ids(&[0xA5])]),
            ],
        ));
        assert_eq!(reclaimed, [vec![id(0xA5)]]);
        ok(m.txn(
            e,
            RELAY,
            &[
                relay_begin(10, NOW),
                attempts_call(11, &[0xA5]),
                retire_call(11, id(0x80), 0),
                blobs_retire(11, &[0x70]),
            ],
        ));
        assert!(dump(m, e, "d6_submissions").is_empty());
        assert_eq!(
            dump(m, e, "d2_usage"),
            [vec![V::U(900), V::U(9), V::U(0), V::U(0), V::U(0)]]
        );
    });
}

#[test]
fn a_retirement_s_guards_refuse_and_apply_nothing() {
    with_world(64, |m, db, e, _| {
        seed_owner(m, e, NOW - 10);
        let (x, y) = (0x70, 0x71);
        let sub = |b: u8, n: u8| {
            (
                "s2_submissions",
                vec![
                    acct(),
                    a(id(b)),
                    t(0),
                    t(LATE),
                    t(NOW - 5),
                    s(ROUTE),
                    a(dest(DEST)),
                    ids(&[n]),
                ],
            )
        };
        ok(txn_up(
            m,
            e,
            db,
            OWNER,
            &[
                blobs(100, ids(&[x])),
                blobs(50, ids(&[y])),
                usage(1_000, 10, 0, 50, 2),
                sub(x, 0x80),
                attempt(0xA5, id(0x80), 2, false),
                sub(y, 0x81),
                sub(x, 0x85),
                attempt(0xAE, id(0x85), 2, true),
                sub(x, 0x86),
                attempt(0xAF, id(0x86), 2, false),
                ("s5_reservation", vec![acct(), a(id(0xAF)), a(enc(&[0]))]),
                submission(id(0x88), 1, LATE, None, 0),
                submission(id(0x89), 1, LATE, Some(NOW - 5), 1),
            ],
        ));
        for sub in [0xEE, 0x88, 0x89] {
            let sweep = [
                relay_hold(NOW),
                ("submission_receipts_sweep", vec![acct(), a(id(sub))]),
            ];
            assert_eq!(
                m.txn(e, RELAY, &sweep),
                End::Refused(1, m.code(if sub == 0xEE { "stale" } else { "integrity" }))
            );
        }
        let rb = || relay_begin(10, NOW);
        let call = |m: &Mta<'_>, i: u16, n: &str| End::Refused(i, m.code(n));
        let cases = vec![
            (
                "an active attempt",
                vec![rb(), attempts_call(11, &[0xAE])],
                call(m, 1, "integrity"),
            ),
            (
                "a reserved attempt: its reservation's foreign key",
                vec![rb(), attempts_call(11, &[0xAF])],
                End::Refused(1, 0),
            ),
            (
                "an attempt left",
                vec![rb(), retire_call(11, id(0x80), 0)],
                call(m, 1, "integrity"),
            ),
            (
                "a missing submission",
                vec![rb(), retire_call(11, id(0xEE), 0)],
                call(m, 1, "integrity"),
            ),
            (
                "a first ordinal past 0",
                vec![rb(), retire_call(11, id(0x81), 1)],
                call(m, 1, "integrity"),
            ),
            (
                "an ordinal gap",
                vec![
                    rb(),
                    attempts_call(11, &[0xA5]),
                    retire_call(11, id(0x80), 0),
                    retire_call(11, id(0x81), 2),
                ],
                call(m, 3, "integrity"),
            ),
            (
                "an ordinal repeated",
                vec![
                    rb(),
                    attempts_call(11, &[0xA5]),
                    retire_call(11, id(0x80), 0),
                    retire_call(11, id(0x81), 0),
                ],
                End::Refused(3, 0),
            ),
            (
                "a stale sequence",
                vec![relay_begin(9, NOW), retire_call(10, id(0x81), 0)],
                call(m, 0, "stale"),
            ),
            (
                "attempts after another sequence",
                vec![rb(), attempts_call(12, &[0xA5])],
                call(m, 1, "stale"),
            ),
            (
                "a retirement after another sequence",
                vec![rb(), retire_call(12, id(0x81), 0)],
                call(m, 1, "stale"),
            ),
            (
                "an open submission",
                vec![rb(), retire_call(11, id(0x88), 0)],
                call(m, 1, "integrity"),
            ),
            (
                "a submission pending its notice",
                vec![rb(), retire_call(11, id(0x89), 0)],
                call(m, 1, "integrity"),
            ),
        ];
        refusals(m, e, db, RELAY, cases);
        // release(): no submission counted; then queue bytes 49 short of
        // y's 50. One submission and 50 bytes release them.
        let short = || vec![rb(), retire_call(11, id(0x81), 0), blobs_retire(11, &[y])];
        ok(m.txn(e, OWNER, &[usage(1_000, 10, 0, 50, 0)]));
        refusals(
            m,
            e,
            db,
            RELAY,
            vec![(
                "no queued submission counted",
                short(),
                call(m, 1, "integrity"),
            )],
        );
        ok(m.txn(e, OWNER, &[usage(1_000, 10, 0, 49, 1)]));
        refusals(
            m,
            e,
            db,
            RELAY,
            vec![(
                "queue bytes short of the blob",
                short(),
                call(m, 1, "integrity"),
            )],
        );
        ok(m.txn(e, OWNER, &[usage(1_000, 10, 0, 50, 1)]));
        ok(m.txn(
            e,
            RELAY,
            &[rb(), retire_call(11, id(0x81), 0), blobs_retire(11, &[y])],
        ));
        assert_eq!(
            dump(m, e, "d2_usage"),
            [vec![V::U(950), V::U(9), V::U(0), V::U(0), V::U(0)]]
        );
        // A blob another submission still names: no queue bytes released
        // (0x80 and 0x85, 0x86 name x), the guard not reached.
        ok(m.txn(e, OWNER, &[usage(1_000, 10, 0, 0, 1)]));
        ok(m.txn(
            e,
            RELAY,
            &[
                relay_begin(11, NOW),
                attempts_call(12, &[0xA5]),
                retire_call(12, id(0x80), 0),
                blobs_retire(12, &[x]),
            ],
        ));
        assert_eq!(
            dump(m, e, "d2_usage"),
            [vec![V::U(1_000), V::U(10), V::U(0), V::U(0), V::U(0)]]
        );
        // A submission of 1,000 recipients retires in one call.
        let mut seeds = vec![sub(x, 0x87), usage(1_000, 10, 0, 0, 1)];
        for lo in [0u32, 256, 512, 768] {
            let hi = (lo + 256).min(1000);
            seeds.push((
                "s2_ordinals",
                vec![
                    acct(),
                    a(id(0x87)),
                    u(5),
                    null(),
                    ordinals(&(lo..hi).collect::<Vec<u32>>()),
                ],
            ));
        }
        ok(m.txn(e, OWNER, &seeds));
        assert_eq!(dump(m, e, "d6_all_recipients").len(), 1000);
        ok(m.txn(
            e,
            RELAY,
            &[relay_begin(12, NOW), retire_call(13, id(0x87), 0)],
        ));
        assert!(dump(m, e, "d6_all_recipients").is_empty());
    });
}

// ---- failure notices -------------------------------------------------------

/// The 16-byte id after `v`, or none past the last.
fn succ(v: &V) -> Option<V> {
    let V::By(b) = v else { return None };
    let mut b = b.clone();
    for x in b.iter_mut().rev() {
        match x.checked_add(1) {
            Some(n) => {
                *x = n;
                return Some(V::By(b));
            }
            None => *x = 0,
        }
    }
    None
}

#[test]
fn notice_candidates_and_recipients_are_postgres_s() {
    with_world(48, |m, db, e, _| {
        // 950 completed submissions without a notice pending, ahead of
        // the candidates in id order; then candidates among open and
        // noticed ones. A primary-key scan steps leaf pages, so even an
        // account's 10,000 submissions are within a page's reads.
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s6_noticed",
                vec![acct(), t(NOW - 1), u(0), nids(0..950, 0x10)],
            )],
        ));
        let mut model = vec![];
        let mut calls = vec![];
        for i in 0..150u16 {
            let n = nid(0x8000 + i, 0x20);
            let (completed, notification) = match i % 5 {
                0 => (None, 1),
                1 => (Some(NOW - 2), 2),
                _ => (Some(NOW - i64::from(i)), 1),
            };
            if completed.is_some() && notification == 1 {
                model.push(vec![
                    n.clone(),
                    n.clone(),
                    V::U(1),
                    V::T(completed.unwrap_or(0)),
                ]);
            }
            calls.push((
                "s6_noticed",
                vec![
                    acct(),
                    completed.map_or(null(), t),
                    u(notification),
                    ids_of(&[n]),
                ],
            ));
        }
        ok(m.txn(e, OWNER, &calls));
        // td-mta's walk: from the least id, each page from the id after
        // its last row.
        let mut walked = vec![];
        let mut after = Some(V::By(vec![0; 16]));
        while let Some(from) = after {
            let (rows, _) = pages(m, e, RELAY, "notice_candidates", &[acct(), a(from)]);
            assert!(rows.len() <= 64);
            after = if rows.len() == 64 {
                rows.last().and_then(|r| succ(&r[0]))
            } else {
                None
            };
            walked.extend(rows);
        }
        assert_eq!(walked, model);
        // RECIPIENT_PAGE over 150 recipients.
        let sub = id(SUB);
        ok(m.txn(
            e,
            OWNER,
            &[
                submission(sub.clone(), 150, LATE, Some(NOW - 1), 1),
                (
                    "s2_ordinals",
                    vec![
                        acct(),
                        a(sub.clone()),
                        u(5),
                        null(),
                        ordinals(&(0..150).collect::<Vec<u32>>()),
                    ],
                ),
                (
                    "s6_replies",
                    vec![
                        acct(),
                        a(sub.clone()),
                        u(7),
                        s("550 no"),
                        null(),
                        s("refused"),
                    ],
                ),
            ],
        ));
        let all: Vec<Vec<V>> = dump(m, e, "d6_all_recipients")
            .into_iter()
            .map(|r| {
                vec![
                    r[1].clone(),
                    txt("r@example.org"),
                    r[2].clone(),
                    r[3].clone(),
                    r[8].clone(),
                    r[9].clone(),
                    r[10].clone(),
                    r[11].clone(),
                    r[12].clone(),
                    r[13].clone(),
                ]
            })
            .collect();
        assert_eq!(all[7][5], txt("550 no"));
        for (first, range) in [(0u64, 0..100), (100, 100..150), (149, 149..150)] {
            assert_eq!(
                m.query(
                    e,
                    RELAY,
                    "notice_recipients",
                    &[acct(), a(sub.clone()), u(first)]
                ),
                all[range]
            );
        }
        assert!(m
            .query(
                e,
                RELAY,
                "notice_recipients",
                &[acct(), a(sub.clone()), u(150)]
            )
            .is_empty());
        let _ = db;
    });
}

#[allow(clippy::too_many_arguments)]
fn notice_call(
    next: u64,
    sub: u8,
    email: u8,
    thread: u8,
    mailbox: u8,
    blob: u8,
    bytes: u64,
    message_id: &str,
    caps: [u64; 2],
) -> Call {
    (
        "notice_publish",
        vec![
            acct(),
            u(next),
            a(id(sub)),
            a(id(email)),
            a(id(thread)),
            a(id(mailbox)),
            a(id(blob)),
            a(body()),
            u(bytes),
            a(digest(0x77)),
            s(message_id),
            t(NOW - 3),
            u(caps[0]),
            u(caps[1]),
        ],
    )
}

#[test]
fn a_failure_notice_publishes_what_postgres_publishes() {
    with_world(48, |m, db, e, _| {
        seed_owner(m, e, NOW - 10);
        let q = |n: u8, count, completed: Option<i64>, notification| {
            submission(id(n), count, LATE, completed, notification)
        };
        let failed = |n: u8, o| recipient(id(n), o, 5, false, None, 0, None, None, 2);
        ok(m.txn(
            e,
            OWNER,
            &[
                usage(1_000, 10, 0, 0, 0),
                q(SUB, 2, Some(NOW - 5), 1),
                failed(SUB, 0),
                recipient(id(SUB), 1, 4, false, Some(0xA9), 4, None, Some("250 ok"), 0),
                attempt(0xA9, id(SUB), 1, false),
                q(0x81, 1, Some(NOW - 5), 0),
                q(0x82, 1, Some(NOW - 5), 2),
                q(0x83, 1, None, 1),
                q(0x84, 1, Some(NOW - 5), 1),
                failed(0x84, 0),
                failed(0x84, 1),
                q(0x85, 1, Some(NOW - 5), 1),
                attempt(0xB5, id(0x85), 1, true),
                q(0x87, 1, Some(NOW - 5), 1),
                (
                    "s2_change",
                    vec![acct(), u(9), u(0), u(3), u(3), a(id(0x64))],
                ),
                (
                    "s2_change",
                    vec![acct(), u(9), u(1), u(2), u(3), a(id(0x65))],
                ),
            ],
        ));
        let caps = [1_004, 11];
        let ok_call = || notice_call(11, SUB, 0x61, 0x62, INBOX, 0x63, 4, "<n@x>", caps);
        let base = || vec![relay_begin(10, NOW - 3), ok_call()];
        let int = End::Refused(1, m.code("integrity"));
        let of = |sub: u8| {
            with(
                base(),
                1,
                notice_call(11, sub, 0x61, 0x62, INBOX, 0x63, 4, "<n@x>", caps),
            )
        };
        let cases = vec![
            ("no notice pending", of(0x81), int.clone()),
            ("a notice published", of(0x82), int.clone()),
            ("an open submission", of(0x83), int.clone()),
            ("a recipient past recipient_count", of(0x84), int.clone()),
            ("an active attempt", of(0x85), int.clone()),
            (
                "an email id in use",
                with(
                    base(),
                    1,
                    notice_call(11, SUB, 1, 0x62, INBOX, 0x63, 4, "<n@x>", caps),
                ),
                int.clone(),
            ),
            (
                "a thread id in use",
                with(
                    base(),
                    1,
                    notice_call(11, SUB, 0x61, 50, INBOX, 0x63, 4, "<n@x>", caps),
                ),
                int.clone(),
            ),
            (
                "a destroyed email's id",
                with(
                    base(),
                    1,
                    notice_call(11, SUB, 0x64, 0x62, INBOX, 0x63, 4, "<n@x>", caps),
                ),
                int.clone(),
            ),
            (
                "a destroyed thread's id",
                with(
                    base(),
                    1,
                    notice_call(11, SUB, 0x61, 0x65, INBOX, 0x63, 4, "<n@x>", caps),
                ),
                int.clone(),
            ),
            (
                "a mailbox not the Inbox",
                with(
                    base(),
                    1,
                    notice_call(11, SUB, 0x61, 0x62, DRAFTS, 0x63, 4, "<n@x>", caps),
                ),
                int.clone(),
            ),
            (
                "the body cap one byte short",
                with(
                    base(),
                    1,
                    notice_call(11, SUB, 0x61, 0x62, INBOX, 0x63, 4, "<n@x>", [1_003, 11]),
                ),
                End::Refused(1, m.code("quota")),
            ),
            (
                "the blob count at its cap",
                with(
                    base(),
                    1,
                    notice_call(11, SUB, 0x61, 0x62, INBOX, 0x63, 4, "<n@x>", [1_004, 10]),
                ),
                End::Refused(1, m.code("quota")),
            ),
            (
                "a blob id in use",
                with(
                    base(),
                    1,
                    notice_call(11, SUB, 0x61, 0x62, INBOX, 1, 4, "<n@x>", caps),
                ),
                End::Refused(1, m.code("conflict")),
            ),
            (
                "a stale sequence",
                with(base(), 0, relay_begin(9, NOW - 3)),
                End::Refused(0, m.code("stale")),
            ),
            (
                "the writes without relay_begin",
                base()[1..].to_vec(),
                End::Refused(0, m.code("stale")),
            ),
        ];
        refusals(m, e, db, RELAY, cases);
        // write_notice at each cap exactly, its attempt inactive.
        let before = world_state(m, e);
        ok(txn_up(m, e, db, RELAY, &base()));
        let after = world_state(m, e);
        let (email, thread, blob) = (id(0x61), id(0x62), id(0x63));
        let mut want = before.clone();
        want[0] = vec![vec![V::U(11), V::U(0)]];
        want[1] = vec![vec![V::U(1_004), V::U(11), V::U(0), V::U(0), V::U(0)]];
        for r in want[6].iter_mut().filter(|r| r[0] == id(INBOX)) {
            r[6] = V::U(11);
        }
        for r in want[14].iter_mut().filter(|r| r[0] == id(SUB)) {
            r[2] = V::U(2);
            r[3] = email.clone();
            r[4] = V::U(11);
        }
        let grows: &[(usize, Vec<Vec<V>>)] = &[
            (
                2,
                vec![vec![
                    blob.clone(),
                    V::U(4),
                    digest(0x77),
                    V::T(NOW - 3),
                    V::U(11),
                    body(),
                ]],
            ),
            (3, vec![vec![blob.clone()]]),
            (
                4,
                vec![vec![
                    email.clone(),
                    blob.clone(),
                    thread.clone(),
                    V::T(NOW - 3),
                    V::U(4),
                    V::N,
                    V::N,
                    V::N,
                    V::N,
                    V::N,
                    V::N,
                    V::N,
                    V::U(11),
                ]],
            ),
            (5, vec![vec![thread.clone(), V::U(11)]]),
            (7, vec![vec![txt("<n@x>"), email.clone(), V::U(11)]]),
            (8, vec![vec![email.clone(), id(INBOX), V::U(11)]]),
            (
                26,
                vec![
                    vec![V::U(11), V::U(0), V::U(3), V::U(1), email.clone()],
                    vec![V::U(11), V::U(1), V::U(2), V::U(1), thread.clone()],
                    vec![V::U(11), V::U(2), V::U(1), V::U(2), id(INBOX)],
                    vec![V::U(11), V::U(3), V::U(5), V::U(2), id(SUB)],
                ],
            ),
        ];
        for (i, (w, g)) in want.iter().zip(&after).enumerate() {
            match grows.iter().find(|(j, _)| *j == i) {
                Some((_, new)) => grown(&format!("table {i}"), w, g, new),
                None => assert_eq!(g, w, "table {i}"),
            }
        }
        // admit()'s exception: a notice of 0 bytes passes a full body
        // cap; the blob count binds.
        let zero = |cap| {
            vec![
                relay_begin(11, NOW - 3),
                notice_call(12, 0x87, 0x66, 0x67, INBOX, 0x68, 0, "<z@x>", [0, cap]),
            ]
        };
        refusals(
            m,
            e,
            db,
            RELAY,
            vec![(
                "the blob count at its cap",
                zero(11),
                End::Refused(1, m.code("quota")),
            )],
        );
        ok(txn_up(m, e, db, RELAY, &zero(12)));
        assert_eq!(
            dump(m, e, "d2_usage"),
            [vec![V::U(1_004), V::U(12), V::U(0), V::U(0), V::U(0)]]
        );
        super::counters::assert_counted(m, e, &id(ACCOUNT), "two notices");
    });
}
