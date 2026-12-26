//! Slice 4d's first part: an attempt's publications, its reads, the
//! reclamation, route health and the route owner's upkeep, each held to
//! a model written from the PostgreSQL code it replaces.

use super::exec::*;
use super::hard::SEED2;
use super::statements::*;

pub(super) const SEED5: &str = "
command s5_sequence(account bytes(16), sequence u64) for owner {
    update accounts set sequence = $sequence where id = $account;
}
command s5_owner_set(account bytes(16), route text(64), generation u64,
                     boot bytes(16), operation bytes(16), last time,
                     expires time) for owner {
    update route_owners set generation = $generation, owner_boot = $boot,
            operation = $operation, last_clock = $last, expires_at = $expires
        where account = $account and route_name = $route;
}
command s5_submission(account bytes(16), id bytes(16), count u32,
                      expires time, completed time?, notification u8)
        for owner {
    insert submissions (account, id, email_id, thread_id, identity_id,
            transmitted_blob_id, reverse_path, send_at, expires_at,
            recipient_count, completed_at, notification,
            notification_email_id, changed)
        values ($account, $id, $id, $id, $id, x'01010101010101010101010101010101',
            'me@example.org', 0, $expires, $count, $completed, $notification,
            case when $notification = 2 then $id else null end, 5);
    insert submission_routes (account, submission_id, submitting_profile,
            route_name, destination)
        values ($account, $id, 'default', 'smtp',
            x'd0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0');
}
command s5_recipient(account bytes(16), submission bytes(16), ordinal u32,
                     state u8, uncertain bool, attempt bytes(16)?, phase u8,
                     next time?, rcpt text(4096)?, reason u8) for owner {
    insert recipients (account, submission_id, ordinal, address, state,
            uncertain, attempt_id, attempt_count, last_attempt_at, phase,
            next_attempt_at, rcpt_reply, reason, diagnostic, changed)
        values ($account, $submission, $ordinal, 'r@example.org', $state,
            $uncertain, $attempt,
            case when $attempt is null then 0 else 1 end,
            case when $attempt is null then null else 900000 end,
            $phase, $next, $rcpt, $reason, '', 5);
}
command s5_attempt(account bytes(16), attempt bytes(16), submission bytes(16),
                   route text(64), generation u64, prepared time,
                   ordinals bytes(..400), active bool) for owner {
    insert submission_attempts (account, attempt_id, request_digest,
            submission_id, route_name, destination, owner_boot,
            owner_operation, generation, prepared_at, ordinals,
            old_sequence, new_sequence, active)
        values ($account, $attempt,
            x'9999999999999999999999999999999999999999999999999999999999999999',
            $submission, $route,
            x'd0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0',
            x'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1',
            x'a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2', $generation, $prepared,
            $ordinals, 1, 2, $active);
}
command s5_attempts(account bytes(16), route text(64), prepared time,
                    ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert submission_attempts (account, attempt_id, request_digest,
                submission_id, route_name, destination, owner_boot,
                owner_operation, generation, prepared_at, ordinals,
                old_sequence, new_sequence, active)
            values ($account, x,
                x'9999999999999999999999999999999999999999999999999999999999999999',
                x, $route,
                x'd0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0',
                x'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1',
                x'a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2', 9, $prepared,
                x'00000000', 1, 2, false);
    }
}
command s5_reservation(account bytes(16), attempt bytes(16),
                       ordinals bytes(..400)) for owner {
    insert attempt_final_reservations (account, attempt_id, ordinals)
        values ($account, $attempt, $ordinals);
}
command s5_phase_receipts(account bytes(16), phase u8, ids [bytes(16); 1024])
        for owner {
    for x in $ids {
        insert attempt_phase_receipts (account, attempt_id, phase,
                request_digest, recipient_count, old_sequence, new_sequence)
            values ($account, x, $phase,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                1, 1, 2);
    }
}
command s5_rcpt_receipts(account bytes(16), ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert attempt_rcpt_receipts (account, attempt_id, phase,
                request_digest, recipient_count, old_sequence, new_sequence)
            values ($account, x, 6,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                1, 1, 2);
    }
}
command s5_command_receipts(account bytes(16), phase u8,
                            ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert attempt_command_receipts (account, attempt_id, phase,
                request_digest, recipient_count, old_sequence, new_sequence)
            values ($account, x, $phase,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                1, 1, 2);
    }
}
command s5_acceptance_receipts(account bytes(16), ids [bytes(16); 1024])
        for owner {
    for x in $ids {
        insert attempt_acceptance_receipts (account, attempt_id, phase,
                request_digest, recipient_count, old_sequence, new_sequence)
            values ($account, x, 4,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                1, 1, 2);
    }
}
command s5_refusal_receipts(account bytes(16), ids [bytes(16); 1024])
        for owner {
    for x in $ids {
        insert attempt_refusal_receipts (account, attempt_id, phase,
                request_digest, recipient_count, old_sequence, new_sequence)
            values ($account, x, 5,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                1, 1, 2);
    }
}
command s5_recovery_receipts(account bytes(16), attempt bytes(16),
                             ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert attempt_recovery_receipts (account, operation, request_digest,
                attempt_id, recipient_count, old_sequence, new_sequence)
            values ($account, x,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                $attempt, 1, 1, 2);
    }
}
command s5_expiry_receipts(account bytes(16), published time,
                           ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert submission_expiry_receipts (account, operation, request_digest,
                submission_id, recipient_count, cutoff_at, published_at,
                old_sequence, new_sequence)
            values ($account, x,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                x, 1, 0, $published, 1, 2);
    }
}
command s5_health(account bytes(16), route text(64), destination bytes(32),
                  revision u64, count u32, reason u8, failed time?, next time?,
                  repair u64?) for owner {
    insert route_health (account, route_name, destination, revision,
            failure_count, reason, failed_at, next_at, repair_generation)
        values ($account, $route, $destination, $revision, $count, $reason,
            $failed, $next, $repair);
}
command s5_healths(account bytes(16), routes [text(64); 1024]) for owner {
    for r in $routes {
        insert route_health (account, route_name, destination, revision,
                failure_count, reason)
            values ($account, r,
                x'6666666666666666666666666666666666666666666666666666666666666666',
                1, 0, 0);
    }
}
command s5_health_receipt(account bytes(16), operation bytes(16),
                          route text(64), destination bytes(32), action u8,
                          new u64) for owner {
    insert route_health_receipts (account, operation, request_digest,
            route_name, destination, action, old_revision, new_revision,
            failure_count, reason)
        values ($account, $operation,
            x'8888888888888888888888888888888888888888888888888888888888888888',
            $route, $destination, $action, $new - 1, $new, 0, 0);
}
command s5_health_receipts(account bytes(16), ids [bytes(16); 1024])
        for owner {
    for x, n in $ids {
        insert route_health_receipts (account, operation, request_digest,
                route_name, destination, action, old_revision, new_revision,
                failure_count, reason)
            values ($account, x,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                'other',
                x'6666666666666666666666666666666666666666666666666666666666666666',
                2, 0, 1, 0, 0);
    }
}
command s5_active(account bytes(16), attempt bytes(16), active bool)
        for owner {
    update submission_attempts set active = $active
        where account = $account and attempt_id = $attempt;
}
command s5_inflight(account bytes(16), submission bytes(16),
                    attempt bytes(16), ordinals [u32; 256]) for owner {
    for o in $ordinals {
        insert recipients (account, submission_id, ordinal, address, state,
                uncertain, attempt_id, attempt_count, last_attempt_at, phase,
                reason, diagnostic, changed)
            values ($account, $submission, o, 'r@example.org', 2, false,
                $attempt, 1, 900000, 1, 0, '', 5);
    }
}
command s5_routed(account bytes(16), route text(64), destination bytes(32),
                  completed time?, ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert submissions (account, id, email_id, thread_id, identity_id,
                transmitted_blob_id, reverse_path, send_at, expires_at,
                recipient_count, completed_at, notification, changed)
            values ($account, x, x, x, x, x'01010101010101010101010101010101',
                'me@example.org', 0, 99999999999, 1, $completed, 0, 5);
        insert submission_routes (account, submission_id, submitting_profile,
                route_name, destination)
            values ($account, x, 'default', $route, $destination);
    }
}
command s5_repair_receipt(account bytes(16), operation bytes(16),
                          route text(64), destination bytes(32), new u64)
        for owner {
    insert route_health_receipts (account, operation, request_digest,
            route_name, destination, action, old_revision, new_revision,
            failure_count, reason, failed_at, next_at, repair_generation)
        values ($account, $operation,
            x'8888888888888888888888888888888888888888888888888888888888888888',
            $route, $destination, 2, $new - 1, $new, 1, 4, 0, 1000, null);
}
query d5_owners(account bytes(16)) for owner {
    select route_name from route_owners where account = $account
    order by key limit 4096
}
query d5_attempts(account bytes(16)) for owner {
    select attempt_id, active from submission_attempts where account = $account
    order by key limit 4096
}
query d5_recipients(account bytes(16), submission bytes(16)) for owner {
    select ordinal, state, uncertain, attempt_id, attempt_count,
        last_attempt_at, phase, next_attempt_at, rcpt_reply, data_reply,
        reason, diagnostic, changed
    from recipients where account = $account and submission_id = $submission
    order by key limit 1000
}
query d5_submission(account bytes(16), id bytes(16)) for owner {
    select completed_at, notification, changed from submissions
    where account = $account and id = $id
}
query d5_reservations(account bytes(16)) for owner {
    select attempt_id, ordinals from attempt_final_reservations
    where account = $account order by key limit 4096
}
query d5_phase_receipts(account bytes(16)) for owner {
    select attempt_id, phase, request_digest, recipient_count, old_sequence,
        new_sequence
    from attempt_phase_receipts where account = $account order by key limit 4096
}
query d5_rcpt_receipts(account bytes(16)) for owner {
    select attempt_id, phase from attempt_rcpt_receipts where account = $account
    order by key limit 4096
}
query d5_command_receipts(account bytes(16)) for owner {
    select attempt_id, phase from attempt_command_receipts
    where account = $account order by key limit 4096
}
query d5_acceptance_receipts(account bytes(16)) for owner {
    select attempt_id, phase, request_digest, recipient_count, old_sequence,
        new_sequence
    from attempt_acceptance_receipts where account = $account
    order by key limit 4096
}
query d5_refusal_receipts(account bytes(16)) for owner {
    select attempt_id, phase from attempt_refusal_receipts
    where account = $account order by key limit 4096
}
query d5_recovery_receipts(account bytes(16)) for owner {
    select operation, attempt_id, recipient_count, old_sequence, new_sequence
    from attempt_recovery_receipts where account = $account
    order by key limit 4096
}
query d5_expiry_receipts(account bytes(16)) for owner {
    select operation from submission_expiry_receipts where account = $account
    order by key limit 4096
}
query d5_health(account bytes(16)) for owner {
    select route_name, destination, revision, failure_count, reason,
        failed_at, next_at, repair_generation
    from route_health where account = $account order by key limit 4096
}
query d5_health_receipts(account bytes(16)) for owner {
    select operation, request_digest, route_name, destination, action,
        old_revision, new_revision, failure_count, reason, failed_at, next_at,
        repair_generation
    from route_health_receipts where account = $account order by key limit 4096
}
query d5_changes(account bytes(16)) for owner {
    select sequence, operation, kind, action, object from changes
    where account = $account order by key limit 4096
}
";

/// The test schema: td-mta's, 4a's seeding statements and these.
fn source() -> String {
    format!("{}{SEED}{SEED2}{SEED5}", crate::SCHEMA)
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
/// Another recipient: state, uncertain, retry.
type Other = (u64, bool, Option<i64>);
/// release_canceled's case: what, route, completed, other state, the
/// attempt's state, reserved, owner current, released.
type ReleaseCase<'a> = (&'a str, Option<&'a str>, bool, u64, u64, bool, bool, bool);

const ROUTE: &str = "smtp";
const DEST: u8 = 0xD0;
const BOOT: u8 = 0xA1;
const OPER: u8 = 0xA2;
const SUB: u8 = 0x90;
const ATT: u8 = 0xAB;
const LATE: i64 = NOW + 10_000_000;
const MAX: u64 = u64::MAX;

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

fn opt(x: Option<&str>) -> A {
    x.map_or(null(), s)
}

fn optt(x: Option<i64>) -> A {
    x.map_or(null(), t)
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

fn recipients(m: &mut Mta<'_>, e: &Eng<'_>, sub: u8) -> Vec<Vec<V>> {
    m.query(e, OWNER, "d5_recipients", &[acct(), a(id(sub))])
}

/// Every table a relay publication may write, for "nothing applied".
fn world_state(m: &mut Mta<'_>, e: &Eng<'_>) -> Vec<Vec<Vec<V>>> {
    let mut out: Vec<Vec<Vec<V>>> = [
        "d2_account",
        "d5_attempts",
        "d2_submissions",
        "d2_recipients",
        "d5_reservations",
        "d5_phase_receipts",
        "d5_rcpt_receipts",
        "d5_command_receipts",
        "d5_acceptance_receipts",
        "d5_refusal_receipts",
        "d5_recovery_receipts",
        "d5_expiry_receipts",
        "d5_health",
        "d5_health_receipts",
        "d2_owners",
        "d5_changes",
    ]
    .iter()
    .map(|d| dump(m, e, d))
    .collect();
    out.push(recipients(m, e, SUB));
    out
}

/// Advance the clock `ms`, keeping owner A live: the new now.
fn later(m: &mut Mta<'_>, e: &mut Eng<'_>, clock: &td_db::sim::SimClock, ms: i64) -> i64 {
    clock.advance_ms(ms as u64);
    let now = NOW + ms;
    m.expires_ms = now as u64 + 3_600_000;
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
                t(now - 10),
                t(now + 30_000),
            ],
        )],
    ));
    now
}

/// The owner A of generation 1, live until NOW + 30,000.
fn seed_owner(m: &mut Mta<'_>, e: &mut Eng<'_>) {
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
                t(NOW - 10),
                t(NOW + 30_000),
            ],
        )],
    ));
}

/// A submission SUB of `count` recipients claimed by attempt ATT at
/// sequence 11, by 4a's attempt_claim, as the relay leaves it.
fn claimed(m: &mut Mta<'_>, e: &mut Eng<'_>, count: u32) {
    seed_owner(m, e);
    ok(m.txn(
        e,
        OWNER,
        &[(
            "s5_submission",
            vec![acct(), a(id(SUB)), u(count.into()), t(LATE), null(), u(0)],
        )],
    ));
    for o in 0..count {
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s5_recipient",
                vec![
                    acct(),
                    a(id(SUB)),
                    u(o.into()),
                    u(1),
                    a(V::B(false)),
                    null(),
                    u(0),
                    t(NOW - 50),
                    null(),
                    u(0),
                ],
            )],
        ));
    }
    let ordinals: Vec<u32> = (0..count).collect();
    ok(m.txn(
        e,
        RELAY,
        &[(
            "attempt_claim",
            vec![
                acct(),
                u(10),
                u(1),
                a(id(VERSION)),
                s(ROUTE),
                a(dest(DEST)),
                u(1),
                a(id(BOOT)),
                a(id(OPER)),
                a(id(SUB)),
                a(id(ATT)),
                a(digest(0x99)),
                t(NOW),
                A::Arr(vec![V::U(1), V::U(1)]),
                A::Arr(ordinals.iter().map(|&o| V::U(o.into())).collect()),
                a(enc(&ordinals)),
            ],
        )],
    ));
}

fn begin(old: u64, at: i64) -> (&'static str, Vec<A>) {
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
            null(),
        ],
    )
}

