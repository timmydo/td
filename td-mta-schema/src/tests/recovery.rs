//! Slice 4e's second part: the recovery release and the capacity
//! report, each held to a model written from the PostgreSQL code it
//! replaces.

use super::exec::*;
use super::queue::SEED5;
use super::statements::*;
use std::collections::BTreeMap;
use td_db_server::exec::Upload;

const SEED8: &str = "
command s8_install(epoch bytes(16), blocked bool) for owner {
    insert store_identity (singleton, epoch) values (true, $epoch);
    insert runtime_barrier (singleton, blocked) values (true, $blocked);
    insert queue_expiry_progress (singleton, published_at)
        values (true, 77);
}
command s8_blobs(body blob, accounts [bytes(16); 64]) for owner {
    for x in $accounts {
        insert blob_ids (account, id)
            values (x, x'01010101010101010101010101010101');
        insert blobs (account, id, length, digest, created_at, changed, body)
            values (x, x'01010101010101010101010101010101', 1,
                x'6666666666666666666666666666666666666666666666666666666666666666',
                7, 1, $body);
    }
}
command s8_barrier(blocked bool) for owner {
    update runtime_barrier set blocked = $blocked where singleton = true;
}
command s8_unbarrier() for owner {
    delete from runtime_barrier where singleton = true;
}
command s8_rebarrier() for owner {
    insert runtime_barrier (singleton, blocked) values (true, true);
}
command s8_held_owners(account bytes(16), routes [text(64); 1024]) for owner {
    for route in $routes {
        insert route_owners (account, route_name, destination, generation,
                owner_boot, operation, last_clock, expires_at)
            values ($account, route,
                x'6666666666666666666666666666666666666666666666666666666666666666',
                1, x'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1',
                x'a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2', 10, 99999999);
    }
}
command s8_reopen(account bytes(16), submission bytes(16)) for owner {
    update submissions set completed_at = null
        where account = $account and id = $submission;
}
command s8_complete(account bytes(16), submission bytes(16),
                    notification u8) for owner {
    update submissions set completed_at = 5, notification = $notification,
            notification_email_id = case when $notification = 2
                then $submission else null end
        where account = $account and id = $submission;
}
command s8_accounts(sequence u64, ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert accounts (id, sequence, floor) values (x, $sequence, 0);
    }
}
command s8_devices(account bytes(16), revoked time?, ids [bytes(16); 320])
        for owner {
    for x in $ids {
        insert devices (account, id, salt, verifier, label, created_at,
                creation_digest, revoked_at, revocation_id,
                revocation_digest)
            values ($account, x,
                x'1111111111111111111111111111111111111111111111111111111111111111',
                x'2222222222222222222222222222222222222222222222222222222222222222',
                'phone', 1,
                x'3333333333333333333333333333333333333333333333333333333333333333',
                $revoked, case when $revoked is null then null else x end,
                case when $revoked is null then null else
                    x'4444444444444444444444444444444444444444444444444444444444444444'
                end);
    }
}
command s8_recipients(account bytes(16), submission bytes(16), state u8,
                      next time?, attempted bool, first u32,
                      ids [bytes(16); 250]) for owner {
    for x, n in $ids {
        insert recipients (account, submission_id, ordinal, address, state,
                uncertain, attempt_id, attempt_count, last_attempt_at, phase,
                next_attempt_at, reason, diagnostic, changed)
            values ($account, $submission, $first + n, 'r@example.org', $state,
                case when $state = 7 then true else false end,
                case when $attempted then x end,
                case when $attempted then 2 else 0 end,
                case when $attempted then 900000 end,
                case when $attempted then 3 else 0 end,
                $next, 0, '', 5);
    }
}
command s8_owner(account bytes(16), route text(64), boot bool) for owner {
    insert route_owners (account, route_name, destination, generation,
            owner_boot, operation, last_clock, expires_at)
        values ($account, $route,
            x'6666666666666666666666666666666666666666666666666666666666666666',
            1, case when $boot then x'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1' else null end,
            case when $boot then x'a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2' else null end,
            10, case when $boot then 99999999 else null end);
}
command s8_attempts(account bytes(16), active bool, route text(64),
                    ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert submission_attempts (account, attempt_id, request_digest,
                submission_id, route_name, destination, owner_boot,
                owner_operation, generation, prepared_at, ordinals,
                old_sequence, new_sequence, active)
            values ($account, x,
                x'9999999999999999999999999999999999999999999999999999999999999999',
                x, $route, x'd0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0',
                x'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1',
                x'a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2', 1, 5, x'00000000', 1, 2,
                $active);
    }
}
command s8_reservations(account bytes(16), ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert attempt_final_reservations (account, attempt_id, ordinals)
            values ($account, x, x'00000000');
    }
}
command s8_flag_receipts(account bytes(16), at time, ids [bytes(16); 1024])
        for owner {
    for x in $ids {
        insert flag_receipts (account, operation, request_digest, old_sequence,
                new_sequence, results, created_at)
            values ($account, x,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                1, 2, x'01', $at);
    }
}
command s8_upload_receipts(account bytes(16), at time, ids [bytes(16); 1024])
        for owner {
    for x in $ids {
        insert upload_receipts (account, operation, request_digest, blob_id,
                length, created_at, expires_at, old_sequence, new_sequence)
            values ($account, x,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                x, 1, $at, $at, 1, 2);
    }
}
command s8_draft_receipts(account bytes(16), at time, ids [bytes(16); 1024])
        for owner {
    for x in $ids {
        insert draft_receipts (account, operation, request_digest, email_id,
                blob_id, thread_id, mailbox_id, length, created_at,
                old_sequence, new_sequence)
            values ($account, x,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                x, x, x, x, 1, $at, 1, 2);
    }
}
command s8_mailbox_receipts(account bytes(16), at time, ids [bytes(16); 512])
        for owner {
    for x in $ids {
        insert mailbox_create_receipts (account, operation, request_digest,
                old_sequence, new_sequence, results, created_at)
            values ($account, x,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                1, 2, x'01', $at);
    }
}
command s8_submission_receipts(account bytes(16), at time,
                               ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert submission_receipts (account, operation, request_digest,
                submission_id, blob_id, length, send_at, expires_at,
                old_sequence, new_sequence)
            values ($account, x,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                x, x, 1, $at, $at, 1, 2);
    }
}
command s8_cancel_receipts(account bytes(16), at time, ids [bytes(16); 1024])
        for owner {
    for x in $ids {
        insert submission_cancel_receipts (account, operation, request_digest,
                submission_id, recipient_count, changed_count, completed_at,
                old_sequence, new_sequence, created_at)
            values ($account, x,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                x, 1, 0, 0, 1, 1, $at);
    }
}
command s8_expiry_receipts(account bytes(16), at time, ids [bytes(16); 1024])
        for owner {
    for x in $ids {
        insert submission_expiry_receipts (account, operation, request_digest,
                submission_id, recipient_count, cutoff_at, published_at,
                old_sequence, new_sequence)
            values ($account, x,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                x, 1, 0, $at, 1, 2);
    }
}
command s8_attempt_receipts(account bytes(16), phase u8,
                            ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert attempt_phase_receipts (account, attempt_id, phase,
                request_digest, recipient_count, old_sequence, new_sequence)
            values ($account, x, case when $phase = 3 then 3 else 2 end,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                1, 1, 2);
    }
}
command s8_mailboxes(account bytes(16), ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert mailboxes (account, id, name, parent_id, role, sort_order,
                subscribed, changed)
            values ($account, x, 'm', null, null, 0, true, 1);
    }
}
command s8_log(slot u16, id u64) for owner {
    insert application_logs (slot, id, recorded_ms, profile, event)
        values ($slot, $id, 1, 'p', 'e');
}
command s8_selection_receipt(operation bytes(16), generation u64) for owner {
    insert config_selection_receipts (operation, request_digest, generation,
            version_id)
        values ($operation,
            x'8888888888888888888888888888888888888888888888888888888888888888',
            $generation, x'70707070707070707070707070707070');
}
command s8_settle(account bytes(16), submission bytes(16)) for owner {
    update recipients set state = 4, next_attempt_at = null
        where account = $account and submission_id = $submission
        limit 8;
}
command s8_rcpt_receipts(account bytes(16), ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert attempt_rcpt_receipts (account, attempt_id, phase, request_digest,
                recipient_count, old_sequence, new_sequence)
            values ($account, x, 6,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                1, 1, 2);
    }
}
command s8_command_receipts(account bytes(16), ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert attempt_command_receipts (account, attempt_id, phase, request_digest,
                recipient_count, old_sequence, new_sequence)
            values ($account, x, 7,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                1, 1, 2);
    }
}
command s8_acceptance_receipts(account bytes(16), ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert attempt_acceptance_receipts (account, attempt_id, phase, request_digest,
                recipient_count, old_sequence, new_sequence)
            values ($account, x, 4,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                1, 1, 2);
    }
}
command s8_refusal_receipts(account bytes(16), ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert attempt_refusal_receipts (account, attempt_id, phase, request_digest,
                recipient_count, old_sequence, new_sequence)
            values ($account, x, 5,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                1, 1, 2);
    }
}
command s8_recovery_receipts(account bytes(16), ids [bytes(16); 1024])
        for owner {
    for x in $ids {
        insert attempt_recovery_receipts (account, operation, request_digest,
                attempt_id, recipient_count, old_sequence, new_sequence)
            values ($account, x,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                x, 1, 1, 2);
    }
}
query d8_expiry_scan(account bytes(16), cutoff time) for owner {
    select count(*) from submission_expiry_receipts
    where account = $account and published_at >= $cutoff
    limit 1025 scan 4096
}
query d8_identity() for owner {
    select epoch from store_identity where singleton = true
}
query d8_barrier() for owner {
    select blocked from runtime_barrier where singleton = true
}
query d8_progress() for owner {
    select published_at from queue_expiry_progress where singleton = true
}
query d8_accounts() for owner {
    select id, sequence, floor from accounts order by key limit 4096
}
query d8_recipients(account bytes(16)) for owner {
    select submission_id, ordinal, state, uncertain, attempt_count, phase,
        next_attempt_at, reason, diagnostic
    from recipients where account = $account order by key limit 4096
}
query d8_submissions(account bytes(16)) for owner {
    select id, completed_at, notification from submissions
    where account = $account order by key limit 4096
}
query d8_attempts(account bytes(16)) for owner {
    select attempt_id, active from submission_attempts
    where account = $account order by key limit 4096
}
query d8_owners(account bytes(16)) for owner {
    select route_name, owner_boot, operation, expires_at from route_owners
    where account = $account order by key limit 4096
}
query d8_reservations(account bytes(16)) for owner {
    select attempt_id from attempt_final_reservations
    where account = $account order by key limit 4096
}
";

const OLD_EPOCH: u8 = 0xE0;
const NEW_EPOCH: u8 = 0xE1;
const UTC: i64 = 5_000_000;
const DIAGNOSTIC: &str = "Restored backup: delivery outcome unknown; automatic resend disabled";
const OTHER: u8 = 2;
const OTHER_BIG: u8 = 0x3F;

type Call = (&'static str, Vec<A>);
/// An account's submissions with their pending ordinals, in key order.
type Plan = Vec<(V, Vec<(V, Vec<u64>)>)>;
/// Recipients to seed: submission, its count, state, retry, attempted,
/// ordinals from and to.
type Seed = (u8, u64, u64, Option<i64>, bool, u64, u64);

fn source() -> String {
    format!("{}{SEED}{SEED5}{SEED8}", crate::SCHEMA)
}

/// The fixture, the store's singletons at OLD_EPOCH with the barrier
/// raised, and the fixture's active device revoked.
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
        ok(m.txn(
            e,
            OWNER,
            &[
                ("s8_install", vec![a(id(OLD_EPOCH)), a(V::B(true))]),
                (
                    "seed_revoke",
                    vec![a(id(ACCOUNT)), a(id(DEVICE)), t(NOW - 1)],
                ),
            ],
        ));
        f(&mut m, db, e, clock);
    });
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

/// Every page of `name`, following tokens: the rows and the cuts.
fn pages(m: &mut Mta<'_>, e: &Eng<'_>, name: &str, args: &[A]) -> (Vec<Vec<V>>, usize) {
    let mut out = vec![];
    let mut cuts = 0;
    let mut cont: Option<Vec<u8>> = None;
    loop {
        let (d, rows, next) = m.page(e, OWNER, name, args, cont.as_deref()).unwrap();
        out.extend(rows);
        if !d.partial {
            return (out, cuts);
        }
        cuts += 1;
        cont = Some(next);
    }
}

/// New accounts at sequence 4, each with the blob 0x01 their
/// submissions transmit.
fn accounts(m: &mut Mta<'_>, e: &mut Eng<'_>, db: &SDb<'_>, which: &[u8]) {
    ok(m.txn(e, OWNER, &[("s8_accounts", vec![u(4), ids(which)])]));
    let ticket = upload(db, b"x");
    let ups = [Upload {
        add: ticket.add(),
        trigrams: None,
    }];
    let call = (
        "s8_blobs",
        vec![a(V::Blob(td_db::checksum::sha256(b"x"))), ids(which)],
    );
    assert_eq!(
        m.txn_op(e, OWNER, [0; 16], &[call], &ups),
        End::Committed(vec![])
    );
}

fn refused(m: &Mta<'_>, call: u16, code: &str) -> End {
    End::Refused(call, m.code(code))
}

// ---- the release -----------------------------------------------------------

fn quarantine(epoch: u8, account: u8, submission: V) -> Call {
    quarantine_from(epoch, account, submission, 0)
}

fn quarantine_from(epoch: u8, account: u8, submission: V, first: u64) -> Call {
    (
        "recovery_quarantine",
        vec![
            a(id(epoch)),
            a(id(account)),
            a(submission),
            u(first),
            t(UTC),
        ],
    )
}

fn clear_attempts(epoch: u8, account: u8) -> Call {
    ("recovery_attempts", vec![a(id(epoch)), a(id(account))])
}

fn clear_owners(epoch: u8, account: u8) -> Call {
    ("recovery_owners", vec![a(id(epoch)), a(id(account))])
}

fn per_account(epoch: u8, account: u8) -> Call {
    ("recovery_account", vec![a(id(epoch)), a(id(account))])
}

fn release(epoch: u8, new: V) -> Call {
    ("recovery_release", vec![a(id(epoch)), a(new)])
}

/// Every account's pending recipients, walked by keyset from (all
/// zeros, 0): whole pages continue from the last row's next ordinal
/// (checked; the next submission at ordinal 1,000's place).
fn pending(m: &mut Mta<'_>, e: &Eng<'_>, account: &V) -> (Vec<Vec<V>>, usize) {
    let (mut out, mut cuts) = (vec![], 0);
    let (mut after, mut ordinal) = (V::By(vec![0; 16]), 0u64);
    loop {
        let (rows, c) = pages(
            m,
            e,
            "recovery_pending",
            &[a(account.clone()), a(after.clone()), u(ordinal)],
        );
        cuts += c;
        let whole = rows.len() == 4096;
        let last = rows.last().cloned();
        out.extend(rows);
        match last {
            Some(r) if whole => {
                after = r[0].clone();
                ordinal = r[1].u().checked_add(1).unwrap();
            }
            _ => return (out, cuts),
        }
    }
}