fn hold(at: i64) -> (&'static str, Vec<A>) {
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

/// One recipient_settle: (ordinal, prior, state, uncertain, phase, rcpt,
/// data, retry, reason).
#[allow(clippy::too_many_arguments)]
fn settle(
    next: u64,
    ordinal: u32,
    prior: u64,
    state: u64,
    uncertain: bool,
    phase: u64,
    rcpt: Option<&str>,
    data: Option<&str>,
    retry: Option<i64>,
    reason: u64,
) -> (&'static str, Vec<A>) {
    (
        "recipient_settle",
        vec![
            acct(),
            u(next),
            a(id(SUB)),
            a(id(ATT)),
            u(ordinal.into()),
            u(prior),
            u(state),
            a(V::B(uncertain)),
            u(phase),
            opt(rcpt),
            opt(data),
            optt(retry),
            u(reason),
        ],
    )
}

fn finish(next: u64, at: i64, mode: u64, hold: bool) -> (&'static str, Vec<A>) {
    (
        "attempt_settle",
        vec![
            acct(),
            u(next),
            a(id(SUB)),
            a(id(ATT)),
            s(ROUTE),
            a(dest(DEST)),
            u(1),
            a(id(BOOT)),
            a(id(OPER)),
            t(at),
            u(mode),
            a(V::B(hold)),
        ],
    )
}

fn receipt(name: &'static str, next: u64, phase: u64, n: u64) -> (&'static str, Vec<A>) {
    (
        name,
        vec![
            acct(),
            u(next),
            a(id(ATT)),
            u(phase),
            a(digest(phase as u8)),
            u(n),
            u(next - 1),
        ],
    )
}

/// A recipient row as d5_recipients reads it.
#[allow(clippy::too_many_arguments)]
fn row(
    ordinal: u64,
    state: u64,
    uncertain: bool,
    phase: u64,
    next: Option<i64>,
    rcpt: Option<&str>,
    data: Option<&str>,
    reason: u64,
    changed: u64,
) -> Vec<V> {
    vec![
        V::U(ordinal),
        V::U(state),
        V::B(uncertain),
        id(ATT),
        V::U(1),
        V::T(NOW),
        V::U(phase),
        next.map_or(V::N, V::T),
        rcpt.map_or(V::N, txt),
        data.map_or(V::N, txt),
        V::U(reason),
        txt(""),
        V::U(changed),
    ]
}

const OK250: &str = "250 2.1.5 ok";
const DATA250: &str = "250 2.0.0 queued";
const NO550: &str = "550 5.1.1 no such user";

#[test]
fn a_phase_publication_writes_what_postgres_writes() {
    with_world(48, |m, _, e, _| {
        claimed(m, e, 3);
        // Phase 2 (Body) for 0 and 1: `UPDATE .. SET phase=2,
        // rcpt_reply=u.reply,data_reply=NULL,changed=$5`, the submission's
        // changed, its change row and the phase receipt.
        let calls = vec![
            begin(11, NOW),
            settle(12, 0, 1, 2, false, 2, Some(OK250), None, None, 0),
            settle(12, 1, 1, 2, false, 2, Some(OK250), None, None, 0),
            finish(12, NOW, 0, true),
            receipt("attempt_phase_receipt_add", 12, 2, 2),
        ];
        assert_eq!(ok(m.txn(e, RELAY, &calls)), [vec![V::U(12)]]);
        assert_eq!(
            recipients(m, e, SUB),
            [
                row(0, 2, false, 2, None, Some(OK250), None, 0, 12),
                row(1, 2, false, 2, None, Some(OK250), None, 0, 12),
                row(2, 2, false, 1, None, None, None, 0, 11),
            ]
        );
        assert_eq!(
            m.query(
                e,
                RELAY,
                "attempt_phase_receipt",
                &[acct(), a(id(ATT)), u(2)]
            ),
            [vec![digest(2), V::U(2), V::U(11), V::U(12)]]
        );
        // Phase 3 (AcceptancePossible): the reservation, phase=3.
        let calls = vec![
            begin(12, NOW),
            (
                "attempt_reserve",
                vec![acct(), u(13), a(id(ATT)), a(enc(&[0, 1]))],
            ),
            settle(13, 0, 2, 2, false, 3, Some(OK250), None, None, 0),
            settle(13, 1, 2, 2, false, 3, Some(OK250), None, None, 0),
            finish(13, NOW, 0, true),
            receipt("attempt_phase_receipt_add", 13, 3, 2),
        ];
        ok(m.txn(e, RELAY, &calls));
        assert_eq!(
            m.query(e, RELAY, "attempt_reservation", &[acct(), a(id(ATT))]),
            [vec![enc(&[0, 1])]]
        );
        // Phase 4 (Accepted): consume, state 4, the data reply; 2 is
        // still in flight, so neither completion nor deactivation.
        let calls = vec![
            begin(13, NOW),
            (
                "attempt_consume",
                vec![acct(), u(14), a(id(ATT)), a(enc(&[0, 1]))],
            ),
            settle(14, 0, 3, 4, false, 4, Some(OK250), Some(DATA250), None, 0),
            settle(14, 1, 3, 4, false, 4, Some(OK250), Some(DATA250), None, 0),
            finish(14, NOW, 1, false),
            receipt("attempt_acceptance_receipt_add", 14, 4, 2),
        ];
        ok(m.txn(e, RELAY, &calls));
        assert!(dump(m, e, "d5_reservations").is_empty());
        assert_eq!(
            m.query(e, OWNER, "d5_submission", &[acct(), a(id(SUB))]),
            [vec![V::N, V::U(0), V::U(14)]]
        );
        assert_eq!(dump(m, e, "d5_attempts"), [vec![id(ATT), V::B(true)]]);
        // Phase 6 (a refused RCPT) for 2: state 5, reason 2, no retry.
        // Nothing pending: completed at the publication's time,
        // notification 1 (a state-5 recipient), the attempt inactive.
        let calls = vec![
            begin(14, NOW),
            settle(15, 2, 1, 5, false, 4, Some(NO550), None, None, 2),
            finish(15, NOW, 1, false),
            receipt("attempt_rcpt_receipt_add", 15, 6, 1),
        ];
        ok(m.txn(e, RELAY, &calls));
        assert_eq!(
            recipients(m, e, SUB)[2],
            row(2, 5, false, 4, None, Some(NO550), None, 2, 15)
        );
        assert_eq!(
            m.query(e, OWNER, "d5_submission", &[acct(), a(id(SUB))]),
            [vec![V::T(NOW), V::U(1), V::U(15)]]
        );
        assert_eq!(dump(m, e, "d5_attempts"), [vec![id(ATT), V::B(false)]]);
        // The change rows: the claim's and one a publication.
        let changes: Vec<Vec<V>> = (11..=15)
            .map(|q| vec![V::U(q), V::U(0), V::U(5), V::U(2), id(SUB)])
            .collect();
        assert_eq!(dump(m, e, "d5_changes"), changes);
        assert_eq!(
            dump(m, e, "d5_acceptance_receipts"),
            [vec![
                id(ATT),
                V::U(4),
                digest(4),
                V::U(2),
                V::U(13),
                V::U(14)
            ]]
        );
        assert_eq!(
            m.query(
                e,
                RELAY,
                "attempt_acceptance_receipt",
                &[acct(), a(id(ATT)), u(4)]
            ),
            [vec![digest(4), V::U(2), V::U(13), V::U(14)]]
        );
        assert_eq!(dump(m, e, "d5_rcpt_receipts"), [vec![id(ATT), V::U(6)]]);
        assert_eq!(
            m.query(
                e,
                RELAY,
                "attempt_rcpt_receipt",
                &[acct(), a(id(ATT)), u(6)]
            )[0][1..],
            [V::U(1), V::U(14), V::U(15)]
        );
    });
}

#[test]
fn completion_and_notification_are_postgres_s() {
    // (states of the other recipients, completes, notification after)
    // for the last in-flight recipient accepted (state 4). PostgreSQL's
    // pending is `state IN (1,2,3) OR (state=7 AND next_attempt_at IS NOT
    // NULL)`, its notification `CASE WHEN notification=0 AND (a state 5
    // or 7) THEN 1 ELSE notification END`.
    let cases: &[(&[Other], u64, bool, u64)] = &[
        (&[(4, false, None)], 0, true, 0),
        (&[(1, false, Some(NOW))], 0, false, 0),
        (&[(3, false, Some(NOW))], 0, false, 0),
        (&[(7, true, Some(NOW))], 0, false, 0),
        (&[(7, true, None)], 0, true, 1),
        (&[(5, false, None)], 0, true, 1),
        (&[(6, false, None)], 0, true, 0),
        (&[(5, false, None)], 2, true, 2),
    ];
    for (others, notification, completes, after) in cases {
        with_world(48, |m, _, e, _| {
            seed_owner(m, e);
            let count = others.len() as u64 + 1;
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "s5_submission",
                    vec![
                        acct(),
                        a(id(SUB)),
                        u(count),
                        t(LATE),
                        null(),
                        u(*notification),
                    ],
                )],
            ));
            let mut seeds = vec![(
                "s5_recipient",
                vec![
                    acct(),
                    a(id(SUB)),
                    u(0),
                    u(2),
                    a(V::B(false)),
                    a(id(ATT)),
                    u(3),
                    null(),
                    s(OK250),
                    u(0),
                ],
            )];
            for (i, (state, uncertain, next)) in others.iter().enumerate() {
                seeds.push((
                    "s5_recipient",
                    vec![
                        acct(),
                        a(id(SUB)),
                        u(i as u64 + 1),
                        u(*state),
                        a(V::B(*uncertain)),
                        null(),
                        u(0),
                        optt(*next),
                        null(),
                        u(u64::from(*state == 5)),
                    ],
                ));
            }
            seeds.push((
                "s5_attempt",
                vec![
                    acct(),
                    a(id(ATT)),
                    a(id(SUB)),
                    s(ROUTE),
                    u(1),
                    t(NOW - 100),
                    a(enc(&[0])),
                    a(V::B(true)),
                ],
            ));
            ok(m.txn(e, OWNER, &seeds));
            let calls = vec![
                begin(10, NOW),
                settle(11, 0, 3, 4, false, 4, Some(OK250), Some(DATA250), None, 0),
                finish(11, NOW, 1, false),
            ];
            ok(m.txn(e, RELAY, &calls));
            let sub = m.query(e, OWNER, "d5_submission", &[acct(), a(id(SUB))]);
            let want_done = if *completes { V::T(NOW) } else { V::N };
            assert_eq!(
                sub,
                [vec![want_done, V::U(*after), V::U(11)]],
                "{others:?} {notification}"
            );
            // The attempt has no recipient in flight left.
            assert_eq!(dump(m, e, "d5_attempts"), [vec![id(ATT), V::B(false)]]);
        });
    }
}

#[test]
fn a_phase_publication_s_guards_refuse_and_apply_nothing() {
    with_world(64, |m, _, e, clock| {
        claimed(m, e, 3);
        // A second submission whose recipient count disagrees with its
        // rows, and a third with an ordinal past its count, for the
        // totals' Integrity; a fourth expired, a fifth completed.
        let sub = |n: u8, count: u64, expires: i64, completed: Option<i64>| {
            (
                "s5_submission",
                vec![
                    acct(),
                    a(id(n)),
                    u(count),
                    t(expires),
                    optt(completed),
                    u(0),
                ],
            )
        };
        let rcpt = |n: u8, o: u64, state: u64, att: u8| {
            (
                "s5_recipient",
                vec![
                    acct(),
                    a(id(n)),
                    u(o),
                    u(state),
                    a(V::B(false)),
                    if state == 2 { a(id(att)) } else { null() },
                    u(if state == 2 { 3 } else { 0 }),
                    null(),
                    if state == 2 { s(OK250) } else { null() },
                    u(0),
                ],
            )
        };
        let attempt = |att: u8, n: u8| {
            (
                "s5_attempt",
                vec![
                    acct(),
                    a(id(att)),
                    a(id(n)),
                    s(&format!("r{att:x}")),
                    u(1),
                    t(NOW - 100),
                    a(enc(&[0])),
                    a(V::B(true)),
                ],
            )
        };
        ok(m.txn(
            e,
            OWNER,
            &[
                sub(0x91, 1, LATE, None),
                rcpt(0x91, 0, 2, 0xB1),
                rcpt(0x91, 1, 4, 0),
                attempt(0xB1, 0x91),
                sub(0x92, 2, LATE, None),
                rcpt(0x92, 0, 2, 0xB2),
                rcpt(0x92, 5, 4, 0),
                attempt(0xB2, 0x92),
                sub(0x93, 1, NOW + 2, None),
                rcpt(0x93, 0, 2, 0xB3),
                attempt(0xB3, 0x93),
                sub(0x94, 1, LATE, Some(NOW - 1)),
                rcpt(0x94, 0, 2, 0xB4),
                attempt(0xB4, 0x94),
            ],
        ));
        let before = world_state(m, e);
        let code = |m: &Mta<'_>, n: &str| m.code(n);
        // A phase-2 publication of recipient 0, as the base case.
        let base = |old: u64, at: i64| {
            vec![
                begin(old, at),
                settle(old + 1, 0, 1, 2, false, 2, Some(OK250), None, None, 0),
                finish(old + 1, at, 0, true),
                receipt("attempt_phase_receipt_add", old + 1, 2, 1),
            ]
        };
        let with = |mut c: Vec<(&'static str, Vec<A>)>, i: usize, call: (&'static str, Vec<A>)| {
            c[i] = call;
            c
        };
        let begin_args = |f: &dyn Fn(&mut Vec<A>)| {
            let mut b = begin(11, NOW);
            f(&mut b.1);
            with(base(11, NOW), 0, b)
        };
        let other_settle = |att: u8, n: u8, mode: u64, hold: bool, at: i64| {
            let mut f = finish(12, at, mode, hold);
            f.1[2] = a(id(n));
            f.1[3] = a(id(att));
            f.1[4] = s(&format!("r{att:x}"));
            f
        };
        let mut cases: Vec<(&str, Vec<Call>, End)> = vec![
            (
                "policy",
                begin_args(&|b| b[4] = u(2)),
                End::Refused(0, code(m, "policy")),
            ),
            (
                "another route",
                begin_args(&|b| b[2] = s("nobody")),
                End::Refused(0, code(m, "stale")),
            ),
            (
                "a superseded generation",
                begin_args(&|b| b[6] = u(2)),
                End::Refused(0, code(m, "stale")),
            ),
            (
                "another operation",
                begin_args(&|b| b[8] = a(id(0xEE))),
                End::Refused(0, code(m, "stale")),
            ),
            (
                "another destination",
                begin_args(&|b| b[3] = a(dest(0xD1))),
                End::Refused(0, code(m, "stale")),
            ),
            (
                "the publication's time behind the owner's clock",
                begin_args(&|b| b[9] = t(NOW - 11)),
                End::Refused(0, code(m, "clock")),
            ),
            (
                "the publication's time ahead of the commit's",
                begin_args(&|b| b[9] = t(NOW + 1)),
                End::Refused(0, code(m, "clock")),
            ),
            (
                "a stale sequence",
                with(base(11, NOW), 0, begin(10, NOW)),
                End::Refused(0, code(m, "stale")),
            ),
            (
                "the recipient at another phase",
                with(
                    base(11, NOW),
                    1,
                    settle(12, 0, 2, 2, false, 3, Some(OK250), None, None, 0),
                ),
                End::Refused(1, code(m, "integrity")),
            ),
            (
                "a recipient of no attempt in flight",
                with(
                    base(11, NOW),
                    1,
                    settle(12, 7, 1, 2, false, 2, Some(OK250), None, None, 0),
                ),
                End::Refused(1, code(m, "integrity")),
            ),
            (
                "a write without relay_begin",
                base(11, NOW)[1..].to_vec(),
                End::Refused(0, code(m, "stale")),
            ),
            (
                "the attempt of another identity",
                with(base(11, NOW), 2, {
                    let mut f = finish(12, NOW, 0, true);
                    f.1[7] = a(id(0xEE));
                    f
                }),
                End::Refused(2, code(m, "missing")),
            ),
            (
                "the totals: a count unlike recipient_count",
                with(base(11, NOW), 2, other_settle(0xB1, 0x91, 1, false, NOW)),
                End::Refused(2, code(m, "integrity")),
            ),
            (
                "the totals: an ordinal past recipient_count",
                with(base(11, NOW), 2, other_settle(0xB2, 0x92, 1, false, NOW)),
                End::Refused(2, code(m, "integrity")),
            ),
            (
                "a completed submission",
                with(base(11, NOW), 2, other_settle(0xB4, 0x94, 0, false, NOW)),
                End::Refused(2, code(m, "missing")),
            ),
            (
                "an inactive attempt's receipt sequence tie",
                with(base(11, NOW), 3, {
                    let mut r = receipt("attempt_phase_receipt_add", 12, 2, 1);
                    r.1[6] = u(10);
                    r
                }),
                End::Refused(3, code(m, "integrity")),
            ),
        ];
        // The expiry hold: at `at` past expiry, and at the commit's clock
        // past it while `at` is not.
        cases.push((
            "held, `at` at the expiry",
            with(base(11, NOW), 2, other_settle(0xB3, 0x93, 0, true, NOW + 2)),
            End::Refused(2, code(m, "expiry_hold")),
        ));
        for (what, calls, want) in cases {
            assert_eq!(m.txn(e, RELAY, &calls), want, "{what}");
            assert_eq!(world_state(m, e), before, "{what}");
        }
        // Mode 0 and 1 refuse nothing for the other submissions when
        // unheld: totals are mode 1's only.
        ok(m.txn(
            e,
            RELAY,
            &with(base(11, NOW), 2, other_settle(0xB1, 0x91, 0, false, NOW)),
        ));
        // The hold at the commit's clock: 0x93 expires at NOW + 2.
        clock.advance_ms(2);
        let held = vec![begin(12, NOW), other_settle(0xB3, 0x93, 0, true, NOW)];
        let mut held = held;
        held[1].1[1] = u(13);
        let before = world_state(m, e);
        assert_eq!(
            m.txn(e, RELAY, &held),
            End::Refused(1, m.code("expiry_hold"))
        );
        assert_eq!(world_state(m, e), before);
        held[1].1[11] = a(V::B(false));
        ok(m.txn(e, RELAY, &held));
        // The lease: live a millisecond before expires_at, stale at it.
        clock.advance_ms(29_997);
        ok(m.txn(e, RELAY, &[begin(13, NOW + 29_999)]));
        clock.advance_ms(1);
        let before = world_state(m, e);
        assert_eq!(
            m.txn(e, RELAY, &[begin(14, NOW + 30_000)]),
            End::Refused(0, m.code("stale"))
        );
        assert_eq!(world_state(m, e), before);
    });
}

#[test]
fn final_reservations_are_admitted_as_postgres_admits_them() {
    with_world(64, |m, _, e, _| {
        claimed(m, e, 2);
        let reserve = |next: u64| {
            vec![
                begin(next - 1, NOW),
                (
                    "attempt_reserve",
                    vec![acct(), u(next), a(id(ATT)), a(enc(&[0, 1]))],
                ),
            ]
        };
        let code = |m: &Mta<'_>, n: &str| m.code(n);
        // admit_receipt: `used + claims >= 1024` is Capacity, for each
        // of the three capped ledgers. 1,023 accepted and no claim admit; one
        // claim more refuses.
        ok(m.txn(
            e,
            OWNER,
            &[("s5_acceptance_receipts", vec![acct(), nids(0..1023, 0x41)])],
        ));
        let before = world_state(m, e);
        ok(m.txn(e, RELAY, &reserve(12)));
        ok(m.txn(
            e,
            RELAY,
            &[(
                "attempt_consume",
                vec![acct(), u(12), a(id(ATT)), a(enc(&[0, 1]))],
            )],
        ));
        assert!(dump(m, e, "d5_reservations").is_empty());
        ok(m.txn(
            e,
            OWNER,
            &[
                (
                    "s5_attempt",
                    vec![
                        acct(),
                        a(id(0xC1)),
                        a(id(SUB)),
                        s("r2"),
                        u(1),
                        t(NOW),
                        a(enc(&[0])),
                        a(V::B(false)),
                    ],
                ),
                ("s5_reservation", vec![acct(), a(id(0xC1)), a(enc(&[0]))]),
            ],
        ));
        let before2 = world_state(m, e);
        assert_eq!(
            m.txn(e, RELAY, &reserve(13)),
            End::Refused(1, code(m, "capacity"))
        );
        assert_eq!(world_state(m, e), before2);
        drop(before);
    });
    // The other two capped ledgers with one claim.
    for ledger in ["s5_refusal_receipts", "s5_recovery_receipts"] {
        for (n, admitted) in [(1022u16, true), (1023, false)] {
            with_world(64, |m, _, e, _| {
                claimed(m, e, 2);
                let args = match ledger {
                    "s5_recovery_receipts" => vec![acct(), a(id(ATT)), nids(0..n, 0x42)],
                    _ => vec![acct(), nids(0..n, 0x44)],
                };
                ok(m.txn(e, OWNER, &[(ledger, args)]));
                ok(m.txn(
                    e,
                    OWNER,
                    &[
                        (
                            "s5_attempt",
                            vec![
                                acct(),
                                a(id(0xC1)),
                                a(id(SUB)),
                                s("r2"),
                                u(1),
                                t(NOW),
                                a(enc(&[0])),
                                a(V::B(false)),
                            ],
                        ),
                        ("s5_reservation", vec![acct(), a(id(0xC1)), a(enc(&[0]))]),
                    ],
                ));
                let calls = vec![
                    begin(11, NOW),
                    (
                        "attempt_reserve",
                        vec![acct(), u(12), a(id(ATT)), a(enc(&[0, 1]))],
                    ),
                ];
                let got = m.txn(e, RELAY, &calls);
                if admitted {
                    ok(got);
                } else {
                    assert_eq!(got, End::Refused(1, m.code("capacity")), "{ledger} {n}");
                }
            });
        }
    }
    // The reservation sweeps just the oldest page of expiry receipts.
    // A second page and live receipts at the boundary do not gate it.
    for expired in [1, 1024] {
        with_world(64, |m, _, e, clock| {
            claimed(m, e, 2);
            for (at, tag, n) in [(NOW - 1, 0x43, expired), (NOW, 0x45, 1024)] {
                ok(m.txn(
                    e,
                    OWNER,
                    &[("s5_expiry_receipts", vec![acct(), t(at), nids(0..n, tag)])],
                ));
            }
            // The oldest receipt sorts last by operation id.
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "s5_expiry_receipts",
                    vec![acct(), t(NOW - 2), nids(1024..1025, 0x46)],
                )],
            ));
            let now = later(m, e, clock, 3_600_000);
            let calls = vec![
                begin(11, now),
                (
                    "attempt_reserve",
                    vec![acct(), u(12), a(id(ATT)), a(enc(&[0, 1]))],
                ),
            ];
            ok(m.txn(e, RELAY, &calls));
            let rows = dump(m, e, "d5_expiry_receipts");
            let mut want: Vec<_> = (0..1024).map(|i| vec![nid(i, 0x45)]).collect();
            want.extend((63..expired).map(|i| vec![nid(i, 0x43)]));
            want.sort();
            assert_eq!(rows, want);
        });
    }
    // consume: none reserved with null, exactly the reserved ordinals
    // otherwise; Integrity each other way, nothing applied.
    with_world(64, |m, _, e, _| {
        claimed(m, e, 2);
        let consume = |o: Option<&[u32]>| {
            vec![
                begin(11, NOW),
                (
                    "attempt_consume",
                    vec![acct(), u(12), a(id(ATT)), o.map_or(null(), |o| a(enc(o)))],
                ),
            ]
        };
        ok(m.txn(e, RELAY, &consume(None)));
        ok(m.txn(
            e,
            OWNER,
            &[("s5_reservation", vec![acct(), a(id(ATT)), a(enc(&[0, 1]))])],
        ));
        let before = world_state(m, e);
        let mut c = consume(None);
        c[0] = begin(12, NOW);
        c[1].1[1] = u(13);
        assert_eq!(m.txn(e, RELAY, &c), End::Refused(1, m.code("integrity")));
        c[1].1[3] = a(enc(&[0]));
        assert_eq!(m.txn(e, RELAY, &c), End::Refused(1, m.code("integrity")));
        assert_eq!(world_state(m, e), before);
        c[1].1[3] = a(enc(&[0, 1]));
        ok(m.txn(e, RELAY, &c));
        assert!(dump(m, e, "d5_reservations").is_empty());
    });
}

#[test]
fn phase_receipts_are_capped_as_postgres_caps_them() {
    // (ledger seed, phase, seeded rows, the add, admitted)
    let cases: &[(&str, u64, u16, &str, bool)] = &[
        (
            "s5_phase_receipts",
            2,
            2047,
            "attempt_phase_receipt_add",
            true,
        ),
        (
            "s5_phase_receipts",
            2,
            2048,
            "attempt_phase_receipt_add",
            false,
        ),
        (
            "s5_rcpt_receipts",
            6,
            1023,
            "attempt_rcpt_receipt_add",
            true,
        ),
        (
            "s5_rcpt_receipts",
            6,
            1024,
            "attempt_rcpt_receipt_add",
            false,
        ),
        (
            "s5_command_receipts",
            7,
            1023,
            "attempt_command_receipt_add",
            true,
        ),
        (
            "s5_command_receipts",
            7,
            1024,
            "attempt_command_receipt_add",
            false,
        ),
        (
            "s5_refusal_receipts",
            5,
            1023,
            "attempt_refusal_receipt_add",
            true,
        ),
        (
            "s5_refusal_receipts",
            5,
            1024,
            "attempt_refusal_receipt_add",
            false,
        ),
    ];
    for (seed, phase, n, add, admitted) in cases {
        with_world(64, |m, _, e, _| {
            claimed(m, e, 1);
            // Phase receipts: 1,024 of phase 2 and the rest of phase 3.
            let mut seeds = vec![];
            if *seed == "s5_phase_receipts" {
                seeds.push((*seed, vec![acct(), u(2), nids(0..1024, 0x51)]));
                seeds.push((*seed, vec![acct(), u(3), nids(0..n - 1024, 0x52)]));
            } else if *seed == "s5_command_receipts" {
                seeds.push((*seed, vec![acct(), u(8), nids(0..*n, 0x53)]));
            } else {
                seeds.push((*seed, vec![acct(), nids(0..*n, 0x54)]));
            }
            ok(m.txn(e, OWNER, &seeds));
            let before = world_state(m, e);
            let calls = vec![begin(11, NOW), receipt(add, 12, *phase, 1)];
            let got = m.txn(e, RELAY, &calls);
            if *admitted {
                ok(got);
                // The receipt as receipt() reads it back, by its phase.
                let read = add.trim_end_matches("_add");
                assert_eq!(
                    m.query(e, RELAY, read, &[acct(), a(id(ATT)), u(*phase)]),
                    [vec![digest(*phase as u8), V::U(1), V::U(11), V::U(12)]],
                    "{read}"
                );
                if *seed == "s5_command_receipts" {
                    assert!(m
                        .query(e, RELAY, read, &[acct(), a(id(ATT)), u(8)])
                        .is_empty());
                }
            } else {
                assert_eq!(got, End::Refused(1, m.code("capacity")), "{add} {n}");
                assert_eq!(world_state(m, e), before);
            }
        });
    }
    // More than 1,024 attempts can stop before reaching phase 3.
    // A lopsided ledger must still stop at 2,048 total.
    with_world(64, |m, _, e, _| {
        claimed(m, e, 1);
        for tag in [0x51, 0x52] {
            ok(m.txn(
                e,
                OWNER,
                &[("s5_phase_receipts", vec![acct(), u(2), nids(0..1024, tag)])],
            ));
        }
        let calls = [
            begin(11, NOW),
            receipt("attempt_phase_receipt_add", 12, 2, 1),
        ];
        assert_eq!(m.txn(e, RELAY, &calls), End::Refused(1, m.code("capacity")));
    });
    // The acceptance receipt counts the claims left after its consume.
    with_world(64, |m, _, e, _| {
        claimed(m, e, 1);
        ok(m.txn(
            e,
            OWNER,
            &[
                ("s5_acceptance_receipts", vec![acct(), nids(0..1022, 0x55)]),
                (
                    "s5_attempt",
                    vec![
                        acct(),
                        a(id(0xC1)),
                        a(id(SUB)),
                        s("r2"),
                        u(1),
                        t(NOW),
                        a(enc(&[0])),
                        a(V::B(false)),
                    ],
                ),
                ("s5_reservation", vec![acct(), a(id(0xC1)), a(enc(&[0]))]),
                ("s5_reservation", vec![acct(), a(id(ATT)), a(enc(&[0]))]),
            ],
        ));
        let calls = |consume: bool| {
            let mut c = vec![begin(11, NOW)];
            if consume {
                c.push((
                    "attempt_consume",
                    vec![acct(), u(12), a(id(ATT)), a(enc(&[0]))],
                ));
            }
            c.push(receipt("attempt_acceptance_receipt_add", 12, 4, 1));
            c
        };
        // 1,022 + 2 claims: Capacity; with ATT's consumed, 1,022 + 1.
        let before = world_state(m, e);
        assert_eq!(
            m.txn(e, RELAY, &calls(false)),
            End::Refused(1, m.code("capacity"))
        );
        assert_eq!(world_state(m, e), before);
        ok(m.txn(e, RELAY, &calls(true)));
    });
}