/// The port of release(): the snapshot's checks, a quarantine a
/// submission, the per-account rewrites, a snapshot finding nothing
/// pending, the release. The report's two counts, or the refusal.
fn release_port(
    m: &mut Mta<'_>,
    e: &mut Eng<'_>,
    old: u8,
    new: u8,
) -> Result<(u64, u64), &'static str> {
    if !pages(m, e, "recovery_active_devices", &[]).0.is_empty() {
        return Err("ActiveCredentials");
    }
    let accounts = pages(m, e, "recovery_accounts", &[a(V::By(vec![0; 16]))]).0;
    if accounts.iter().any(|r| r[1].u() == 0) {
        return Err("Integrity");
    }
    let mut plan: Plan = vec![];
    for r in &accounts {
        let rows = pending(m, e, &r[0]).0;
        if rows.iter().any(|p| p[2] != V::N || p[3].u() != 0) {
            return Err("Integrity");
        }
        let mut subs: Vec<(V, Vec<u64>)> = vec![];
        for p in &rows {
            match subs.last_mut() {
                Some((sub, ords)) if *sub == p[0] => ords.push(p[1].u()),
                _ => subs.push((p[0].clone(), vec![p[1].u()])),
            }
        }
        plan.push((r[0].clone(), subs));
    }
    let (mut quarantined, mut completed) = (0, 0);
    for (account, subs) in &plan {
        let account = account.by()[0];
        for (sub, ords) in subs {
            // From each next pending ordinal the snapshot read; a call
            // returns at most 256, in order.
            let mut at = 0;
            while let Some(&first) = ords.get(at) {
                let rows = ok(m.txn(
                    e,
                    OWNER,
                    &[quarantine_from(old, account, sub.clone(), first)],
                ));
                assert!(!rows.is_empty() && rows.len() <= 256);
                let got: Vec<u64> = rows.iter().map(|r| r[0].u()).collect();
                assert_eq!(got, ords[at..at + got.len()]);
                at += got.len();
            }
            quarantined += ords.len() as u64;
            completed += 1;
        }
        while ok(m.txn(e, OWNER, &[clear_attempts(old, account)])) == [vec![V::B(true)]] {}
        while ok(m.txn(e, OWNER, &[clear_owners(old, account)])) == [vec![V::B(true)]] {}
        ok(m.txn(e, OWNER, &[per_account(old, account)]));
    }
    for r in &accounts {
        assert!(pending(m, e, &r[0]).0.is_empty());
    }
    ok(m.txn(e, OWNER, &[release(old, id(new))]));
    Ok((quarantined, completed))
}

const SUB_A: u8 = 0x90;
const SUB_DONE: u8 = 0x91;
const SUB_TERMINAL: u8 = 0x92;
const SUB_B: u8 = 0x93;

fn recipients(
    account: u8,
    sub: u8,
    state: u64,
    next: Option<i64>,
    attempted: bool,
    first: u64,
    n: u16,
) -> Call {
    (
        "s8_recipients",
        vec![
            a(id(account)),
            a(id(sub)),
            u(state),
            next.map_or(null(), t),
            a(V::B(attempted)),
            u(first),
            nids(0..n, 0x01),
        ],
    )
}

fn submission(account: u8, sub: u8, count: u64, completed: Option<i64>, notification: u64) -> Call {
    (
        "s5_submission",
        vec![
            a(id(account)),
            a(id(sub)),
            u(count),
            t(99_999_999),
            completed.map_or(null(), t),
            u(notification),
        ],
    )
}

/// Two accounts' queues: pending recipients in every pending state,
/// terminal ones, active and inactive attempts, a reservation, owners
/// held and free.
fn seed_queues(m: &mut Mta<'_>, e: &mut Eng<'_>, db: &SDb<'_>) {
    accounts(m, e, db, &[OTHER]);
    ok(m.txn(
        e,
        OWNER,
        &[
            submission(ACCOUNT, SUB_A, 6, None, 0),
            // ordinals 0 to 5: queued, in flight (attempted), deferred
            // with a retry, failed without one, delivered, canceled.
            recipients(ACCOUNT, SUB_A, 1, Some(NOW), false, 0, 1),
            recipients(ACCOUNT, SUB_A, 2, None, true, 1, 1),
            recipients(ACCOUNT, SUB_A, 7, Some(NOW + 5), true, 2, 1),
            recipients(ACCOUNT, SUB_A, 7, None, true, 3, 1),
            recipients(ACCOUNT, SUB_A, 4, None, true, 4, 1),
            recipients(ACCOUNT, SUB_A, 6, None, false, 5, 1),
            submission(ACCOUNT, SUB_DONE, 2, None, 0),
            recipients(ACCOUNT, SUB_DONE, 5, None, true, 0, 2),
            submission(ACCOUNT, SUB_TERMINAL, 1, Some(NOW - 9), 2),
            recipients(ACCOUNT, SUB_TERMINAL, 4, None, true, 0, 1),
            submission(OTHER, SUB_B, 3, None, 0),
            recipients(OTHER, SUB_B, 3, Some(NOW), false, 0, 3),
            (
                "s8_attempts",
                vec![a(id(ACCOUNT)), a(V::B(true)), s("r1"), ids(&[0xA1])],
            ),
            (
                "s8_attempts",
                vec![a(id(ACCOUNT)), a(V::B(true)), s("r2"), ids(&[0xA2])],
            ),
            (
                "s8_attempts",
                vec![a(id(ACCOUNT)), a(V::B(false)), s("r1"), ids(&[0xA3])],
            ),
            (
                "s8_attempts",
                vec![a(id(OTHER)), a(V::B(true)), s("r1"), ids(&[0xA4])],
            ),
            ("s8_reservations", vec![a(id(ACCOUNT)), ids(&[0xA1])]),
            ("s8_reservations", vec![a(id(OTHER)), ids(&[0xA4])]),
            ("s8_owner", vec![a(id(ACCOUNT)), s("r1"), a(V::B(true))]),
            ("s8_owner", vec![a(id(ACCOUNT)), s("r2"), a(V::B(false))]),
            ("s8_owner", vec![a(id(OTHER)), s("r1"), a(V::B(true))]),
        ],
    ));
}

/// Everything release() reads or writes, for the model and "nothing
/// applied".
fn world(m: &mut Mta<'_>, e: &Eng<'_>) -> Vec<Vec<Vec<V>>> {
    let mut out = vec![
        m.query(e, OWNER, "d8_identity", &[]),
        m.query(e, OWNER, "d8_barrier", &[]),
        m.query(e, OWNER, "d8_progress", &[]),
        m.query(e, OWNER, "d8_accounts", &[]),
    ];
    for acct in [ACCOUNT, OTHER] {
        for d in [
            "d8_recipients",
            "d8_submissions",
            "d8_attempts",
            "d8_owners",
            "d8_reservations",
        ] {
            out.push(m.all(e, OWNER, d, &[a(id(acct))]));
        }
    }
    out
}

fn is_pending(state: u64, next: &V) -> bool {
    matches!(state, 1..=3) || (state == 7 && *next != V::N)
}