#[test]
fn the_sequence_keeps_headroom_for_final_claims() {
    // postgres_sequence::next refuses Capacity when sequence + claims +
    // 1 overflows. td-db holds the most claims an account may have
    // (1,024), so it refuses from u64::MAX - 1,024 whatever the claims
    // (gap 19): MAX - 1,025 advances, MAX - 1,024 does not.
    for (start, admitted) in [(MAX - 1025, true), (MAX - 1024, false)] {
        with_world(48, |m, db, e, _| {
            claimed(m, e, 1);
            ok(m.txn(e, OWNER, &[("s5_sequence", vec![acct(), u(start)])]));
            let before = world_state(m, e);
            let expect = |m: &Mta<'_>, got: End, call: u16| {
                if admitted {
                    ok(got);
                } else {
                    assert_eq!(got, End::Refused(call, m.code("capacity")), "{start}");
                }
            };
            // relay_begin.
            let got = m.txn(e, RELAY, &[begin(start, NOW)]);
            expect(m, got, 0);
            if !admitted {
                assert_eq!(world_state(m, e), before);
            }
            ok(m.txn(e, OWNER, &[("s5_sequence", vec![acct(), u(start)])]));
            // publish_begin.
            let pb = (
                "publish_begin",
                vec![
                    acct(),
                    u(start),
                    a(V::B(true)),
                    u(1),
                    a(id(VERSION)),
                    a(id(DEVICE)),
                ],
            );
            let got = m.txn(e, FRONTEND, &[pb]);
            expect(m, got, 0);
            ok(m.txn(e, OWNER, &[("s5_sequence", vec![acct(), u(start)])]));
            // A delivery.
            let body = b"From: a@example.net\r\n\r\nhi";
            let tk = upload(db, body);
            let up = [td_db_server::exec::Upload {
                add: tk.add(),
                trigrams: None,
            }];
            let deliver = (
                "receive_deliver",
                vec![
                    acct(),
                    u(start),
                    u(1),
                    a(id(VERSION)),
                    a(id(0x61)),
                    a(id(0x62)),
                    a(V::B(true)),
                    a(id(INBOX)),
                    null(),
                    a(id(0x63)),
                    a(V::Blob(td_db::checksum::sha256(body))),
                    u(body.len() as u64),
                    a(digest(0x64)),
                    t(NOW),
                    u(4),
                    a(V::By(vec![127, 0, 0, 1])),
                    null(),
                    u(0),
                    s("mx.example.net"),
                    s("a@example.net"),
                    A::Arr(vec![txt("me@example.org")]),
                    null(),
                    u(1 << 40),
                    u(1 << 20),
                ],
            );
            ok(m.txn(
                e,
                OWNER,
                &[("seed_usage", vec![acct(), u(0), u(0), u(0), u(0)])],
            ));
            let got = m.txn_op(e, "receive", [0; 16], &[deliver], &up);
            expect(m, got, 0);
        });
    }
    // A claim at the edge: attempt_claim holds the same bound.
    for (start, admitted) in [(MAX - 1025, true), (MAX - 1024, false)] {
        with_world(48, |m, _, e, _| {
            seed_owner(m, e);
            ok(m.txn(
                e,
                OWNER,
                &[
                    ("s5_sequence", vec![acct(), u(start)]),
                    (
                        "s5_submission",
                        vec![acct(), a(id(SUB)), u(1), t(LATE), null(), u(0)],
                    ),
                    (
                        "s5_recipient",
                        vec![
                            acct(),
                            a(id(SUB)),
                            u(0),
                            u(1),
                            a(V::B(false)),
                            null(),
                            u(0),
                            t(NOW - 50),
                            null(),
                            u(0),
                        ],
                    ),
                ],
            ));
            let claim = (
                "attempt_claim",
                vec![
                    acct(),
                    u(start),
                    u(1),
                    a(id(VERSION)),
                    s(ROUTE),
                    a(dest(DEST)),
                    u(1),
                    a(id(BOOT)),
                    a(id(OPER)),
                    a(id(SUB)),
                    a(id(ATT)),
                    a(digest(0x99)),
                    t(NOW),
                    A::Arr(vec![V::U(1), V::U(1)]),
                    A::Arr(vec![V::U(0)]),
                    a(enc(&[0])),
                ],
            );
            let got = m.txn(e, RELAY, &[claim]);
            if admitted {
                ok(got);
            } else {
                assert_eq!(got, End::Refused(0, m.code("capacity")));
            }
        });
    }
}

#[test]
fn recovery_settles_as_postgres_recovers() {
    with_world(48, |m, _, e, clock| {
        claimed(m, e, 3);
        // Recipient 1 reached Body (phase 2) and 2 AcceptancePossible
        // (phase 3, reserved); 0 stayed Prepared.
        ok(m.txn(
            e,
            RELAY,
            &[
                begin(11, NOW),
                settle(12, 1, 1, 2, false, 2, Some(OK250), None, None, 0),
                settle(12, 2, 1, 2, false, 2, Some(OK250), None, None, 0),
                finish(12, NOW, 0, true),
            ],
        ));
        ok(m.txn(
            e,
            RELAY,
            &[
                begin(12, NOW),
                (
                    "attempt_reserve",
                    vec![acct(), u(13), a(id(ATT)), a(enc(&[2]))],
                ),
                settle(13, 2, 2, 2, false, 3, Some(OK250), None, None, 0),
                finish(13, NOW, 0, true),
            ],
        ));
        // Recovery: each recipient `state=CASE uncertain THEN 7 ELSE 3`,
        // uncertain = (uncertain OR phase=3), phase 4, retry min(at +
        // delay, expires), reason 9 for phase 3 else 3, diagnostic ''.
        // A positive RCPT reply for a Prepared recipient (0) is written
        // with data_reply NULL. The possible subset is consumed, the
        // attempt deactivated, the recovery receipt written.
        clock.advance_ms(7);
        let at = NOW + 7;
        let calls = vec![
            begin(13, at),
            (
                "attempt_consume",
                vec![acct(), u(14), a(id(ATT)), a(enc(&[2]))],
            ),
            settle(
                14,
                0,
                1,
                3,
                false,
                4,
                Some(OK250),
                None,
                Some(at + 300_000),
                3,
            ),
            settle(
                14,
                1,
                2,
                3,
                false,
                4,
                Some(OK250),
                None,
                Some(at + 310_000),
                3,
            ),
            settle(14, 2, 3, 7, true, 4, Some(OK250), None, Some(LATE), 9),
            finish(14, at, 2, false),
            (
                "attempt_recovery_receipt_add",
                vec![
                    acct(),
                    u(14),
                    a(id(0xCC)),
                    a(digest(0x77)),
                    a(id(ATT)),
                    u(3),
                    u(13),
                ],
            ),
        ];
        ok(m.txn(e, RELAY, &calls));
        assert_eq!(
            recipients(m, e, SUB),
            [
                row(0, 3, false, 4, Some(at + 300_000), Some(OK250), None, 3, 14),
                row(1, 3, false, 4, Some(at + 310_000), Some(OK250), None, 3, 14),
                row(2, 7, true, 4, Some(LATE), Some(OK250), None, 9, 14),
            ]
        );
        assert_eq!(dump(m, e, "d5_attempts"), [vec![id(ATT), V::B(false)]]);
        assert!(dump(m, e, "d5_reservations").is_empty());
        // Not completed: recovery leaves the submission open.
        assert_eq!(
            m.query(e, OWNER, "d5_submission", &[acct(), a(id(SUB))]),
            [vec![V::N, V::U(0), V::U(14)]]
        );
        assert_eq!(
            m.query(e, RELAY, "attempt_recovery_receipt", &[acct(), a(id(0xCC))]),
            [vec![digest(0x77), id(ATT), V::U(3), V::U(13), V::U(14)]]
        );
        // A second recovery finds the attempt inactive: Missing.
        let before = world_state(m, e);
        let again = vec![begin(14, at), finish(15, at, 2, false)];
        assert_eq!(m.txn(e, RELAY, &again), End::Refused(1, m.code("missing")));
        assert_eq!(world_state(m, e), before);
    });
    // A superseded owner's attempt: generation 1's, recovered by the
    // claimant of generation 2, which attempt_settle names by the
    // attempt's own identity.
    with_world(48, |m, _, e, clock| {
        claimed(m, e, 1);
        // Generation 1's lease ends; B takes the route as generation 2.
        clock.advance_ms(30_000);
        let at = NOW + 30_000;
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s5_owner_set",
                vec![
                    acct(),
                    s(ROUTE),
                    u(2),
                    a(id(0xB1)),
                    a(id(0xB2)),
                    t(at),
                    t(at + 30_000),
                ],
            )],
        ));
        let mut b = begin(11, at);
        b.1[6] = u(2);
        b.1[7] = a(id(0xB1));
        b.1[8] = a(id(0xB2));
        let calls = vec![
            b.clone(),
            ("attempt_consume", vec![acct(), u(12), a(id(ATT)), null()]),
            settle(12, 0, 1, 3, false, 4, None, None, Some(at + 300_000), 3),
            finish(12, at, 2, false),
            (
                "attempt_recovery_receipt_add",
                vec![
                    acct(),
                    u(12),
                    a(id(0xCD)),
                    a(digest(0x78)),
                    a(id(ATT)),
                    u(1),
                    u(11),
                ],
            ),
        ];
        // The attempt named by the claimant's own identity is not found.
        let mut wrong = calls.clone();
        wrong[3].1[6] = u(2);
        wrong[3].1[7] = a(id(0xB1));
        wrong[3].1[8] = a(id(0xB2));
        let before = world_state(m, e);
        assert_eq!(m.txn(e, RELAY, &wrong), End::Refused(3, m.code("missing")));
        assert_eq!(world_state(m, e), before);
        ok(m.txn(e, RELAY, &calls));
        assert_eq!(dump(m, e, "d5_attempts"), [vec![id(ATT), V::B(false)]]);
        // The superseded owner itself can no longer begin.
        let before = world_state(m, e);
        assert_eq!(
            m.txn(e, RELAY, &[begin(12, at)]),
            End::Refused(0, m.code("stale"))
        );
        assert_eq!(world_state(m, e), before);
    });
}

/// The relay on its route, or the owner on none, at `now`.
fn reclaim_page(m: &mut Mta<'_>, e: &mut Eng<'_>, relay: bool, now: i64) -> Vec<Vec<V>> {
    let (role, route) = if relay {
        (RELAY, s(ROUTE))
    } else {
        (OWNER, null())
    };
    let args = [acct(), route.clone(), t(now - 3_600_000)];
    let page = m.all(e, role, "reclaim_candidates", &args);
    if !page.is_empty() {
        let mut calls = vec![];
        if relay {
            calls.push(hold(now));
        }
        let ids = A::Arr(page.iter().map(|r| r[0].clone()).collect());
        calls.push(("attempts_reclaim", vec![acct(), route, ids]));
        let mut got = ok(m.txn(e, role, &calls));
        let mut want = page.clone();
        got.sort();
        want.sort();
        assert_eq!(got, want);
    }
    page
}

#[test]
fn sustained_attempt_receipts_drain_as_history_turns_over() {
    // Fill each class of final outcome separately. A completed attempt
    // also carries two phase receipts, an RCPT and a command receipt.
    for outcome in [4, 5, 6] {
        with_world(96, |m, _, e, _| {
            // s5_attempts uses generation 9, not this owner's 1.
            // Accepted attempts therefore need no current route reset.
            seed_owner(m, e);
            let held = nid(1023, 0x33);
            let reservation = || vec![acct(), u(10), a(held.clone()), a(enc(&[0]))];
            let add = |x: V, command_phase| {
                let mut calls = vec![];
                for (name, phase) in [
                    ("attempt_phase_receipt_add", 2),
                    ("attempt_phase_receipt_add", 3),
                    ("attempt_rcpt_receipt_add", 6),
                    ("attempt_command_receipt_add", command_phase),
                ] {
                    let mut call = receipt(name, 10, phase, 1);
                    call.1[2] = a(x.clone());
                    calls.push(call);
                }
                calls.push(if outcome == 6 {
                    (
                        "attempt_recovery_receipt_add",
                        vec![acct(), u(10), a(x.clone()), a(digest(1)), a(x), u(1), u(9)],
                    )
                } else {
                    let name = if outcome == 4 {
                        "attempt_acceptance_receipt_add"
                    } else {
                        "attempt_refusal_receipt_add"
                    };
                    let mut call = receipt(name, 10, outcome, 1);
                    call.1[2] = a(x);
                    call
                });
                calls
            };
            // Alternate one oldest-first reclaim with 64 more arrivals.
            // Use the ordinary admission commands for each last arrival.
            for batch in 0..32u16 {
                let start = batch * 64;
                let command_phase = 7 + u64::from(batch % 2);
                let group = || nids(start..start + 63, 0x33);
                let last = nid(start + 63, 0x33);
                ok(m.txn(
                    e,
                    OWNER,
                    &[(
                        "s5_attempts",
                        vec![
                            acct(),
                            s(ROUTE),
                            t(NOW - 1000 + i64::from(batch)),
                            nids(start..start + 64, 0x33),
                        ],
                    )],
                ));
                if batch >= 16 {
                    // No free slot in any ledger yet.
                    for call in add(last.clone(), command_phase) {
                        assert_eq!(
                            m.txn(e, RELAY, &[call]),
                            End::Refused(0, m.code("capacity"))
                        );
                    }
                    assert_eq!(reclaim_page(m, e, true, NOW).len(), 64);
                }
                let mut seeds = vec![
                    ("s5_phase_receipts", vec![acct(), u(2), group()]),
                    ("s5_phase_receipts", vec![acct(), u(3), group()]),
                    ("s5_rcpt_receipts", vec![acct(), group()]),
                    (
                        "s5_command_receipts",
                        vec![acct(), u(command_phase), group()],
                    ),
                ];
                match outcome {
                    4 => seeds.push(("s5_acceptance_receipts", vec![acct(), group()])),
                    5 => seeds.push(("s5_refusal_receipts", vec![acct(), group()])),
                    _ => {
                        for i in start..start + 63 {
                            seeds.push((
                                "s5_recovery_receipts",
                                vec![acct(), a(nid(i, 0x33)), nids(i..i + 1, 0x44)],
                            ));
                        }
                    }
                }
                ok(m.txn(e, OWNER, &seeds));
                let mut calls = add(last.clone(), command_phase);
                if last == held {
                    // Fill the last final slot with a claim. Hold it
                    // until reclamation has walked past this attempt.
                    calls.pop();
                    calls.push(("attempt_reserve", reservation()));
                }
                ok(m.txn(e, RELAY, &calls));
            }
            assert_eq!(
                dump(m, e, "d5_reservations"),
                [vec![held.clone(), enc(&[0])]]
            );
            let final_call = add(held.clone(), 8).pop().unwrap();
            ok(m.txn(e, RELAY, &[("attempt_consume", reservation()), final_call]));
            assert!(dump(m, e, "d5_reservations").is_empty());
            for _ in 0..16 {
                assert_eq!(reclaim_page(m, e, true, NOW).len(), 64);
            }
            assert!(reclaim_page(m, e, true, NOW).is_empty());
            for table in [
                "d5_phase_receipts",
                "d5_rcpt_receipts",
                "d5_command_receipts",
                "d5_acceptance_receipts",
                "d5_refusal_receipts",
                "d5_recovery_receipts",
            ] {
                assert!(dump(m, e, table).is_empty(), "{table}");
            }
        });
    }
}

#[test]
fn reclamation_deletes_what_postgres_deletes() {
    with_world(64, |m, _, e, clock| {
        seed_owner(m, e);
        clock.advance_ms(4_000_000);
        m.expires_ms = (NOW + 4_000_000) as u64 + 3_600_000;
        let now = NOW + 4_000_000;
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
                    t(now - 10),
                    t(now + 30_000),
                ],
            )],
        ));
        let cutoff = now - 3_600_000;
        // (attempt, route, prepared, active, reserved, accepted, reset,
        // owner current)
        struct At {
            id: V,
            route: &'static str,
            prepared: i64,
            active: bool,
            reserved: bool,
            accepted: bool,
            reset: bool,
            current: bool,
        }
        let mut world = vec![];
        let base = |n: u16| At {
            id: nid(n, 0x70),
            route: "other",
            prepared: cutoff - 10_000 + n as i64,
            active: false,
            reserved: false,
            accepted: false,
            reset: false,
            current: true,
        };
        // 70 reclaimable elsewhere and old, more than the 64 a call.
        for n in 0..70 {
            world.push(base(n));
        }
        world.push(At {
            route: "other",
            prepared: cutoff,
            ..base(100)
        });
        world.push(At {
            route: "other",
            prepared: cutoff - 1,
            ..base(101)
        });
        world.push(At {
            route: ROUTE,
            prepared: now,
            ..base(102)
        });
        world.push(At {
            active: true,
            route: "r3",
            ..base(103)
        });
        world.push(At {
            reserved: true,
            ..base(104)
        });
        world.push(At {
            accepted: true,
            ..base(105)
        });
        world.push(At {
            accepted: true,
            reset: true,
            ..base(106)
        });
        world.push(At {
            accepted: true,
            current: false,
            ..base(107)
        });
        // Seeds: each attempt with generation 1 (current) or 9.
        for at in &world {
            let mut calls = vec![(
                "s5_attempt",
                vec![
                    acct(),
                    a(at.id.clone()),
                    a(at.id.clone()),
                    s(at.route),
                    u(if at.current { 1 } else { 9 }),
                    t(at.prepared),
                    a(enc(&[0])),
                    a(V::B(at.active)),
                ],
            )];
            if at.reserved {
                calls.push((
                    "s5_reservation",
                    vec![acct(), a(at.id.clone()), a(enc(&[0]))],
                ));
            }
            if at.accepted {
                calls.push((
                    "s5_acceptance_receipts",
                    vec![acct(), A::Arr(vec![at.id.clone()])],
                ));
            }
            if at.reset {
                calls.push((
                    "s5_health_receipt",
                    vec![
                        acct(),
                        a(at.id.clone()),
                        s(ROUTE),
                        a(dest(DEST)),
                        u(3),
                        u(2),
                    ],
                ));
            }
            calls.push((
                "s5_phase_receipts",
                vec![acct(), u(2), A::Arr(vec![at.id.clone()])],
            ));
            calls.push((
                "s5_phase_receipts",
                vec![acct(), u(3), A::Arr(vec![at.id.clone()])],
            ));
            calls.push((
                "s5_rcpt_receipts",
                vec![acct(), A::Arr(vec![at.id.clone()])],
            ));
            calls.push((
                "s5_command_receipts",
                vec![acct(), u(7), A::Arr(vec![at.id.clone()])],
            ));
            calls.push((
                "s5_command_receipts",
                vec![acct(), u(8), A::Arr(vec![at.id.clone()])],
            ));
            calls.push((
                "s5_refusal_receipts",
                vec![acct(), A::Arr(vec![at.id.clone()])],
            ));
            calls.push((
                "s5_recovery_receipts",
                vec![acct(), a(at.id.clone()), A::Arr(vec![at.id.clone()])],
            ));
            if !at.reset {
                calls.push((
                    "s5_health_receipt",
                    vec![
                        acct(),
                        a(at.id.clone()),
                        s(ROUTE),
                        a(dest(DEST)),
                        u(1),
                        u(2),
                    ],
                ));
            }
            ok(m.txn(e, OWNER, &calls));
        }
        // Only the route owners seeded generation 1 match: the "other"
        // routes have no owner row, so the pending-reset owner join needs
        // one. Give route "other" a current owner of generation 1.
        ok(m.txn(
            e,
            OWNER,
            &[(
                "seed_owner",
                vec![
                    acct(),
                    s("other"),
                    a(dest(DEST)),
                    u(1),
                    a(id(BOOT)),
                    a(id(OPER)),
                    t(now - 10),
                    t(now + 30_000),
                ],
            )],
        ));
        // PostgreSQL's selection: retired, on the route or prepared
        // before the cutoff, no pending reset, no reservation, ORDER BY
        // prepared_at, attempt_id LIMIT 64. Maintenance's pass names no
        // route.
        let eligible = |x: &At, route: Option<&str>| {
            !x.active
                && (route == Some(x.route) || x.prepared < cutoff)
                && !(x.accepted && x.current && !x.reset)
                && !x.reserved
        };
        let mut model: Vec<&At> = world.iter().filter(|x| eligible(x, None)).collect();
        model.sort_by(|x, y| (x.prepared, &x.id).cmp(&(y.prepared, &y.id)));
        model.truncate(64);
        let want: Vec<Vec<V>> = model.iter().map(|x| vec![x.id.clone()]).collect();
        let got = reclaim_page(m, e, false, now);
        // Oldest first, by submission_attempts_prepared.
        assert_eq!(got, want);
        assert_eq!(got.len(), 64);
        let gone: std::collections::BTreeSet<V> = model.iter().map(|x| x.id.clone()).collect();
        let left = |rows: Vec<Vec<V>>| -> Vec<V> {
            let mut v: Vec<V> = rows.into_iter().map(|r| r[0].clone()).collect();
            v.dedup();
            v
        };
        let survivors: Vec<V> = world
            .iter()
            .filter(|x| !gone.contains(&x.id))
            .map(|x| x.id.clone())
            .collect();
        assert_eq!(left(dump(m, e, "d5_attempts")), survivors);
        for d in [
            "d5_phase_receipts",
            "d5_rcpt_receipts",
            "d5_command_receipts",
            "d5_refusal_receipts",
        ] {
            assert_eq!(left(dump(m, e, d)), survivors, "{d}");
        }
        let recov: Vec<V> = dump(m, e, "d5_recovery_receipts")
            .into_iter()
            .map(|r| r[1].clone())
            .collect();
        assert_eq!(recov, survivors);
        let health: Vec<V> = left(dump(m, e, "d5_health_receipts"));
        assert_eq!(health, survivors);
        // A publication on the route: the old rest and the route's
        // since the cutoff (102), oldest first. The cutoff boundary
        // (100, prepared at it, on another route) stays, one before it
        // went.
        let mut rest: Vec<&At> = world
            .iter()
            .filter(|x| !gone.contains(&x.id) && eligible(x, Some(ROUTE)))
            .collect();
        rest.sort_by(|x, y| (x.prepared, &x.id).cmp(&(y.prepared, &y.id)));
        let rest: Vec<Vec<V>> = rest.iter().map(|x| vec![x.id.clone()]).collect();
        let got = reclaim_page(m, e, true, now);
        assert_eq!(got, rest);
        assert_eq!(got.len(), 10);
        assert_eq!(got.last(), Some(&vec![nid(102, 0x70)]));
        assert!(reclaim_page(m, e, true, now).is_empty());
        let ids: Vec<V> = left(dump(m, e, "d5_attempts"));
        assert!(ids.contains(&nid(100, 0x70)) && !ids.contains(&nid(101, 0x70)));
    });
}

#[test]
fn reclamation_rechecks_a_stale_page() {
    with_world(64, |m, _, e, _| {
        seed_owner(m, e);
        // Every probe hits, none may delete. Include an active
        // attempt, one awaiting a route reset and 62 on another
        // route just at the one-hour cutoff.
        let cutoff = NOW - 3_600_000;
        let others: Vec<u8> = (3..=64).collect();
        ok(m.txn(
            e,
            OWNER,
            &[
                attempt(id(1), ROUTE, 1, NOW, true),
                attempt(id(2), ROUTE, 1, NOW, false),
                ("s5_acceptance_receipts", vec![acct(), ids(&[2])]),
                (
                    "s5_attempts",
                    vec![acct(), s("other"), t(cutoff), ids(&others)],
                ),
            ],
        ));
        let before = world_state(m, e);
        let all: Vec<u8> = (1..=64).collect();
        let reclaim = ("attempts_reclaim", vec![acct(), s(ROUTE), ids(&all)]);
        assert!(ok(m.txn(e, RELAY, &[hold(NOW), reclaim])).is_empty());
        assert_eq!(world_state(m, e), before);
    });
    with_world(64, |m, _, e, _| {
        ok(m.txn(
            e,
            OWNER,
            &[("s5_attempts", vec![acct(), s(ROUTE), t(NOW), ids(&[1, 2])])],
        ));
        let args = [acct(), s(ROUTE), t(NOW - 3_600_000)];
        let page = m.all(e, OWNER, "reclaim_candidates", &args);
        assert_eq!(page, [vec![id(1)], vec![id(2)]]);
        ok(m.txn(
            e,
            OWNER,
            &[("s5_reservation", vec![acct(), a(id(1)), a(enc(&[0]))])],
        ));
        let reclaim = || ("attempts_reclaim", vec![acct(), s(ROUTE), ids(&[1, 2])]);
        assert_eq!(ok(m.txn(e, OWNER, &[reclaim()])), [vec![id(2)]]);
        assert!(ok(m.txn(e, OWNER, &[reclaim()])).is_empty());
        assert_eq!(dump(m, e, "d5_attempts"), [vec![id(1), V::B(false)]]);
    });
}

#[test]
fn reclamation_walks_an_account_s_every_attempt() {
    // The only eligible attempt follows a page of protected history.
    with_world(128, |m, _, e, clock| {
        seed_owner(m, e);
        let now = later(m, e, clock, 4_000_000);
        let old = now - 3_600_001;
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s5_attempts",
                vec![acct(), s("other"), t(old - 9), nids(0..400, 0x72)],
            )],
        ));
        for c in 0..2u16 {
            let calls: Vec<(&'static str, Vec<A>)> = (c * 200..(c + 1) * 200)
                .map(|n| {
                    (
                        "s5_reservation",
                        vec![acct(), a(nid(n, 0x72)), a(enc(&[0]))],
                    )
                })
                .collect();
            ok(m.txn(e, OWNER, &calls));
        }
        ok(m.txn(
            e,
            OWNER,
            &[
                (
                    "s5_attempts",
                    vec![acct(), s("other"), t(old - 5), nids(0..400, 0x73)],
                ),
                ("s5_acceptance_receipts", vec![acct(), nids(0..400, 0x73)]),
                (
                    "seed_owner",
                    vec![
                        acct(),
                        s("other"),
                        a(dest(DEST)),
                        u(9),
                        a(id(BOOT)),
                        a(id(OPER)),
                        t(now - 10),
                        t(now + 30_000),
                    ],
                ),
                (
                    "s5_attempts",
                    vec![acct(), s("r9"), t(now - 9), nids(0..224, 0x75)],
                ),
                (
                    "s5_attempts",
                    vec![acct(), s(ROUTE), t(now - 1), nids(0..1, 0x74)],
                ),
            ],
        ));
        assert_eq!(dump(m, e, "d5_attempts").len(), 1025);
        let args = [acct(), s(ROUTE), t(now - 3_600_000)];
        let (plan, cuts) = pages(m, e, "reclaim_candidates", &args);
        assert!(cuts > 0);
        assert_eq!(plan, [vec![nid(0, 0x74)]]);
        assert_eq!(reclaim_page(m, e, true, now), plan);
        assert_eq!(dump(m, e, "d5_attempts").len(), 1024);
    });
}

/// An attempt row: id, route, generation, prepared, active.
fn attempt(
    n: V,
    route: &str,
    generation: u64,
    prepared: i64,
    active: bool,
) -> (&'static str, Vec<A>) {
    (
        "s5_attempt",
        vec![
            acct(),
            a(n.clone()),
            a(n),
            s(route),
            u(generation),
            t(prepared),
            a(enc(&[0])),
            a(V::B(active)),
        ],
    )
}

/// Read every page of `name`, counting the cuts.
fn pages(m: &mut Mta<'_>, e: &Eng<'_>, name: &str, args: &[A]) -> (Vec<Vec<V>>, usize) {
    let mut out = vec![];
    let mut cuts = 0;
    let mut cont: Option<Vec<u8>> = None;
    loop {
        let (d, rows, next) = m.page(e, RELAY, name, args, cont.as_deref()).unwrap();
        out.extend(rows);
        if !d.partial {
            return (out, cuts);
        }
        cuts += 1;
        cont = Some(next);
    }
}

#[test]
fn the_attempt_s_reads_return_postgres_s_rows() {
    with_world(64, |m, _, e, _| {
        seed_owner(m, e);
        ok(m.txn(
            e,
            OWNER,
            &[
                (
                    "s5_submission",
                    vec![acct(), a(id(SUB)), u(1000), t(LATE), null(), u(0)],
                ),
                attempt(id(ATT), ROUTE, 1, NOW, true),
                attempt(id(0xAC), "r2", 1, NOW, true),
            ],
        ));
        // 900 recipients queued ahead, then 50 of ATT's in flight, 25 of
        // another attempt's, 25 more of ATT's.
        for c in 0..4u32 {
            let ords: Vec<V> = (c * 225..(c + 1) * 225).map(|o| V::U(o.into())).collect();
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "s2_ordinals",
                    vec![acct(), a(id(SUB)), u(1), t(NOW), A::Arr(ords)],
                )],
            ));
        }
        let run = |r: std::ops::Range<u32>| A::Arr(r.map(|o| V::U(o.into())).collect());
        ok(m.txn(
            e,
            OWNER,
            &[
                (
                    "s5_inflight",
                    vec![acct(), a(id(SUB)), a(id(ATT)), run(900..950)],
                ),
                (
                    "s5_inflight",
                    vec![acct(), a(id(SUB)), a(id(0xAC)), run(950..975)],
                ),
                (
                    "s5_inflight",
                    vec![acct(), a(id(SUB)), a(id(ATT)), run(975..1000)],
                ),
            ],
        ));
        // `.. WHERE account=$1 AND submission_id=$2 AND attempt_id=$3 AND
        // state=2 ORDER BY ordinal`.
        let model: Vec<Vec<V>> = (900..950)
            .chain(975..1000)
            .map(|o: u64| {
                vec![
                    V::U(o),
                    V::U(1),
                    V::N,
                    V::N,
                    V::U(0),
                    V::U(5),
                    V::T(900_000),
                    V::B(false),
                    V::U(1),
                    V::N,
                ]
            })
            .collect();
        let args = [acct(), a(id(SUB)), a(id(ATT))];
        let (rows, cuts) = pages(m, e, "attempt_recipients", &args);
        assert_eq!(rows, model);
        // A submission's at most 1,000 recipients are within the scan,
        // and a walk with no probe reads its leaves in far fewer than
        // a query's 4,096 storage reads: the 900 ahead are one page.
        assert_eq!(cuts, 0);
        // envelope_recipients: `ordinal=ANY($3) ORDER BY ordinal`.
        let want: Vec<u64> = vec![3, 899, 900, 999];
        let got = m.query(
            e,
            RELAY,
            "envelope_recipients",
            &[
                acct(),
                a(id(SUB)),
                A::Arr(vec![V::U(999), V::U(3), V::U(900), V::U(899), V::U(5000)]),
            ],
        );
        let ords: Vec<V> = got.iter().map(|r| r[0].clone()).collect();
        assert_eq!(ords, want.iter().map(|&o| V::U(o)).collect::<Vec<_>>());
        assert_eq!(got[2][3], id(ATT));
        assert_eq!(got[1][3], V::N);
        // envelope_submission: the route and destination must match.
        let env = |m: &mut Mta<'_>, route: &str, d: u8| {
            m.query(
                e,
                RELAY,
                "envelope_submission",
                &[acct(), a(id(SUB)), s(route), a(dest(d))],
            )
        };
        assert_eq!(
            env(m, ROUTE, DEST),
            [vec![
                txt("me@example.org"),
                V::U(1000),
                V::T(0),
                V::T(LATE),
                V::N,
                V::U(5)
            ]]
        );
        assert!(env(m, "r2", DEST).is_empty());
        assert!(env(m, ROUTE, 0xD1).is_empty());
        // attempt_body: the transmitted blob of an uncompleted submission.
        let blobs = m.query(e, OWNER, "d2_blobs", &[acct()]);
        let blob = blobs.iter().find(|r| r[0] == id(1)).cloned().unwrap();
        let body = |m: &mut Mta<'_>, route: &str| {
            m.query(
                e,
                RELAY,
                "attempt_body",
                &[acct(), a(id(SUB)), s(route), a(dest(DEST))],
            )
        };
        assert_eq!(
            body(m, ROUTE),
            [vec![
                id(1),
                V::U(5),
                blob[1].clone(),
                blob[2].clone(),
                blob[3].clone(),
                blob[4].clone(),
                blob[5].clone()
            ]]
        );
        assert!(body(m, "r2").is_empty());
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s5_submission",
                vec![acct(), a(id(0x95)), u(1), t(LATE), t(NOW), u(0)],
            )],
        ));
        assert!(m
            .query(
                e,
                RELAY,
                "attempt_body",
                &[acct(), a(id(0x95)), s(ROUTE), a(dest(DEST))]
            )
            .is_empty());
    });
}