/// release()'s writes over `world`'s dumps: the quarantine's UPDATE and
/// its submissions', the attempts, owners, reservations, floors,
/// progress, epoch and barrier. Its report's two counts.
fn release_model(w: &mut [Vec<Vec<V>>], new: u8) -> (u64, u64) {
    w[0] = vec![vec![id(new)]];
    w[1] = vec![vec![V::B(false)]];
    w[2] = vec![vec![V::N]];
    for r in w[3].iter_mut() {
        r[2] = r[1].clone();
    }
    let (mut quarantined, mut completed) = (0, 0);
    for base in [4, 9] {
        let mut hit = vec![];
        for r in w[base].iter_mut() {
            if is_pending(r[2].u(), &r[6]) {
                r[2] = V::U(7);
                r[3] = V::B(true);
                r[5] = V::U(if r[4].u() == 0 { 0 } else { 4 });
                r[6] = V::N;
                r[7] = V::U(10);
                r[8] = txt(DIAGNOSTIC);
                quarantined += 1;
                hit.push(r[0].clone());
            }
        }
        for s in w[base + 1].iter_mut() {
            if hit.contains(&s[0]) {
                s[1] = V::T(UTC);
                s[2] = V::U(1);
                completed += 1;
            }
        }
        for r in w[base + 2].iter_mut() {
            r[1] = V::B(false);
        }
        for r in w[base + 3].iter_mut() {
            r[1] = V::N;
            r[2] = V::N;
            r[3] = V::N;
        }
        w[base + 4].clear();
    }
    (quarantined, completed)
}

#[test]
fn the_release_rewrites_what_postgres_rewrites() {
    with_world(32, |m, db, e, _| {
        seed_queues(m, e, db);
        let mut want = world(m, e);
        let report = release_model(&mut want, NEW_EPOCH);
        assert_eq!(report, (6, 2));
        assert_eq!(release_port(m, e, OLD_EPOCH, NEW_EPOCH), Ok(report));
        assert_eq!(world(m, e), want);
    });
}

#[test]
fn the_release_s_guards_refuse_and_apply_nothing() {
    with_world(32, |m, db, e, _| {
        seed_queues(m, e, db);
        let before = world(m, e);
        let sub = id(SUB_A);
        let mut cases: Vec<(&str, Vec<Call>, End)> = vec![
            (
                "a quarantine under another epoch",
                vec![quarantine(NEW_EPOCH, ACCOUNT, sub.clone())],
                refused(m, 0, "epoch"),
            ),
            (
                "an account's rewrites under another epoch",
                vec![per_account(NEW_EPOCH, ACCOUNT)],
                refused(m, 0, "epoch"),
            ),
            (
                "the release under another epoch",
                vec![release(NEW_EPOCH, id(0xE2))],
                refused(m, 0, "epoch"),
            ),
            (
                "a new epoch equal to the old",
                vec![release(OLD_EPOCH, id(OLD_EPOCH))],
                refused(m, 0, "integrity"),
            ),
            (
                "an all-zero new epoch",
                vec![release(OLD_EPOCH, V::By(vec![0; 16]))],
                refused(m, 0, "integrity"),
            ),
            (
                "a negative utc, which release() refuses as Input",
                vec![{
                    let mut q = quarantine(OLD_EPOCH, ACCOUNT, sub.clone());
                    q.1[4] = t(-1);
                    q
                }],
                refused(m, 0, "integrity"),
            ),
            (
                "a submission without a pending recipient, after one with",
                vec![
                    quarantine(OLD_EPOCH, ACCOUNT, sub.clone()),
                    quarantine(OLD_EPOCH, ACCOUNT, id(SUB_DONE)),
                ],
                refused(m, 1, "stale"),
            ),
            (
                "the release after an account's rewrites, under another epoch",
                vec![
                    per_account(OLD_EPOCH, ACCOUNT),
                    release(NEW_EPOCH, id(0xE2)),
                ],
                refused(m, 1, "epoch"),
            ),
        ];
        for (what, calls, want) in cases.drain(..) {
            assert_eq!(m.txn(e, OWNER, &calls), want, "{what}");
            assert_eq!(world(m, e), before, "{what}");
        }
        // The barrier lowered: every step refuses BarrierRequired, and
        // under another epoch Epoch first, as release() compares the
        // epoch before blocked().
        ok(m.txn(e, OWNER, &[("s8_barrier", vec![a(V::B(false))])]));
        let steps = |epoch: u8| {
            [
                quarantine(epoch, ACCOUNT, id(SUB_A)),
                clear_attempts(epoch, ACCOUNT),
                clear_owners(epoch, ACCOUNT),
                per_account(epoch, ACCOUNT),
                release(epoch, id(0xE2)),
            ]
        };
        let before = world(m, e);
        for (epoch, code) in [(OLD_EPOCH, "barrier"), (NEW_EPOCH, "epoch")] {
            for call in steps(epoch) {
                let what = call.0;
                assert_eq!(
                    m.txn(e, OWNER, &[call]),
                    refused(m, 0, code),
                    "{what} {code}"
                );
                assert_eq!(world(m, e), before, "{what} {code}");
            }
        }
        // No barrier row: Integrity, as blocked() reads it; Epoch still
        // first.
        ok(m.txn(e, OWNER, &[("s8_unbarrier", vec![])]));
        let before = world(m, e);
        for (epoch, code) in [(OLD_EPOCH, "integrity"), (NEW_EPOCH, "epoch")] {
            for call in steps(epoch) {
                let what = call.0;
                assert_eq!(
                    m.txn(e, OWNER, &[call]),
                    refused(m, 0, code),
                    "{what} {code}"
                );
                assert_eq!(world(m, e), before, "{what} {code}");
            }
        }
        // Raised again, each step commits; the release refuses until the
        // cleanup is done: a pending recipient, an active attempt, a
        // reservation and a route lease, each alone (Integrity, nothing applied).
        ok(m.txn(e, OWNER, &[("s8_rebarrier", vec![])]));
        ok(m.txn(e, OWNER, &[quarantine(OLD_EPOCH, ACCOUNT, sub)]));
        ok(m.txn(e, OWNER, &[per_account(OLD_EPOCH, ACCOUNT)]));
        ok(m.txn(e, OWNER, &[per_account(OLD_EPOCH, OTHER)]));
        let refuse_release = |m: &mut Mta<'_>, e: &mut Eng<'_>, what: &str| {
            let before = world(m, e);
            assert_eq!(
                m.txn(e, OWNER, &[release(OLD_EPOCH, id(NEW_EPOCH))]),
                refused(m, 0, "integrity"),
                "{what}"
            );
            assert_eq!(world(m, e), before, "{what}");
        };
        refuse_release(m, e, "OTHER's pending recipients");
        ok(m.txn(e, OWNER, &[quarantine(OLD_EPOCH, OTHER, id(SUB_B))]));
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s8_attempts",
                vec![a(id(OTHER)), a(V::B(true)), s("r5"), ids(&[0xA6])],
            )],
        ));
        refuse_release(m, e, "an active attempt");
        ok(m.txn(e, OWNER, &[per_account(OLD_EPOCH, OTHER)]));
        ok(m.txn(
            e,
            OWNER,
            &[("s8_reservations", vec![a(id(OTHER)), ids(&[0xA4])])],
        ));
        refuse_release(m, e, "a reservation");
        ok(m.txn(e, OWNER, &[per_account(OLD_EPOCH, OTHER)]));
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s8_held_owners",
                vec![a(id(OTHER)), A::Arr(vec![txt("missed")])],
            )],
        ));
        refuse_release(m, e, "a route lease");
        assert_eq!(
            ok(m.txn(e, OWNER, &[clear_owners(OLD_EPOCH, OTHER)])),
            [vec![V::B(false)]]
        );
        ok(m.txn(e, OWNER, &[release(OLD_EPOCH, id(NEW_EPOCH))]));
        assert_eq!(m.query(e, OWNER, "d8_identity", &[]), [vec![id(NEW_EPOCH)]]);
    });
}

#[test]
fn an_interrupted_quarantine_resumes() {
    with_world(64, |m, db, e, _| {
        // 1,000 pending recipients of one open submission.
        accounts(m, e, db, &[OTHER]);
        let mut seeds = vec![submission(OTHER, 0x96, 1000, None, 0)];
        for first in [0u64, 250, 500, 750] {
            seeds.push(recipients(OTHER, 0x96, 1, None, false, first, 250));
        }
        ok(m.txn(e, OWNER, &seeds));
        let mut want = world(m, e);
        let report = release_model(&mut want, NEW_EPOCH);
        assert_eq!(report, (1000, 1));
        // The first batch of 256, then the release is cut short: the
        // submission stays open while recipients remain pending.
        let q = ok(m.txn(e, OWNER, &[quarantine_from(OLD_EPOCH, OTHER, id(0x96), 0)]));
        assert_eq!(q.len(), 256);
        assert_eq!(
            m.query(e, OWNER, "d8_submissions", &[a(id(OTHER))]),
            [vec![id(0x96), V::N, V::U(0)]]
        );
        // Run again from a new snapshot, it finishes what is left: the
        // other 744, the submission completed once, then the release.
        assert_eq!(release_port(m, e, OLD_EPOCH, NEW_EPOCH), Ok((744, 1)));
        assert_eq!(world(m, e), want);
    });
}

#[test]
fn a_quarantine_refuses_a_closed_submission() {
    with_world(32, |m, db, e, _| {
        accounts(m, e, db, &[OTHER]);
        ok(m.txn(
            e,
            OWNER,
            &[
                submission(OTHER, 0x96, 1, None, 0),
                recipients(OTHER, 0x96, 1, None, false, 0, 1),
            ],
        ));
        // Completed, and notified (2) or pending its notice (1), with a
        // recipient still pending: Integrity, nothing applied.
        for (completed, notification) in [(true, 0), (false, 1), (true, 2)] {
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "s8_complete",
                    vec![a(id(OTHER)), a(id(0x96)), u(notification)],
                )],
            ));
            if !completed {
                ok(m.txn(e, OWNER, &[("s8_reopen", vec![a(id(OTHER)), a(id(0x96))])]));
            }
            let before = world(m, e);
            assert_eq!(
                m.txn(e, OWNER, &[quarantine(OLD_EPOCH, OTHER, id(0x96))]),
                refused(m, 0, "integrity"),
                "{completed} {notification}"
            );
            assert_eq!(world(m, e), before);
        }
        // Open and unnotified again, it is quarantined and completed.
        ok(m.txn(
            e,
            OWNER,
            &[("s8_complete", vec![a(id(OTHER)), a(id(0x96)), u(0)])],
        ));
        ok(m.txn(e, OWNER, &[("s8_reopen", vec![a(id(OTHER)), a(id(0x96))])]));
        assert_eq!(
            ok(m.txn(e, OWNER, &[quarantine(OLD_EPOCH, OTHER, id(0x96))])),
            [vec![V::U(0)]]
        );
        assert_eq!(
            m.query(e, OWNER, "d8_submissions", &[a(id(OTHER))]),
            [vec![id(0x96), V::T(UTC), V::U(1)]]
        );
    });
}

#[test]
fn an_account_s_rewrites_refuse_what_they_cannot_finish() {
    with_world(96, |m, db, e, _| {
        // The final rewrite accepts one page of each ledger.
        // Excess rows must leave the whole rewrite unapplied.
        let (at_attempts, over_attempts) = (0x41u8, 0x42u8);
        let (at_owners, over_owners) = (0x43u8, 0x44u8);
        let (at_reservations, over_reservations) = (0x45u8, 0x46u8);
        accounts(
            m,
            e,
            db,
            &[
                at_attempts,
                over_attempts,
                at_owners,
                over_owners,
                at_reservations,
                over_reservations,
            ],
        );
        for (acct, n) in [(at_attempts, 64u16), (over_attempts, 1025)] {
            let calls: Vec<Call> = (0..n)
                .map(|i| {
                    (
                        "s8_attempts",
                        vec![
                            a(id(acct)),
                            a(V::B(true)),
                            s(&format!("r{i}")),
                            nids(i..i + 1, 0x0A),
                        ],
                    )
                })
                .collect();
            for chunk in calls.chunks(400) {
                ok(m.txn(e, OWNER, chunk));
            }
        }
        let page = m.all(
            e,
            OWNER,
            "abandoned_attempts",
            &[a(id(over_attempts)), s("")],
        );
        assert_eq!(page.len(), 1024);
        let after = page.last().unwrap()[2].clone();
        let rest = m.all(
            e,
            OWNER,
            "abandoned_attempts",
            &[a(id(over_attempts)), a(after.clone())],
        );
        assert_eq!(rest.len(), 1);
        assert!(rest[0][2] > after);
        for (acct, n) in [(at_owners, 64u16), (over_owners, 1025)] {
            let routes: Vec<V> = (0..n).map(|i| txt(&format!("o{i}"))).collect();
            for chunk in routes.chunks(1024) {
                ok(m.txn(
                    e,
                    OWNER,
                    &[("s8_held_owners", vec![a(id(acct)), A::Arr(chunk.to_vec())])],
                ));
            }
        }
        // A reservation is an attempt's (its foreign key): 1,024
        // inactive attempts, and 64 active ones with 961 inactive. The
        // latter cohort passes the active page and fails on reservations.
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s8_attempts",
                vec![
                    a(id(at_reservations)),
                    a(V::B(false)),
                    s("r"),
                    nids(0..1024, 0x0B),
                ],
            )],
        ));
        let calls: Vec<Call> = (0..64u16)
            .map(|i| {
                (
                    "s8_attempts",
                    vec![
                        a(id(over_reservations)),
                        a(V::B(true)),
                        s(&format!("r{i}")),
                        nids(i..i + 1, 0x0B),
                    ],
                )
            })
            .collect();
        for chunk in calls.chunks(400) {
            ok(m.txn(e, OWNER, chunk));
        }
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s8_attempts",
                vec![
                    a(id(over_reservations)),
                    a(V::B(false)),
                    s("r"),
                    nids(64..1025, 0x0B),
                ],
            )],
        ));
        for (acct, n) in [(at_reservations, 1024u16), (over_reservations, 1025)] {
            let mut at = 0;
            while at < n {
                let end = (at + 1024).min(n);
                ok(m.txn(
                    e,
                    OWNER,
                    &[("s8_reservations", vec![a(id(acct)), nids(at..end, 0x0B)])],
                ));
                at = end;
            }
        }
        let dump = |m: &mut Mta<'_>, e: &Eng<'_>, acct: u8| -> Vec<Vec<Vec<V>>> {
            let mut out: Vec<Vec<Vec<V>>> = ["d8_attempts", "d8_owners", "d8_reservations"]
                .iter()
                .map(|d| m.all(e, OWNER, d, &[a(id(acct))]))
                .collect();
            out.push(m.query(e, OWNER, "d8_accounts", &[]));
            out
        };
        for acct in [over_attempts, over_owners, over_reservations] {
            let before = dump(m, e, acct);
            assert_eq!(
                m.txn(e, OWNER, &[per_account(OLD_EPOCH, acct)]),
                refused(m, 0, "integrity"),
                "{acct:x}"
            );
            assert_eq!(dump(m, e, acct), before, "{acct:x}");
        }
        assert_eq!(
            m.txn(e, OWNER, &[clear_attempts(NEW_EPOCH, over_attempts)]),
            refused(m, 0, "epoch")
        );
        for left in (0..16).rev().map(|n| n * 64 + 1).chain([0usize, 0]) {
            let pending = ok(m.txn(e, OWNER, &[clear_attempts(OLD_EPOCH, over_attempts)]));
            assert_eq!(pending, [vec![V::B(left > 0)]]);
            assert_eq!(
                dump(m, e, over_attempts)[0]
                    .iter()
                    .filter(|r| r[1] == V::B(true))
                    .count(),
                left
            );
            if left == 65 {
                assert_eq!(
                    m.txn(e, OWNER, &[per_account(OLD_EPOCH, over_attempts)]),
                    refused(m, 0, "integrity")
                );
            }
        }
        ok(m.txn(e, OWNER, &[per_account(OLD_EPOCH, over_attempts)]));
        assert_eq!(
            m.txn(e, OWNER, &[clear_owners(NEW_EPOCH, over_owners)]),
            refused(m, 0, "epoch")
        );
        for left in (0..16).rev().map(|n| n * 64 + 1).chain([0usize, 0]) {
            let pending = ok(m.txn(e, OWNER, &[clear_owners(OLD_EPOCH, over_owners)]));
            assert_eq!(pending, [vec![V::B(left > 0)]]);
            assert_eq!(
                dump(m, e, over_owners)[1]
                    .iter()
                    .filter(|r| r[1] != V::N)
                    .count(),
                left
            );
            if left == 65 {
                assert_eq!(
                    m.txn(e, OWNER, &[per_account(OLD_EPOCH, over_owners)]),
                    refused(m, 0, "integrity")
                );
            }
        }
        ok(m.txn(e, OWNER, &[per_account(OLD_EPOCH, over_owners)]));
        for acct in [at_attempts, at_owners, at_reservations] {
            ok(m.txn(e, OWNER, &[per_account(OLD_EPOCH, acct)]));
            let after = dump(m, e, acct);
            assert!(after[0].iter().all(|r| r[1] == V::B(false)), "{acct:x}");
            assert!(after[1].iter().all(|r| r[1] == V::N), "{acct:x}");
            assert!(after[2].is_empty(), "{acct:x}");
        }
        // An account that does not exist, and one at sequence 0:
        // Integrity.
        ok(m.txn(e, OWNER, &[("s8_accounts", vec![u(0), ids(&[0x47])])]));
        for acct in [0x48u8, 0x47] {
            assert_eq!(
                m.txn(e, OWNER, &[clear_attempts(OLD_EPOCH, acct)]),
                refused(m, 0, "integrity"),
                "{acct:x}"
            );
            assert_eq!(
                m.txn(e, OWNER, &[clear_owners(OLD_EPOCH, acct)]),
                refused(m, 0, "integrity"),
                "{acct:x}"
            );
            assert_eq!(
                m.txn(e, OWNER, &[per_account(OLD_EPOCH, acct)]),
                refused(m, 0, "integrity"),
                "{acct:x}"
            );
        }
    });
}