#[test]
fn release_canceled_releases_what_postgres_releases() {
    // (what, route argument, completed, other recipient state, the
    // attempt's recipient state, reserved, owner current, released)
    let cases: &[ReleaseCase] = &[
        ("named", Some(ROUTE), true, 6, 6, false, true, true),
        ("another route", Some("r2"), true, 6, 6, false, true, false),
        ("uncompleted", Some(ROUTE), false, 6, 6, false, true, false),
        (
            "a recipient not canceled",
            Some(ROUTE),
            true,
            4,
            6,
            false,
            true,
            false,
        ),
        (
            "the attempt's recipient not canceled",
            Some(ROUTE),
            true,
            6,
            5,
            false,
            true,
            false,
        ),
        ("reserved", Some(ROUTE), true, 6, 6, true, true, false),
        (
            "abandoned, a current owner",
            None,
            true,
            6,
            6,
            false,
            true,
            false,
        ),
        (
            "abandoned, no current owner",
            None,
            true,
            6,
            6,
            false,
            false,
            true,
        ),
    ];
    for &(what, route, completed, other, mine, reserved, current, released) in cases {
        with_world(48, |m, _, e, _| {
            seed_owner(m, e);
            let mut seeds = vec![
                (
                    "s5_submission",
                    vec![
                        acct(),
                        a(id(SUB)),
                        u(2),
                        t(LATE),
                        if completed { t(NOW) } else { null() },
                        u(0),
                    ],
                ),
                (
                    "s5_attempt",
                    vec![
                        acct(),
                        a(id(ATT)),
                        a(id(SUB)),
                        s(ROUTE),
                        u(if current { 1 } else { 2 }),
                        t(NOW),
                        a(enc(&[0])),
                        a(V::B(true)),
                    ],
                ),
                (
                    "s5_recipient",
                    vec![
                        acct(),
                        a(id(SUB)),
                        u(0),
                        u(mine),
                        a(V::B(false)),
                        a(id(ATT)),
                        u(4),
                        null(),
                        null(),
                        u(7),
                    ],
                ),
                (
                    "s5_recipient",
                    vec![
                        acct(),
                        a(id(SUB)),
                        u(1),
                        u(other),
                        a(V::B(false)),
                        null(),
                        u(0),
                        null(),
                        null(),
                        u(7),
                    ],
                ),
            ];
            if reserved {
                seeds.push(("s5_reservation", vec![acct(), a(id(ATT)), a(enc(&[0]))]));
            }
            ok(m.txn(e, OWNER, &seeds));
            let got = ok(m.txn(
                e,
                RELAY,
                &[("release_canceled", vec![acct(), opt(route), a(id(ATT))])],
            ));
            let want: Vec<Vec<V>> = if released {
                vec![vec![id(ATT)]]
            } else {
                vec![]
            };
            assert_eq!(got, want, "{what}");
            assert_eq!(
                dump(m, e, "d5_attempts"),
                [vec![id(ATT), V::B(!released)]],
                "{what}"
            );
        });
    }
}

#[test]
fn route_health_is_written_as_postgres_writes_it() {
    with_world(64, |m, _, e, _| {
        claimed(m, e, 1);
        let fail = |att: u8, old: u64, reason: u64, next: i64, repair: Option<u64>| {
            (
                "route_health_fail",
                vec![
                    acct(),
                    s(ROUTE),
                    a(dest(DEST)),
                    u(1),
                    a(id(BOOT)),
                    a(id(OPER)),
                    a(id(att)),
                    a(digest(att)),
                    u(old),
                    u(reason),
                    t(NOW),
                    t(next),
                    repair.map_or(null(), u),
                ],
            )
        };
        let code = |m: &Mta<'_>, n: &str| m.code(n);
        // The first failure: revision 1, failure_count 1, its receipt.
        let got = ok(m.txn(e, RELAY, &[hold(NOW), fail(ATT, 0, 3, NOW + 1000, None)]));
        assert_eq!(got, [vec![V::U(1)]]);
        assert_eq!(
            dump(m, e, "d5_health"),
            [vec![
                txt(ROUTE),
                dest(DEST),
                V::U(1),
                V::U(1),
                V::U(3),
                V::T(NOW),
                V::T(NOW + 1000),
                V::N
            ]]
        );
        let receipt = m.query(e, RELAY, "route_health_receipt", &[acct(), a(id(ATT))]);
        assert_eq!(
            receipt,
            [vec![
                digest(ATT),
                txt(ROUTE),
                dest(DEST),
                V::U(1),
                V::U(0),
                V::U(1),
                V::U(1),
                V::U(3),
                V::T(NOW),
                V::T(NOW + 1000),
                V::N
            ]]
        );
        // A second attempt fails with Tls: failure_count + 1, latched.
        ok(m.txn(
            e,
            OWNER,
            &[
                ("s5_active", vec![acct(), a(id(ATT)), a(V::B(false))]),
                attempt(id(0xAC), ROUTE, 1, NOW, true),
                attempt(id(0xAD), ROUTE, 1, NOW, false),
                (
                    "s5_acceptance_receipts",
                    vec![acct(), A::Arr(vec![id(0xAD)])],
                ),
            ],
        ));
        let before = world_state(m, e);
        let cases: Vec<(&str, Call, End)> = vec![
            (
                "an unknown attempt",
                fail(0xEE, 1, 3, NOW + 1000, None),
                End::Refused(1, code(m, "missing")),
            ),
            (
                "an inactive attempt",
                fail(ATT, 1, 3, NOW + 1000, None),
                End::Refused(1, code(m, "conflict")),
            ),
            (
                "Tls without the repair generation",
                fail(0xAC, 1, 4, NOW + 1000, None),
                End::Refused(1, code(m, "integrity")),
            ),
            (
                "Network with one",
                fail(0xAC, 1, 3, NOW + 1000, Some(1)),
                End::Refused(1, code(m, "integrity")),
            ),
            (
                "another selection's generation",
                fail(0xAC, 1, 4, NOW + 1000, Some(2)),
                End::Refused(1, code(m, "integrity")),
            ),
            (
                "no prior read over a prior",
                fail(0xAC, 0, 3, NOW + 1000, None),
                End::Refused(1, code(m, "stale")),
            ),
            (
                "a stale prior",
                fail(0xAC, 2, 3, NOW + 1000, None),
                End::Refused(1, code(m, "stale")),
            ),
        ];
        for (what, call, want) in cases {
            assert_eq!(m.txn(e, RELAY, &[hold(NOW), call]), want, "{what}");
            assert_eq!(world_state(m, e), before, "{what}");
        }
        // Prepared after `at`: Clock.
        let mut early = fail(0xAC, 1, 3, NOW + 1000, None);
        early.1[10] = t(NOW - 1);
        early.1[11] = t(NOW + 999);
        assert_eq!(
            m.txn(e, RELAY, &[hold(NOW), early]),
            End::Refused(1, code(m, "clock"))
        );
        let got = ok(m.txn(
            e,
            RELAY,
            &[hold(NOW), fail(0xAC, 1, 4, NOW + 2000, Some(1))],
        ));
        assert_eq!(got, [vec![V::U(2)]]);
        assert_eq!(
            dump(m, e, "d5_health"),
            [vec![
                txt(ROUTE),
                dest(DEST),
                V::U(2),
                V::U(2),
                V::U(4),
                V::T(NOW),
                V::T(NOW + 2000),
                V::U(1)
            ]]
        );
        // A repair: revision + 1, the latch cleared, the receipt keeps
        // the failure state.
        let repair = |op: u8, old: u64, at: i64| {
            (
                "route_health_repair",
                vec![
                    acct(),
                    s(ROUTE),
                    a(dest(DEST)),
                    a(id(op)),
                    a(digest(op)),
                    u(old),
                    t(at),
                ],
            )
        };
        let before = world_state(m, e);
        for (what, call, want) in [
            (
                "stale",
                repair(0xCE, 1, NOW),
                End::Refused(1, code(m, "stale")),
            ),
            (
                "failed after `at`",
                repair(0xCE, 2, NOW - 1),
                End::Refused(1, code(m, "clock")),
            ),
        ] {
            assert_eq!(m.txn(e, RELAY, &[hold(NOW), call]), want, "{what}");
            assert_eq!(world_state(m, e), before, "{what}");
        }
        ok(m.txn(e, RELAY, &[hold(NOW), repair(0xCE, 2, NOW)]));
        assert_eq!(
            dump(m, e, "d5_health"),
            [vec![
                txt(ROUTE),
                dest(DEST),
                V::U(3),
                V::U(2),
                V::U(4),
                V::T(NOW),
                V::T(NOW + 2000),
                V::N
            ]]
        );
        assert_eq!(
            m.query(e, RELAY, "route_health_receipt", &[acct(), a(id(0xCE))]),
            [vec![
                digest(0xCE),
                txt(ROUTE),
                dest(DEST),
                V::U(2),
                V::U(2),
                V::U(3),
                V::U(2),
                V::U(4),
                V::T(NOW),
                V::T(NOW + 2000),
                V::N
            ]]
        );
        // Unlatched now: Conflict.
        let before = world_state(m, e);
        assert_eq!(
            m.txn(e, RELAY, &[hold(NOW), repair(0xCF, 3, NOW)]),
            End::Refused(1, code(m, "conflict"))
        );
        assert_eq!(world_state(m, e), before);
        // A success: the accepted, inactive attempt 0xAD resets the row.
        let reset = |att: u8, old: u64| {
            (
                "route_health_reset",
                vec![
                    acct(),
                    s(ROUTE),
                    a(dest(DEST)),
                    u(1),
                    a(id(BOOT)),
                    a(id(OPER)),
                    a(id(att)),
                    a(digest(att)),
                    u(old),
                    t(NOW),
                ],
            )
        };
        for (what, call, want) in [
            (
                "active",
                reset(0xAC, 3),
                End::Refused(1, code(m, "conflict")),
            ),
            (
                "not accepted",
                reset(ATT, 3),
                End::Refused(1, code(m, "conflict")),
            ),
            (
                "unknown",
                reset(0xEE, 3),
                End::Refused(1, code(m, "missing")),
            ),
            ("stale", reset(0xAD, 2), End::Refused(1, code(m, "stale"))),
        ] {
            assert_eq!(m.txn(e, RELAY, &[hold(NOW), call]), want, "{what}");
            assert_eq!(world_state(m, e), before, "{what}");
        }
        ok(m.txn(e, RELAY, &[hold(NOW), reset(0xAD, 3)]));
        assert_eq!(
            dump(m, e, "d5_health"),
            [vec![
                txt(ROUTE),
                dest(DEST),
                V::U(4),
                V::U(0),
                V::U(0),
                V::N,
                V::N,
                V::N
            ]]
        );
        assert_eq!(
            m.query(e, RELAY, "route_health_receipt", &[acct(), a(id(0xAD))])[0][3..8],
            [V::U(3), V::U(3), V::U(4), V::U(0), V::U(0)]
        );
        // route_health_hold: the revision as read.
        let hold_rev = |rev: u64, d: u8| {
            (
                "route_health_hold",
                vec![acct(), s(ROUTE), a(dest(d)), u(rev)],
            )
        };
        ok(m.txn(e, RELAY, &[hold(NOW), hold_rev(4, DEST)]));
        ok(m.txn(e, RELAY, &[hold(NOW), hold_rev(0, 0xD1)]));
        for (rev, d) in [(3, DEST), (0, DEST), (1, 0xD1)] {
            assert_eq!(
                m.txn(e, RELAY, &[hold(NOW), hold_rev(rev, d)]),
                End::Refused(1, code(m, "stale")),
                "{rev} {d}"
            );
        }
        assert_eq!(
            m.query(
                e,
                RELAY,
                "route_health_state",
                &[acct(), s(ROUTE), a(dest(DEST))]
            ),
            [vec![V::U(4), V::U(0), V::U(0), V::N, V::N, V::N]]
        );
    });
}

#[test]
fn route_health_capacity_is_postgres_s() {
    // `(prior none and count(route_health) >= 1024) or count(receipts) >=
    // 1024`: (health rows, receipts, prior, admitted).
    let cases: &[(u16, u16, bool, bool)] = &[
        (1023, 0, false, true),
        (1024, 0, false, false),
        (1024, 0, true, true),
        (0, 1023, false, true),
        (0, 1024, false, false),
        (0, 1024, true, false),
    ];
    for &(health, receipts, prior, admitted) in cases {
        with_world(64, |m, _, e, _| {
            claimed(m, e, 1);
            let mut seeds = vec![];
            let names: Vec<V> = (0..health).map(|n| txt(&format!("h{n}"))).collect();
            if prior {
                // One of the rows is the route's own.
                seeds.push((
                    "s5_health",
                    vec![
                        acct(),
                        s(ROUTE),
                        a(dest(DEST)),
                        u(1),
                        u(0),
                        u(0),
                        null(),
                        null(),
                        null(),
                    ],
                ));
                if health > 0 {
                    seeds.push(("s5_healths", vec![acct(), A::Arr(names[1..].to_vec())]));
                }
            } else if health > 0 {
                seeds.push(("s5_healths", vec![acct(), A::Arr(names)]));
            }
            if receipts > 0 {
                seeds.push(("s5_health_receipts", vec![acct(), nids(0..receipts, 0x61)]));
            }
            if !seeds.is_empty() {
                ok(m.txn(e, OWNER, &seeds));
            }
            let call = (
                "route_health_fail",
                vec![
                    acct(),
                    s(ROUTE),
                    a(dest(DEST)),
                    u(1),
                    a(id(BOOT)),
                    a(id(OPER)),
                    a(id(ATT)),
                    a(digest(1)),
                    u(u64::from(prior)),
                    u(3),
                    t(NOW),
                    t(NOW + 1000),
                    null(),
                ],
            );
            let before = world_state(m, e);
            let got = m.txn(e, RELAY, &[hold(NOW), call]);
            if admitted {
                ok(got);
            } else {
                assert_eq!(
                    got,
                    End::Refused(1, m.code("capacity")),
                    "{health} {receipts} {prior}"
                );
                assert_eq!(world_state(m, e), before);
            }
        });
    }
}