#[test]
fn the_release_s_snapshot_refuses_as_postgres_s_checks() {
    with_world(32, |m, db, e, _| {
        seed_queues(m, e, db);
        // An active device anywhere: ActiveCredentials.
        ok(m.txn(
            e,
            OWNER,
            &[("s8_devices", vec![a(id(OTHER)), null(), ids(&[0x21])])],
        ));
        assert_eq!(
            release_port(m, e, OLD_EPOCH, NEW_EPOCH),
            Err("ActiveCredentials")
        );
        ok(m.txn(
            e,
            OWNER,
            &[("seed_revoke", vec![a(id(OTHER)), a(id(0x21)), t(NOW)])],
        ));
        // A pending recipient of a completed submission, and of a
        // notified one: Integrity.
        ok(m.txn(
            e,
            OWNER,
            &[
                submission(OTHER, 0x94, 1, Some(NOW), 0),
                recipients(OTHER, 0x94, 1, None, false, 0, 1),
            ],
        ));
        let before = world(m, e);
        assert_eq!(release_port(m, e, OLD_EPOCH, NEW_EPOCH), Err("Integrity"));
        assert_eq!(world(m, e), before);
        ok(m.txn(e, OWNER, &[("s8_settle", vec![a(id(OTHER)), a(id(0x94))])]));
        ok(m.txn(
            e,
            OWNER,
            &[
                submission(OTHER, 0x95, 1, None, 1),
                recipients(OTHER, 0x95, 2, None, true, 0, 1),
            ],
        ));
        assert_eq!(release_port(m, e, OLD_EPOCH, NEW_EPOCH), Err("Integrity"));
        ok(m.txn(e, OWNER, &[("s8_settle", vec![a(id(OTHER)), a(id(0x95))])]));
        // An account at sequence 0: Integrity.
        ok(m.txn(e, OWNER, &[("s8_accounts", vec![u(0), ids(&[0x03])])]));
        assert_eq!(release_port(m, e, OLD_EPOCH, NEW_EPOCH), Err("Integrity"));
        ok(m.txn(e, OWNER, &[("s5_sequence", vec![a(id(0x03)), u(1)])]));
        // Then it releases.
        let mut want = world(m, e);
        let report = release_model(&mut want, NEW_EPOCH);
        assert_eq!(release_port(m, e, OLD_EPOCH, NEW_EPOCH), Ok(report));
        assert_eq!(world(m, e), want);
    });
}

#[test]
fn the_release_s_reads_continue_past_their_pages() {
    with_world(64, |m, db, e, _| {
        // 4,200 revoked devices across 14 accounts ahead of an active
        // one. The active index skips the entire revoked set.
        let many: Vec<u8> = (0x30..0x3E).collect();
        ok(m.txn(e, OWNER, &[("s8_accounts", vec![u(4), ids(&many)])]));
        for acct in &many {
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "s8_devices",
                    vec![a(id(*acct)), t(NOW - 1), nids(0..300, 0x0D)],
                )],
            ));
        }
        let (rows, cuts) = pages(m, e, "recovery_active_devices", &[]);
        assert_eq!(rows, Vec::<Vec<V>>::new());
        assert_eq!(cuts, 0);
        accounts(m, e, db, &[0x3F]);
        ok(m.txn(
            e,
            OWNER,
            &[("s8_devices", vec![a(id(0x3F)), null(), ids(&[0x22])])],
        ));
        let (rows, cuts) = pages(m, e, "recovery_active_devices", &[]);
        assert_eq!(rows, [vec![id(0x3F), id(0x22)]]);
        assert_eq!(cuts, 0);
        // Six submissions' recipients, 4,396 of them pending: 0x95's
        // ordinals 900 on (900 delivered ahead), 0x96 to 0x98's 1,000
        // each, 0x99's from 4 (four delivered ahead), 0x9a's 300. The
        // first page of 4,096 ends at (0x99, 999) and the walk's next
        // key is (0x99, 1,000), past the submission's last ordinal.
        let o = OTHER_BIG;
        let plan: &[Seed] = &[
            (0x95, 1000, 4, None, true, 0, 900),
            (0x95, 1000, 7, Some(NOW + 5), true, 900, 1000),
            (0x96, 1000, 1, None, false, 0, 1000),
            (0x97, 1000, 2, None, true, 0, 1000),
            (0x98, 1000, 7, Some(NOW), true, 0, 1000),
            (0x99, 1000, 4, None, true, 0, 4),
            (0x99, 1000, 3, Some(NOW), true, 4, 1000),
            (0x9A, 300, 1, None, false, 0, 300),
        ];
        for &(sub, count, state, next, attempted, from, to) in plan {
            if from == 0 {
                ok(m.txn(e, OWNER, &[submission(o, sub, count, None, 0)]));
            }
            let mut at = from;
            while at < to {
                let n = (to - at).min(250);
                ok(m.txn(
                    e,
                    OWNER,
                    &[recipients(o, sub, state, next, attempted, at, n as u16)],
                ));
                at += n;
            }
        }
        let want: Vec<(V, u64)> = (900..1000)
            .map(|r| (id(0x95), r))
            .chain(
                [0x96, 0x97, 0x98]
                    .into_iter()
                    .flat_map(|s| (0..1000).map(move |r| (id(s), r))),
            )
            .chain((4..1000).map(|r| (id(0x99), r)))
            .chain((0..300).map(|r| (id(0x9A), r)))
            .collect();
        let (rows, cuts) = pending(m, e, &id(o));
        let got: Vec<(V, u64)> = rows.iter().map(|r| (r[0].clone(), r[1].u())).collect();
        assert_eq!(got, want);
        // Its join reads each submission: the walk is cut by its
        // storage reads and resumed by token, every row once in order.
        assert!(cuts > 0);
        let zero = || a(V::By(vec![0; 16]));
        let first = m.all(e, OWNER, "recovery_pending", &[a(id(o)), zero(), u(0)]);
        assert_eq!(first.len(), 4096);
        assert_eq!(
            first.last().map(|r| (r[0].clone(), r[1].u())),
            Some((id(0x99), 999))
        );
        let second = m.all(
            e,
            OWNER,
            "recovery_pending",
            &[a(id(o)), a(id(0x99)), u(1000)],
        );
        assert_eq!(second.len(), 300);
        assert_eq!((second[0][0].clone(), second[0][1].u()), (id(0x9A), 0));
        // From (0x99, 999) inclusive: that row first.
        let at = m.all(
            e,
            OWNER,
            "recovery_pending",
            &[a(id(o)), a(id(0x99)), u(999)],
        );
        assert_eq!((at.len(), at[0][1].u()), (301, 999));
        // The quarantine reads by the primary key past 900 delivered
        // recipients to 0x95's 100 pending ones.
        ok(m.txn(e, OWNER, &[("s8_barrier", vec![a(V::B(true))])]));
        let q = ok(m.txn(e, OWNER, &[quarantine_from(OLD_EPOCH, o, id(0x95), 0)]));
        let got: Vec<u64> = q.iter().map(|r| r[0].u()).collect();
        assert_eq!(got, (900..1000).collect::<Vec<u64>>());
        // From `first` only: 0x97 from 500 leaves 0 to 499 pending.
        let q = ok(m.txn(e, OWNER, &[quarantine_from(OLD_EPOCH, o, id(0x97), 500)]));
        let got: Vec<u64> = q.iter().map(|r| r[0].u()).collect();
        assert_eq!(got, (500..756).collect::<Vec<u64>>());
        // The accounts from `after` inclusive.
        let from = m.query(e, OWNER, "recovery_accounts", &[a(id(0x3D))]);
        let got: Vec<V> = from.iter().map(|r| r[0].clone()).collect();
        assert_eq!(got, [id(0x3D), id(0x3F)]);
        // It takes 0x96's 1,000 recipients 256 a call.
        let mut first = 0;
        let mut sizes = vec![];
        loop {
            let q = ok(m.txn(e, OWNER, &[quarantine_from(OLD_EPOCH, o, id(0x96), first)]));
            let got: Vec<u64> = q.iter().map(|r| r[0].u()).collect();
            assert_eq!(got, (first..first + got.len() as u64).collect::<Vec<u64>>());
            sizes.push(got.len());
            if got.len() < 256 {
                break;
            }
            first += 256;
        }
        assert_eq!(sizes, [256, 256, 256, 232]);
        // 0x96 completed by its last batch, the 0x97 batch from 500
        // leaving it open; 0x96 again is Integrity (closed), and 0x99,
        // open, from 1,000 is stale (nothing pending from there).
        let subs = m.query(e, OWNER, "d8_submissions", &[a(id(o))]);
        let state = |n: u8| subs.iter().find(|r| r[0] == id(n)).map(|r| r[1..].to_vec());
        assert_eq!(state(0x96), Some(vec![V::T(UTC), V::U(1)]));
        assert_eq!(state(0x97), Some(vec![V::N, V::U(0)]));
        for (sub, from, code) in [(0x96, 0, "integrity"), (0x99, 1000, "stale")] {
            assert_eq!(
                m.txn(e, OWNER, &[quarantine_from(OLD_EPOCH, o, id(sub), from)]),
                refused(m, 0, code)
            );
        }
        assert_eq!(pending(m, e, &id(o)).0.len(), 4396 - 1100 - 256);
    });
}

// ---- the capacity report ---------------------------------------------------

const CUTOFF: i64 = NOW;

/// A count's one row.
fn count(m: &mut Mta<'_>, e: &Eng<'_>, name: &str, args: &[A]) -> (u64, usize) {
    let (rows, cuts) = pages(m, e, name, args);
    assert_eq!(rows.len(), 1, "{name}");
    (rows[0][0].u(), cuts)
}

/// `count(*) FROM (SELECT 1 .. LIMIT cap+1)`: the matching rows, at
/// most cap + 1.
fn bounded(matching: u64, cap: u64) -> u64 {
    matching.min(cap + 1)
}

/// The ids `first..first + n` under `tag`, at most 512 a call.
fn seed_ids(
    m: &mut Mta<'_>,
    e: &mut Eng<'_>,
    first: u16,
    n: u16,
    tag: u8,
    call: impl Fn(A) -> Call,
) {
    let mut at = first;
    while at < first + n {
        let end = (at + 512).min(first + n);
        ok(m.txn(e, OWNER, &[call(nids(at..end, tag))]));
        at = end;
    }
}

#[test]
fn the_ledgers_live_counts_are_postgres_s() {
    with_world(64, |m, _db, e, _| {
        let acct = || a(id(ACCOUNT));
        // Each swept ledger: three rows a millisecond past its cutoff
        // never counted, then 1,024, 1,025 and 1,026 at the cutoff
        // counted to the cap + 1 of 1,025.
        for (seed, name) in [
            ("s8_upload_receipts", "capacity_upload_receipts"),
            ("s8_draft_receipts", "capacity_draft_receipts"),
            ("s8_submission_receipts", "capacity_submission_receipts"),
            ("s8_flag_receipts", "capacity_flag_receipts"),
            ("s8_mailbox_receipts", "capacity_mailbox_create_receipts"),
            ("s8_cancel_receipts", "capacity_cancel_receipts"),
            ("s8_expiry_receipts", "capacity_expiry_receipts"),
        ] {
            seed_ids(m, e, 0, 3, 0xEE, |ids| {
                (seed, vec![acct(), t(CUTOFF - 1), ids])
            });
            let mut live = 0;
            for n in [1024, 1, 1] {
                seed_ids(m, e, live, n, 0x01, |ids| {
                    (seed, vec![acct(), t(CUTOFF), ids])
                });
                live += n;
                let got = count(m, e, name, &[acct(), t(CUTOFF)]).0;
                assert_eq!(got, bounded(u64::from(live), 1024), "{name} at {live}");
            }
        }
        // The age index skips 4,200 expired rows in front of 30 live ones.
        let big = || a(id(OTHER));
        ok(m.txn(e, OWNER, &[("s8_accounts", vec![u(4), ids(&[OTHER])])]));
        seed_ids(m, e, 0, 4200, 0x02, |ids| {
            ("s8_upload_receipts", vec![big(), t(CUTOFF - 1), ids])
        });
        seed_ids(m, e, 4200, 30, 0x02, |ids| {
            ("s8_upload_receipts", vec![big(), t(CUTOFF), ids])
        });
        let (got, cuts) = count(m, e, "capacity_upload_receipts", &[big(), t(CUTOFF)]);
        assert_eq!(got, 30);
        assert_eq!(cuts, 0);
        // A residual count must still carry its partial result over
        // scan cuts. Keep live rows on both sides of the expired run.
        for (start, n, at) in [(0, 10, CUTOFF), (10, 4200, CUTOFF - 1), (4210, 20, CUTOFF)] {
            seed_ids(m, e, start, n, 0x03, |ids| {
                ("s8_expiry_receipts", vec![big(), t(at), ids])
            });
        }
        let (got, cuts) = count(m, e, "capacity_expiry_receipts", &[big(), t(CUTOFF)]);
        assert_eq!(got, 30);
        assert_eq!(cuts, 0);
        let (scanned, cuts) = count(m, e, "d8_expiry_scan", &[big(), t(CUTOFF)]);
        assert_eq!(scanned, got);
        assert!(cuts > 0);
    });
}