#[test]
fn route_receipt_expiry_deletes_what_postgres_deletes() {
    with_world(64, |m, _, e, clock| {
        claimed(m, e, 1);
        let now = later(m, e, clock, 4_000_000);
        let cutoff = now - 3_600_000;
        struct Rc {
            n: u8,
            action: u64,
            route: &'static str,
            // (active, prepared)
            attempt: Option<(bool, i64)>,
            reserved: bool,
        }
        let rc = |n, action, route, attempt, reserved| Rc {
            n,
            action,
            route,
            attempt,
            reserved,
        };
        let world = [
            rc(0x01, 1, "r1", None, false),
            rc(0x02, 3, "r1", None, false),
            rc(0x03, 1, "r3", Some((true, cutoff - 5)), false),
            rc(0x04, 3, "r4", Some((false, cutoff - 5)), false),
            rc(0x05, 1, "r1", Some((false, cutoff)), false),
            rc(0x06, 1, "r1", Some((false, cutoff - 1)), false),
            rc(0x07, 1, ROUTE, Some((false, now)), false),
            rc(0x08, 1, ROUTE, Some((false, now)), true),
            rc(0x09, 2, "r1", None, false),
        ];
        for r in &world {
            let mut seeds = vec![];
            if let Some((active, prepared)) = r.attempt {
                seeds.push(attempt(id(r.n), &format!("x{}", r.n), 1, prepared, active));
            }
            if r.reserved {
                seeds.push(("s5_reservation", vec![acct(), a(id(r.n)), a(enc(&[0]))]));
            }
            seeds.push((
                "s5_health_receipt",
                vec![
                    acct(),
                    a(id(r.n)),
                    s(r.route),
                    a(dest(DEST)),
                    u(r.action),
                    u(1),
                ],
            ));
            ok(m.txn(e, OWNER, &seeds));
        }
        let before: Vec<V> = dump(m, e, "d5_health_receipts")
            .into_iter()
            .map(|r| r[0].clone())
            .collect();
        // `r.action IN (1,3) AND NOT EXISTS(reservation) AND NOT
        // EXISTS(attempt .. AND (a.active OR r.action=3 OR (r.route_name<>$2
        // AND a.prepared_at>=$3)))`.
        let kept: Vec<V> = world
            .iter()
            .filter(|r| {
                let gone = (r.action == 1 || r.action == 3)
                    && !r.reserved
                    && !r.attempt.is_some_and(|(active, prepared)| {
                        active || r.action == 3 || (r.route != ROUTE && prepared >= cutoff)
                    });
                !gone
            })
            .map(|r| id(r.n))
            .collect();
        assert!(kept.len() > 2 && kept.len() < before.len());
        ok(m.txn(
            e,
            RELAY,
            &[hold(now), ("route_receipts_expire", vec![acct(), s(ROUTE)])],
        ));
        let after: Vec<V> = dump(m, e, "d5_health_receipts")
            .into_iter()
            .map(|r| r[0].clone())
            .collect();
        assert_eq!(after, kept);
    });
    // The repair receipts past a route's newest four, one a call.
    with_world(48, |m, _, e, _| {
        let mut seeds = vec![];
        for rev in 1..=7u8 {
            seeds.push((
                "s5_repair_receipt",
                vec![acct(), a(id(rev)), s(ROUTE), a(dest(DEST)), u(rev.into())],
            ));
        }
        for rev in 1..=4u8 {
            seeds.push((
                "s5_repair_receipt",
                vec![
                    acct(),
                    a(id(0x10 + rev)),
                    s(ROUTE),
                    a(dest(0xD1)),
                    u(rev.into()),
                ],
            ));
        }
        // Another route's four at DEST, newer than all of ROUTE's.
        for rev in 8..=11u8 {
            seeds.push((
                "s5_repair_receipt",
                vec![
                    acct(),
                    a(id(0x39 + rev)),
                    s("r2"),
                    a(dest(DEST)),
                    u(rev.into()),
                ],
            ));
        }
        seeds.push((
            "s5_health_receipt",
            vec![acct(), a(id(0x20)), s(ROUTE), a(dest(DEST)), u(1), u(1)],
        ));
        ok(m.txn(e, OWNER, &seeds));
        let expire = |n: u8| ("route_repair_receipt_expire", vec![acct(), a(id(n))]);
        // Kept: a failure receipt, though six repair receipts of its
        // route and destination are newer; two of ROUTE's newest four
        // at DEST, though r2's four there are newer still; 0xD1's
        // oldest, three newer at 0xD1 though six of the route's at DEST
        // are; r2's oldest; and an operation of no receipt.
        let before = world_state(m, e);
        for n in [0x20, 7, 4, 0x11, 0x41, 0x30] {
            ok(m.txn(e, RELAY, &[expire(n)]));
            assert_eq!(world_state(m, e), before, "{n:#x}");
        }
        // Newest first, as a snapshot's later receipts may be: each
        // judged by the row's own route, destination and revision.
        for rev in (1..=7u8).rev() {
            ok(m.txn(e, RELAY, &[expire(rev)]));
        }
        for rev in 1..=4u8 {
            ok(m.txn(e, RELAY, &[expire(0x10 + rev)]));
            ok(m.txn(e, RELAY, &[expire(0x40 + rev)]));
        }
        // `r.operation NOT IN (.. ORDER BY k.new_revision DESC LIMIT 4)`:
        // revisions 1 to 3 of ROUTE's at DEST go; 0xD1's four, r2's and
        // the failure stay.
        let after: Vec<V> = dump(m, e, "d5_health_receipts")
            .into_iter()
            .map(|r| r[0].clone())
            .collect();
        let want: Vec<V> = (4..=7)
            .chain(0x11..=0x14)
            .chain([0x20])
            .chain(0x41..=0x44)
            .map(id)
            .collect();
        assert_eq!(after, want);
    });
}

#[test]
fn route_reads_return_postgres_s_rows() {
    with_world(64, |m, _, e, _| {
        claimed(m, e, 1);
        // 1,020 attempts of no current owner ahead, then four more.
        // The scan of 1,025 holds all 1,024 plus the end probe.
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s5_attempts",
                vec![acct(), s("other"), t(NOW), nids(0..1020, 0x70)],
            )],
        ));
        ok(m.txn(
            e,
            OWNER,
            &[
                attempt(id(0xF1), ROUTE, 1, NOW, false),
                (
                    "s5_acceptance_receipts",
                    vec![acct(), A::Arr(vec![id(0xF1)])],
                ),
                attempt(id(0xF2), ROUTE, 1, NOW, false),
                attempt(id(0xF4), ROUTE, 2, NOW, false),
                (
                    "s5_acceptance_receipts",
                    vec![acct(), A::Arr(vec![id(0xF4)])],
                ),
                ("s5_acceptance_receipts", vec![acct(), nids(0..1, 0x70)]),
            ],
        ));
        // occupancy()'s reserved: an owner's current attempts, active or
        // accepted.
        let (rows, cuts) = pages(m, e, "route_reserved", &[acct()]);
        assert_eq!(
            rows,
            [
                vec![id(ATT), txt(ROUTE), dest(DEST)],
                vec![id(0xF1), txt(ROUTE), dest(DEST)]
            ]
        );
        assert_eq!(dump(m, e, "d5_attempts").len(), 1024);
        assert_eq!(cuts, 0);
        // More history forces a cut before the second result.
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s5_attempts",
                vec![acct(), s("other"), t(NOW), nids(1020..1024, 0x70)],
            )],
        ));
        let (resumed, cuts) = pages(m, e, "route_reserved", &[acct()]);
        assert!(cuts > 0);
        assert_eq!(resumed, rows);
        // route_health_keys and route_receipt_operations read the
        // account's whole sets, 1,024 and one more.
        let names: Vec<V> = (0..1024).map(|n| txt(&format!("h{n:04}"))).collect();
        ok(m.txn(
            e,
            OWNER,
            &[("s5_healths", vec![acct(), A::Arr(names.clone())])],
        ));
        ok(m.txn(
            e,
            OWNER,
            &[("s5_health_receipts", vec![acct(), nids(0..1024, 0x61)])],
        ));
        let (keys, _) = pages(m, e, "route_health_keys", &[acct()]);
        let got: Vec<V> = keys.iter().map(|r| r[0].clone()).collect();
        assert_eq!(got, names);
        let (ops, _) = pages(m, e, "route_receipt_operations", &[acct()]);
        assert_eq!(ops.len(), 1024);
    });
}

#[test]
fn excess_recovery_receipts_block_both_attempt_deletes() {
    for name in ["attempts_reclaim", "attempts_retire"] {
        with_world(48, |m, _, e, _| {
            ok(m.txn(
                e,
                OWNER,
                &[
                    attempt(id(0x57), ROUTE, 1, NOW, false),
                    (
                        "s5_recovery_receipts",
                        vec![acct(), a(id(0x57)), ids(&[1, 2])],
                    ),
                ],
            ));
            let args = if name == "attempts_reclaim" {
                vec![acct(), s(ROUTE), ids(&[0x57])]
            } else {
                vec![acct(), u(10), ids(&[0x57])]
            };
            let before = world_state(m, e);
            assert_eq!(
                m.txn(e, OWNER, &[(name, args)]),
                End::Refused(0, m.code("integrity")),
                "{name}"
            );
            assert_eq!(world_state(m, e), before);
        });
    }
}

#[test]
fn excess_repair_receipts_block_health_retirement() {
    for n in [1024u16, 1025] {
        with_world(64, |m, _, e, _| {
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "s5_health",
                    vec![
                        acct(),
                        s("old"),
                        a(dest(1)),
                        u(n.into()),
                        u(0),
                        u(0),
                        null(),
                        null(),
                        null(),
                    ],
                )],
            ));
            let seed: Vec<_> = (1..=n)
                .map(|n| {
                    (
                        "s5_repair_receipt",
                        vec![acct(), a(nid(n, 0x31)), s("old"), a(dest(1)), u(n.into())],
                    )
                })
                .collect();
            for chunk in seed.chunks(256) {
                ok(m.txn(e, OWNER, chunk));
            }
            let before = world_state(m, e);
            let call = (
                "route_health_retire",
                vec![acct(), s(ROUTE), a(dest(DEST)), s("old"), a(dest(1))],
            );
            if n == 1024 {
                ok(m.txn(e, OWNER, &[call]));
                assert!(dump(m, e, "d5_health").is_empty());
                assert!(dump(m, e, "d5_health_receipts").is_empty());
                return;
            }
            assert_eq!(
                m.txn(e, OWNER, &[call]),
                End::Refused(0, m.code("integrity"))
            );
            assert_eq!(world_state(m, e), before);
        });
    }
}

#[test]
fn the_route_owner_s_upkeep_is_postgres_s() {
    const IDLE: i64 = 604_800_000;
    with_world(64, |m, _, e, clock| {
        claimed(m, e, 1);
        let now = later(m, e, clock, IDLE + 1_000_000);
        // (route, last_clock, expires, an active attempt)
        let owners: &[(&str, i64, Option<i64>, bool)] = &[
            ("o1", now - IDLE - 1, None, false),
            ("o2", now - IDLE, None, false),
            ("o3", now - IDLE - 1, Some(now), false),
            ("o4", now - IDLE - 1, Some(now + 1), false),
            ("o5", now - IDLE - 1, None, true),
        ];
        for &(route, last, expires, active) in owners {
            let (boot, op) = if expires.is_some() {
                (a(id(1)), a(id(2)))
            } else {
                (null(), null())
            };
            let mut seeds = vec![(
                "seed_owner",
                vec![
                    acct(),
                    s(route),
                    a(dest(DEST)),
                    u(1),
                    boot,
                    op,
                    t(last),
                    optt(expires),
                ],
            )];
            if active {
                seeds.push(attempt(id(0x55), route, 1, now, true));
            }
            ok(m.txn(e, OWNER, &seeds));
        }
        // Cross the former cap and pass over protected leases.
        let old: Vec<V> = (0..1024).map(|i| txt(&format!("x{i}"))).collect();
        ok(m.txn(e, OWNER, &[("seed_owners", vec![acct(), A::Arr(old)])]));
        let mut after = txt("");
        let mut sizes = vec![];
        loop {
            let rows = m.all(e, RELAY, "route_owner_page", &[acct(), a(after.clone())]);
            let names: Vec<_> = rows.into_iter().map(|r| r[0].clone()).collect();
            let Some(last) = names.last() else { break };
            assert!(*last > after);
            after = last.clone();
            sizes.push(names.len());
            ok(m.txn(
                e,
                RELAY,
                &[
                    hold(now),
                    ("route_owners_retire", vec![acct(), s(ROUTE), A::Arr(names)]),
                ],
            ));
        }
        assert_eq!(sizes, [vec![64; 16], vec![6]].concat());
        // `o.route_name<>$2 AND (o.expires_at IS NULL OR o.expires_at<=$3)
        // AND o.last_clock<$3-$4 AND NOT EXISTS(active attempt)`.
        let mut want: Vec<V> = owners
            .iter()
            .filter(|(_, last, expires, active)| {
                !(expires.is_none_or(|x| x <= now) && *last < now - IDLE && !active)
            })
            .map(|(r, ..)| txt(r))
            .collect();
        want.push(txt(ROUTE));
        want.sort();
        let got: Vec<V> = dump(m, e, "d5_owners")
            .into_iter()
            .map(|r| r[0].clone())
            .collect();
        assert_eq!(got, want);
        assert_eq!(got.len(), 4);
    });
    // route_health_retire: one row a call.
    with_world(64, |m, _, e, clock| {
        claimed(m, e, 1);
        let now = later(m, e, clock, 10_000);
        let health = |name: &str, d: u8, next: Option<i64>, repair: Option<u64>| {
            let failed = next.map(|x| x - 1000);
            (
                "s5_health",
                vec![
                    acct(),
                    s(name),
                    a(dest(d)),
                    u(1),
                    u(u64::from(next.is_some())),
                    u(if repair.is_some() {
                        4
                    } else if next.is_some() {
                        3
                    } else {
                        0
                    }),
                    optt(failed),
                    optt(next),
                    repair.map_or(null(), u),
                ],
            )
        };
        ok(m.txn(
            e,
            OWNER,
            &[
                health("h1", 1, None, None),
                health("h2", 1, Some(now), None),
                health("h3", 1, Some(now + 1), None),
                health("h4", 1, Some(now), Some(1)),
                health(ROUTE, DEST, None, None),
                health("h6", 1, None, None),
                health("h7", DEST, None, None),
                health("h7", 1, None, None),
                health("h8", 1, None, None),
                health("h9", 1, None, None),
                health(ROUTE, 0xD1, None, None),
                (
                    "seed_owner",
                    vec![
                        acct(),
                        s("h6"),
                        a(dest(1)),
                        u(1),
                        null(),
                        null(),
                        t(0),
                        null(),
                    ],
                ),
                attempt(id(0x57), "h7", 1, now, true),
                (
                    "s5_repair_receipt",
                    vec![acct(), a(id(0x31)), s("h1"), a(dest(1)), u(1)],
                ),
                (
                    "s5_repair_receipt",
                    vec![acct(), a(id(0x32)), s("h1"), a(dest(1)), u(2)],
                ),
                (
                    "s5_repair_receipt",
                    vec![acct(), a(id(0x33)), s("h9"), a(dest(1)), u(1)],
                ),
                (
                    "s5_health_receipt",
                    vec![acct(), a(id(0x34)), s("h1"), a(dest(1)), u(1), u(1)],
                ),
            ],
        ));
        // h8: 1,000 completed submissions routed there ahead of one
        // uncompleted; h9: the 1,000 completed alone.
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s5_routed",
                vec![acct(), s("h8"), a(dest(1)), t(now), nids(0..1000, 0x80)],
            )],
        ));
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s5_routed",
                vec![
                    acct(),
                    s("h8"),
                    a(dest(1)),
                    null(),
                    nids(0xFFF0..0xFFF1, 0x80),
                ],
            )],
        ));
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s5_routed",
                vec![acct(), s("h9"), a(dest(1)), t(now), nids(0..1000, 0x81)],
            )],
        ));
        let retire = |name: &str, d: u8| {
            (
                "route_health_retire",
                vec![acct(), s(ROUTE), a(dest(DEST)), s(name), a(dest(d))],
            )
        };
        for (name, d) in [
            ("h1", 1),
            ("h2", 1),
            ("h3", 1),
            ("h4", 1),
            (ROUTE, DEST),
            ("h6", 1),
            ("h7", 1),
            ("h7", DEST),
            ("h8", 1),
            ("h9", 1),
            (ROUTE, 0xD1),
        ] {
            ok(m.txn(e, RELAY, &[hold(now), retire(name, d)]));
        }
        // h1, h2 (next_at at the clock), h7 at a destination with no attempt, h9 and the claimant route's
        // other destination go; the latched, the backed-off, the
        // claimant's own, the owned, the active and the queued stay.
        let got: Vec<(V, V)> = dump(m, e, "d5_health")
            .into_iter()
            .map(|r| (r[0].clone(), r[1].clone()))
            .collect();
        let want: Vec<(V, V)> = [
            ("h3", 1),
            ("h4", 1),
            ("h6", 1),
            ("h7", DEST),
            ("h8", 1),
            (ROUTE, DEST),
        ]
        .iter()
        .map(|&(n, d)| (txt(n), dest(d)))
        .collect();
        let mut want = want;
        want.sort();
        assert_eq!(got, want);
        // The retired rows' repair receipts go with them; the failure
        // receipt stays.
        let ops: Vec<V> = dump(m, e, "d5_health_receipts")
            .into_iter()
            .map(|r| r[0].clone())
            .collect();
        assert_eq!(ops, [id(0x34)]);
    });
}