#[test]
fn the_account_counts_are_postgres_s() {
    with_world(64, |m, _db, e, _| {
        let acct = || a(id(ACCOUNT));
        // Plain counts at the cap, one past and two past.
        let plain: &[(&str, &str, u64)] = &[
            ("s8_mailboxes", "capacity_mailboxes", 256),
            ("s8_attempts_active", "capacity_attempts", 1024),
            ("s8_rcpt_receipts", "capacity_rcpt_receipts", 1024),
            ("s8_command_receipts", "capacity_command_receipts", 1024),
            (
                "s8_acceptance_receipts",
                "capacity_acceptance_receipts",
                1024,
            ),
            ("s8_refusal_receipts", "capacity_refusal_receipts", 1024),
            ("s8_recovery_receipts", "capacity_recovery_receipts", 1024),
        ];
        // The fixture's four mailboxes count too.
        let mut have: BTreeMap<&str, u64> = BTreeMap::new();
        have.insert("capacity_mailboxes", 4);
        for (seed, name, cap) in plain {
            let base = have.get(name).copied().unwrap_or(0);
            let mut n = 0u16;
            for step in [*cap - base, 1, 1] {
                let step = step as u16;
                seed_ids(m, e, n, step, 0x03, |ids| {
                    if *seed == "s8_attempts_active" {
                        ("s8_attempts", vec![acct(), a(V::B(false)), s("r"), ids])
                    } else {
                        (seed, vec![acct(), ids])
                    }
                });
                n += step;
                let got = count(m, e, name, &[acct()]).0;
                assert_eq!(got, bounded(base + u64::from(n), *cap), "{name} at {n}");
            }
        }
        // Reservations, one an attempt (1,026 attempts above).
        let mut n = 0u16;
        for step in [1024u16, 1, 1] {
            seed_ids(m, e, n, step, 0x03, |ids| {
                ("s8_reservations", vec![acct(), ids])
            });
            n += step;
            assert_eq!(
                count(m, e, "capacity_reservations", &[acct()]).0,
                bounded(u64::from(n), 1024)
            );
        }
        // Route owners.
        let mut n = 0u16;
        for step in [1024u16, 1, 1] {
            let routes = A::Arr((n..n + step).map(|i| txt(&format!("route{i}"))).collect());
            ok(m.txn(e, OWNER, &[("seed_owners", vec![acct(), routes])]));
            n += step;
            assert_eq!(
                count(m, e, "capacity_route_owners", &[acct()]).0,
                bounded(u64::from(n), 1024)
            );
        }
        // Phase receipts, phases 2 and 3 together, to 2,048 + 1.
        seed_ids(m, e, 0, 1024, 0x04, |ids| {
            ("s8_attempt_receipts", vec![acct(), u(2), ids])
        });
        seed_ids(m, e, 0, 1024, 0x04, |ids| {
            ("s8_attempt_receipts", vec![acct(), u(3), ids])
        });
        assert_eq!(count(m, e, "capacity_phase_receipts", &[acct()]).0, 2048);
        for (k, want) in [(1024u16, 2049), (1025, 2049)] {
            seed_ids(m, e, k, 1, 0x04, |ids| {
                ("s8_attempt_receipts", vec![acct(), u(2), ids])
            });
            assert_eq!(count(m, e, "capacity_phase_receipts", &[acct()]).0, want);
        }
    });
}

#[test]
fn the_active_count_stops_one_past_quota() {
    with_world(32, |m, _db, e, _| {
        // Active ones to DEVICE_CAPACITY 256 + 1.
        ok(m.txn(e, OWNER, &[("s8_accounts", vec![u(4), ids(&[0x03])])]));
        let p = || a(id(0x03));
        ok(m.txn(
            e,
            OWNER,
            &[("s8_devices", vec![p(), t(CUTOFF), nids(0..40, 0x08)])],
        ));
        ok(m.txn(
            e,
            OWNER,
            &[("s8_devices", vec![p(), null(), nids(0..256, 0x09)])],
        ));
        assert_eq!(count(m, e, "capacity_active_devices", &[p()]), (256, 0));
        for (k, want) in [(256u16, 257), (257, 257)] {
            ok(m.txn(
                e,
                OWNER,
                &[("s8_devices", vec![p(), null(), nids(k..k + 1, 0x09)])],
            ));
            assert_eq!(count(m, e, "capacity_active_devices", &[p()]), (want, 0));
        }
    });
}

#[test]
fn the_store_counts_are_postgres_s() {
    with_world(48, |m, _db, e, _| {
        // capacity_accounts: LIMIT 17 over 18 accounts.
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s8_accounts",
                vec![u(4), ids(&(0x40..0x50).collect::<Vec<u8>>())],
            )],
        ));
        assert_eq!(m.query(e, OWNER, "capacity_accounts", &[]).len(), 17);
        ok(m.txn(e, OWNER, &[("s8_accounts", vec![u(4), ids(&[0x50])])]));
        let rows = m.query(e, OWNER, "capacity_accounts", &[]);
        assert_eq!(rows.len(), 17);
        assert_eq!(rows[0], vec![id(ACCOUNT)]);
        // Selection receipts to 64 + 1.
        let mut n = 0u64;
        for step in [64u64, 1, 1] {
            let calls: Vec<Call> = (n..n + step)
                .map(|g| {
                    (
                        "s8_selection_receipt",
                        vec![a(nid(g as u16, 0x0A)), u(g + 1)],
                    )
                })
                .collect();
            for chunk in calls.chunks(500) {
                ok(m.txn(e, OWNER, chunk));
            }
            n += step;
            assert_eq!(
                count(m, e, "capacity_selection_receipts", &[]).0,
                bounded(n, 64)
            );
        }
        // The log's slots in pages of 4,096 from `after`: 4,100 rows,
        // a whole page then four.
        let calls: Vec<Call> = (0..4100u64)
            .map(|s| ("s8_log", vec![u(s), u(s + 1)]))
            .collect();
        for chunk in calls.chunks(500) {
            ok(m.txn(e, OWNER, chunk));
        }
        let first = m.query(e, OWNER, "capacity_log_slots", &[u(0)]);
        assert_eq!(first.len(), 4096);
        let next = first.last().unwrap()[0].u().checked_add(1).unwrap();
        let second = m.query(e, OWNER, "capacity_log_slots", &[u(next)]);
        let slots: Vec<u64> = first.iter().chain(&second).map(|r| r[0].u()).collect();
        assert_eq!(slots, (0..4100).collect::<Vec<u64>>());
    });
}