#[test]
fn relay_hold_holds_what_relay_begin_does() {
    with_world(48, |m, _, e, clock| {
        claimed(m, e, 1);
        let with = |i: usize, v: A| {
            let mut h = hold(NOW);
            h.1[i] = v;
            h
        };
        let code = |m: &Mta<'_>, n: &str| m.code(n);
        let before = world_state(m, e);
        for (what, call, want) in [
            (
                "another selection",
                with(3, u(2)),
                End::Refused(0, code(m, "policy")),
            ),
            (
                "no owner",
                with(1, s("nobody")),
                End::Refused(0, code(m, "stale")),
            ),
            (
                "behind the owner's clock",
                with(8, t(NOW - 11)),
                End::Refused(0, code(m, "clock")),
            ),
            (
                "ahead of the commit's",
                with(8, t(NOW + 1)),
                End::Refused(0, code(m, "clock")),
            ),
            (
                "another generation",
                with(5, u(2)),
                End::Refused(0, code(m, "stale")),
            ),
            (
                "another boot",
                with(6, a(id(0xEE))),
                End::Refused(0, code(m, "stale")),
            ),
            (
                "another destination",
                with(2, a(dest(0xD1))),
                End::Refused(0, code(m, "stale")),
            ),
        ] {
            assert_eq!(m.txn(e, RELAY, &[call]), want, "{what}");
            assert_eq!(world_state(m, e), before, "{what}");
        }
        // The owner's clock itself and the lease's last millisecond.
        ok(m.txn(e, RELAY, &[hold(NOW - 10)]));
        clock.advance_ms(29_999);
        ok(m.txn(e, RELAY, &[hold(NOW + 29_999)]));
        clock.advance_ms(1);
        assert_eq!(
            m.txn(e, RELAY, &[hold(NOW + 30_000)]),
            End::Refused(0, code(m, "stale"))
        );
        // relay_hold advances nothing.
        assert_eq!(world_state(m, e), before);
    });
}

#[test]
fn recovery_receipts_are_capped_as_postgres_caps_them() {
    // admit_receipt over attempt_recovery_receipts: `used + claims >=
    // 1024` is Capacity, ATT's own reservation among the claims.
    for (n, admitted) in [(1022u16, true), (1023, false)] {
        with_world(64, |m, _, e, _| {
            claimed(m, e, 1);
            ok(m.txn(
                e,
                OWNER,
                &[
                    (
                        "s5_recovery_receipts",
                        vec![acct(), a(id(ATT)), nids(0..n, 0x42)],
                    ),
                    ("s5_reservation", vec![acct(), a(id(ATT)), a(enc(&[0]))]),
                ],
            ));
            let calls = vec![
                begin(11, NOW),
                (
                    "attempt_recovery_receipt_add",
                    vec![
                        acct(),
                        u(12),
                        a(id(0xCC)),
                        a(digest(0x77)),
                        a(id(ATT)),
                        u(1),
                        u(11),
                    ],
                ),
            ];
            let before = world_state(m, e);
            let got = m.txn(e, RELAY, &calls);
            if admitted {
                ok(got);
            } else {
                assert_eq!(got, End::Refused(1, m.code("capacity")), "{n}");
                assert_eq!(world_state(m, e), before);
            }
        });
    }
}

/// relay_begin for a Txn that consumes `reserved`'s final reservation.
fn begin_reserved(old: u64, at: i64, reserved: u8) -> Call {
    let mut b = begin(old, at);
    b.1[10] = a(id(reserved));
    b
}

#[test]
fn a_reservation_settles_past_the_headroom() {
    // postgres_sequence::next keeps sequence + claims + 1 <= u64::MAX:
    // each reservation is owed its own increment. A phase 3 at the
    // ceiling (MAX - 1,025) reserves; its acceptance must still publish.
    with_world(48, |m, _, e, _| {
        claimed(m, e, 1);
        ok(m.txn(e, OWNER, &[("s5_sequence", vec![acct(), u(MAX - 1025)])]));
        let s0 = MAX - 1025;
        ok(m.txn(
            e,
            RELAY,
            &[
                begin(s0, NOW),
                (
                    "attempt_reserve",
                    vec![acct(), u(s0 + 1), a(id(ATT)), a(enc(&[0]))],
                ),
                settle(s0 + 1, 0, 1, 2, false, 3, Some(OK250), None, None, 0),
                finish(s0 + 1, NOW, 0, true),
                receipt("attempt_phase_receipt_add", s0 + 1, 3, 1),
            ],
        ));
        let s1 = s0 + 1;
        let accept = |begin: Call| {
            vec![
                begin,
                (
                    "attempt_consume",
                    vec![acct(), u(s1 + 1), a(id(ATT)), a(enc(&[0]))],
                ),
                settle(
                    s1 + 1,
                    0,
                    3,
                    4,
                    false,
                    4,
                    Some(OK250),
                    Some(DATA250),
                    None,
                    0,
                ),
                finish(s1 + 1, NOW, 1, false),
                receipt("attempt_acceptance_receipt_add", s1 + 1, 4, 1),
            ]
        };
        // An ordinary write is held to the ceiling here.
        let before = world_state(m, e);
        assert_eq!(
            m.txn(e, RELAY, &[begin(s1, NOW)]),
            End::Refused(0, m.code("capacity"))
        );
        assert_eq!(world_state(m, e), before);
        ok(m.txn(e, RELAY, &accept(begin_reserved(s1, NOW, ATT))));
        assert_eq!(dump(m, e, "d2_account")[0][0], V::U(s1 + 1));
    });
}

#[test]
fn a_reserved_increment_is_one_and_never_overflows() {
    // The last reservation takes the sequence to u64::MAX and no further;
    // a reservation another attempt holds earns this one nothing.
    for (start, attempt, admitted) in [
        (MAX - 1, ATT, true),
        (MAX, ATT, false),
        (MAX - 1024, 0xC1, false),
    ] {
        with_world(48, |m, _, e, _| {
            claimed(m, e, 1);
            ok(m.txn(
                e,
                OWNER,
                &[
                    ("s5_reservation", vec![acct(), a(id(ATT)), a(enc(&[0]))]),
                    ("s5_sequence", vec![acct(), u(start)]),
                ],
            ));
            let before = world_state(m, e);
            let got = m.txn(e, RELAY, &[begin_reserved(start, NOW, attempt)]);
            if admitted {
                ok(got);
            } else {
                assert_eq!(got, End::Refused(0, m.code("capacity")), "{start}");
                assert_eq!(world_state(m, e), before);
            }
        });
    }
}

#[test]
fn publish_begin_without_an_advance_needs_no_headroom() {
    with_world(48, |m, _, e, _| {
        ok(m.txn(e, OWNER, &[("s5_sequence", vec![acct(), u(MAX)])]));
        let pb = |advance: bool| {
            (
                "publish_begin",
                vec![
                    acct(),
                    u(MAX),
                    a(V::B(advance)),
                    u(1),
                    a(id(VERSION)),
                    a(id(DEVICE)),
                ],
            )
        };
        assert_eq!(ok(m.txn(e, FRONTEND, &[pb(false)])), [vec![V::U(MAX)]]);
        assert_eq!(
            m.txn(e, FRONTEND, &[pb(true)]),
            End::Refused(0, m.code("capacity"))
        );
    });
}

#[test]
fn a_repair_is_held_to_the_receipt_cap() {
    // reserve_write: `receipts < 1024`, as route_health_fail and _reset.
    for (receipts, admitted) in [(1022u16, true), (1023, false)] {
        with_world(64, |m, _, e, _| {
            claimed(m, e, 1);
            ok(m.txn(
                e,
                OWNER,
                &[
                    (
                        "s5_health",
                        vec![
                            acct(),
                            s(ROUTE),
                            a(dest(DEST)),
                            u(1),
                            u(1),
                            u(4),
                            t(NOW - 5000),
                            t(NOW - 4000),
                            u(1),
                        ],
                    ),
                    ("s5_health_receipts", vec![acct(), nids(0..receipts, 0x61)]),
                    (
                        "s5_health_receipt",
                        vec![acct(), a(id(0x62)), s(ROUTE), a(dest(DEST)), u(1), u(1)],
                    ),
                ],
            ));
            let repair = (
                "route_health_repair",
                vec![
                    acct(),
                    s(ROUTE),
                    a(dest(DEST)),
                    a(id(0xCE)),
                    a(digest(0xCE)),
                    u(1),
                    t(NOW),
                ],
            );
            let before = world_state(m, e);
            let got = m.txn(e, RELAY, &[hold(NOW), repair]);
            if admitted {
                ok(got);
            } else {
                assert_eq!(got, End::Refused(1, m.code("capacity")), "{receipts}");
                assert_eq!(world_state(m, e), before);
            }
        });
    }
}

#[test]
fn a_failure_names_one_of_td_mta_s_reasons() {
    // postgres_route_health::Failure's codes: 3, 4, 5, 8.
    for (reason, repair, admitted) in [
        (0u64, None, false),
        (1, None, false),
        (3, None, true),
        (4, Some(1), true),
        (5, Some(1), true),
        (8, None, true),
    ] {
        with_world(48, |m, _, e, _| {
            claimed(m, e, 1);
            let call = (
                "route_health_fail",
                vec![
                    acct(),
                    s(ROUTE),
                    a(dest(DEST)),
                    u(1),
                    a(id(BOOT)),
                    a(id(OPER)),
                    a(id(ATT)),
                    a(digest(1)),
                    u(0),
                    u(reason),
                    t(NOW),
                    t(NOW + 1000),
                    repair.map_or(null(), u),
                ],
            );
            let got = m.txn(e, RELAY, &[hold(NOW), call]);
            if admitted {
                ok(got);
            } else {
                assert_eq!(got, End::Refused(1, m.code("integrity")), "{reason}");
            }
        });
    }
}

#[test]
fn the_attempt_discovery_reads_are_postgres_s() {
    with_world(64, |m, _, e, clock| {
        claimed(m, e, 1);
        // The route's one active attempt, whatever its destination.
        let route = |m: &mut Mta<'_>, e: &Eng<'_>, route: &str| {
            m.query(e, RELAY, "route_active_attempt", &[acct(), s(route)])
        };
        assert_eq!(route(m, e, ROUTE), [vec![id(ATT), V::U(1), dest(DEST)]]);
        // active's `.. route_name=$2 AND destination=$3 AND active`:
        // td-mta compares the row's destination with the binding's.
        let active = |m: &mut Mta<'_>, e: &Eng<'_>, r: &str, d: u8| -> Vec<Vec<V>> {
            route(m, e, r)
                .into_iter()
                .filter(|row| row.get(2) == Some(&dest(d)))
                .map(|row| row[..2].to_vec())
                .collect()
        };
        assert_eq!(active(m, e, ROUTE, DEST), [vec![id(ATT), V::U(1)]]);
        assert!(active(m, e, ROUTE, 0xD1).is_empty());
        assert!(active(m, e, "r2", DEST).is_empty());
        // Three more active attempts: one of a current owner (r3's,
        // generation 1 as seeded), one whose owner moved on (r4's at 2),
        // one with no owner row (r5); and an inactive one of no owner.
        let att = |n: u8, route: &str, active: bool| {
            (
                "s5_attempt",
                vec![
                    acct(),
                    a(id(n)),
                    a(id(SUB)),
                    s(route),
                    u(1),
                    t(NOW),
                    a(enc(&[0])),
                    a(V::B(active)),
                ],
            )
        };
        let owner = |route: &str, generation: u64| {
            (
                "seed_owner",
                vec![
                    acct(),
                    s(route),
                    a(dest(DEST)),
                    u(generation),
                    a(id(BOOT)),
                    a(id(OPER)),
                    t(NOW - 10),
                    t(NOW + 30_000),
                ],
            )
        };
        ok(m.txn(
            e,
            OWNER,
            &[
                owner("r3", 1),
                owner("r4", 2),
                att(0xC3, "r3", true),
                att(0xC4, "r4", true),
                att(0xC5, "r5", true),
                att(0xC6, "r6", false),
            ],
        ));
        // scan's route-level check, `.. route_name=$2 AND active` with
        // no destination: an attempt left active under a destination
        // the route has since changed (C3's is DEST) keeps it busy,
        // though recovery's active sees nothing under the new one.
        let busy = |m: &mut Mta<'_>, e: &Eng<'_>, r: &str| !route(m, e, r).is_empty();
        assert!(busy(m, e, "r3"));
        assert!(active(m, e, "r3", 0xD1).is_empty());
        assert_eq!(active(m, e, "r3", DEST), [vec![id(0xC3), V::U(1)]]);
        assert!(!busy(m, e, "r6"));
        // reclaim_abandoned's `a.active AND NOT EXISTS(current owner)`.
        let abandoned = |m: &mut Mta<'_>, e: &Eng<'_>| -> Vec<V> {
            m.all(e, RELAY, "abandoned_attempts", &[acct(), s("")])
                .into_iter()
                .map(|r| r[0].clone())
                .collect()
        };
        assert_eq!(abandoned(m, e), [id(0xC4), id(0xC5)]);
        // 4a's route_reclaim past the lease clears every fence (a lease
        // at the clock included): ATT and r3's are then abandoned too,
        // in route order (active_route_attempt's).
        clock.advance_ms(30_000);
        m.expires_ms = (NOW + 30_000) as u64 + 3_600_000;
        ok(m.txn(e, RELAY, &[("route_reclaim", vec![acct()])]));
        assert_eq!(abandoned(m, e), [id(0xC3), id(0xC4), id(0xC5), id(ATT)]);
        assert_eq!(
            m.query(e, RELAY, "route_owner", &[acct(), s(ROUTE)])[0][1..3],
            [V::N, V::N]
        );
    });
}

#[test]
fn route_receipt_operations_carry_each_receipt_s_route_and_revision() {
    with_world(48, |m, _, e, _| {
        ok(m.txn(
            e,
            OWNER,
            &[
                (
                    "s5_repair_receipt",
                    vec![acct(), a(id(1)), s(ROUTE), a(dest(DEST)), u(3)],
                ),
                (
                    "s5_health_receipt",
                    vec![acct(), a(id(2)), s("r2"), a(dest(0xD1)), u(1), u(5)],
                ),
            ],
        ));
        assert_eq!(
            m.query(e, RELAY, "route_receipt_operations", &[acct()]),
            [
                vec![id(1), txt(ROUTE), dest(DEST), V::U(2), V::U(3)],
                vec![id(2), txt("r2"), dest(0xD1), V::U(1), V::U(5)],
            ]
        );
    });
}
