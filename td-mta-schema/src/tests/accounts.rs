//! The statements that install a store and add accounts, devices,
//! configuration versions, materials and selections, run in td-db's
//! executor. Each test drives a statement as td-mta does (a snapshot
//! read, td-mta's decision over it, one guarded Txn, a re-read after
//! `stale`) and holds the outcome and every row it leaves to a model,
//! at boundary inputs.

use super::exec::*;
use super::statements::{a, bytes, null, ok, s, t, u, FRONTEND, OWNER, SEED};
use td_db_server::exec::Upload;

/// Seeding and inspection statements of these tests, beside `SEED`.
const SEED3: &str = "
command s3_unbarrier() for owner {
    delete from runtime_barrier where singleton = true;
}
command s3_devices(account bytes(16), revoked time?, ids [bytes(16); 320])
        for owner {
    for x in $ids {
        insert devices (account, id, salt, verifier, label, created_at,
                revoked_at)
            values ($account, x,
                x'1111111111111111111111111111111111111111111111111111111111111111',
                x'2222222222222222222222222222222222222222222222222222222222222222',
                'old', 1, $revoked);
    }
}
query d3_devices(account bytes(16)) for owner {
    select id, salt, verifier, label, created_at, revoked_at
    from devices where account = $account order by key limit 1024
}
query d3_account(account bytes(16)) for owner {
    select id, sequence, floor from accounts where id = $account
}
query d3_identity() for owner {
    select singleton, epoch from store_identity where singleton = true
}
query d3_barrier() for owner {
    select singleton, blocked from runtime_barrier where singleton = true
}
query d3_log_state() for owner {
    select singleton, next_id, window_ms, used, suppressed, evicted
    from application_log_state where singleton = true
}
query d3_expiry() for owner {
    select singleton, published_at from queue_expiry_progress
    where singleton = true
}
query d3_versions() for owner {
    select id, length, checksum, content from config_versions
    order by key limit 64
}
query d3_selections() for owner {
    select id, generation, stored_at, selected_at from config_versions
    order by key limit 256
}
query d3_materials() for owner {
    select id, kind, length, checksum, content from config_materials
    order by key limit 64
}
command s3_blobs(account bytes(16), length u64, changed u64, body blob,
                 ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert blobs (account, id, length, digest, created_at, changed, body)
            values ($account, x, $length,
                x'6666666666666666666666666666666666666666666666666666666666666666',
                7, $changed, $body);
    }
}
command s3_leases(account bytes(16), ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert leases (account, blob_id, device_id, expires_at, uses, changed)
            values ($account, x, x'77777777777777777777777777777777', 9, 1, 3);
    }
}
command s3_submissions(account bytes(16), blob bytes(16)?,
                       ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert submissions (account, id, email_id, thread_id, identity_id,
                transmitted_blob_id, reverse_path, send_at, expires_at,
                recipient_count, notification, changed)
            values ($account, x, x, x, x, coalesce($blob, x), 'me@example.org',
                0, 1, 1, 0, 4);
    }
}
command s3_mailboxes(account bytes(16), role text(64)?, ids [bytes(16); 256])
        for owner {
    for x in $ids {
        insert mailboxes (account, id, name, parent_id, role, sort_order,
                subscribed, changed)
            values ($account, x, 'box', null, $role, 0, true, 1);
    }
}
";

/// The test schema: td-mta's, the shared seeding statements and these.
fn source() -> String {
    format!("{}{SEED}{SEED3}", crate::SCHEMA)
}

/// Run `f` over a fresh store of `mib` MiB, installed with `EPOCH`.
fn with_install(
    mib: u64,
    f: impl FnOnce(&mut Mta<'_>, &SDb<'_>, &mut Eng<'_>, &td_db::sim::SimClock),
) {
    let src = source();
    let sch = schema(&src);
    let p = plans(&sch);
    with_store(mib, |db, e, clock| {
        let cat = bootstrap(e, &sch);
        let mut m = Mta::new(&sch, &p, &cat);
        ok(m.txn(e, OWNER, &[("store_install", vec![a(id(EPOCH))])]));
        f(&mut m, db, e, clock);
    });
}

const EPOCH: u8 = 0xE0;
const ROLES: &[&str] = &[
    "frontend", "receive", "relay", "acme", "upkeep", "owner", "copy",
];

/// The roles that hold `statement`, which the server's grant check
/// admits.
fn holders(m: &Mta<'_>, statement: &str) -> Vec<&'static str> {
    let st = m.s.statements()[usize::from(m.st(statement))];
    ROLES
        .iter()
        .copied()
        .filter(|r| st.roles & (1 << m.s.role(r).unwrap()) != 0)
        .collect()
}

/// One transaction of `calls`, each blob argument an upload of `body`.
fn with_body(
    m: &mut Mta<'_>,
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    body: &[u8],
    calls: impl FnOnce(V) -> Vec<(&'static str, Vec<A>)>,
) -> End {
    let tk = upload(db, body);
    let up = [Upload {
        add: tk.add(),
        trigrams: None,
    }];
    let calls = calls(blob(body));
    m.txn_op(e, OWNER, [0; 16], &calls, &up)
}

/// A body's blob value: its SHA-256, the id td-db stores it under.
fn blob(body: &[u8]) -> V {
    V::Blob(td_db::checksum::sha256(body))
}

/// A 16-byte id whose last two bytes are `n` after `tag`: consecutive
/// numbers are each other's successors.
fn nid(tag: u8, n: u16) -> V {
    let mut v = vec![tag; 16];
    v[14..].copy_from_slice(&n.to_be_bytes());
    V::By(v)
}

fn arr(vs: &[V]) -> A {
    A::Arr(vs.to_vec())
}

fn refused(m: &Mta<'_>, code: &str) -> End {
    End::Refused(0, m.code(code))
}

// ---- the install --------------------------------------------------------------

#[test]
fn an_install_writes_the_first_rows() {
    with_install(32, |m, _, e, _| {
        let rows = |m: &mut Mta<'_>, e: &Eng<'_>| {
            [
                "d3_identity",
                "selection_state",
                "d3_barrier",
                "d3_log_state",
                "d3_expiry",
            ]
            .iter()
            .map(|d| m.query(e, OWNER, d, &[]))
            .collect::<Vec<_>>()
        };
        // The epoch, no selection, the barrier down and an empty log.
        let want = vec![
            vec![vec![V::B(true), id(EPOCH)]],
            vec![vec![V::U(0), V::N]],
            vec![vec![V::B(true), V::B(false)]],
            vec![vec![
                V::B(true),
                V::U(1),
                V::T(0),
                V::U(0),
                V::U(0),
                V::U(0),
            ]],
            vec![vec![V::B(true), V::N]],
        ];
        assert_eq!(rows(m, e), want);
        // Every login reads the epoch.
        for role in ROLES {
            assert_eq!(m.query(e, role, "store_epoch", &[]), [vec![id(EPOCH)]]);
        }
        assert_eq!(holders(m, "store_epoch"), ROLES);
        // A second install is Exists, nothing written.
        assert_eq!(
            m.txn(e, OWNER, &[("store_install", vec![a(id(0xE1))])]),
            refused(m, "conflict")
        );
        assert_eq!(rows(m, e), want);
        assert_eq!(holders(m, "store_install"), ["owner"]);
    });
}

// ---- accounts --------------------------------------------------------------------

/// An account's rows as account_create writes them: the account, its
/// usage, mailboxes and changes.
fn account_rows(m: &mut Mta<'_>, e: &Eng<'_>, account: u8) -> Vec<Vec<Vec<V>>> {
    let acct = [a(id(account))];
    vec![
        m.query(e, OWNER, "d3_account", &acct),
        m.query(e, OWNER, "account_usage", &acct),
        m.query(e, OWNER, "mailbox_list", &[acct[0].clone(), a(id(0))]),
        m.query(e, OWNER, "dump_changes", &acct),
    ]
}

/// account_create's call with format::row::INITIAL_INBOX's values.
fn create_account(account: u8, inbox: u8) -> (&'static str, Vec<A>) {
    create_at(account, inbox, EPOCH)
}
fn create_at(account: u8, inbox: u8, epoch: u8) -> (&'static str, Vec<A>) {
    (
        "account_create",
        vec![
            a(id(account)),
            a(id(inbox)),
            s("Inbox"),
            null(),
            s("inbox"),
            u(0),
            a(V::B(true)),
            a(id(epoch)),
        ],
    )
}

#[test]
fn an_account_is_created_only_in_the_store_it_was_prepared_for() {
    let src = source();
    let sch = schema(&src);
    let p = plans(&sch);
    with_store(32, |_, e, _| {
        let cat = bootstrap(e, &sch);
        let mut m = Mta::new(&sch, &p, &cat);
        let before = account_rows(&mut m, e, 1);
        assert!(before.iter().all(Vec::is_empty));
        let create = || [create_account(1, 0x11)];
        assert_eq!(m.txn(e, OWNER, &create()), refused(&m, "epoch"));
        assert_eq!(account_rows(&mut m, e, 1), before);
        ok(m.txn(e, OWNER, &[("store_install", vec![a(id(EPOCH))])]));
        // A late refusal, after the account has been written. No prefix
        // of this transaction may survive.
        assert_eq!(
            m.txn(
                e,
                OWNER,
                &[create_account(1, 0x11), create_account(1, 0x12)]
            ),
            End::Refused(1, m.code("stale"))
        );
        assert_eq!(account_rows(&mut m, e, 1), before);
        assert_eq!(
            m.txn(e, OWNER, &[create_at(1, 0x11, EPOCH + 1)]),
            refused(&m, "epoch")
        );
        assert_eq!(account_rows(&mut m, e, 1), before);
        ok(m.txn(e, OWNER, &[("maintenance_enter", vec![a(id(EPOCH))])]));
        assert_eq!(m.txn(e, OWNER, &create()), refused(&m, "barrier"));
        assert_eq!(account_rows(&mut m, e, 1), before);
        ok(m.txn(e, OWNER, &[("s3_unbarrier", vec![])]));
        assert_eq!(m.txn(e, OWNER, &create()), refused(&m, "integrity"));
        assert_eq!(account_rows(&mut m, e, 1), before);
    });
}

#[test]
fn a_new_account_has_an_inbox_and_accepts_changes() {
    with_install(32, |m, db, e, _| {
        ok(m.txn(e, OWNER, &[create_account(1, 0x11)]));
        let rows = account_rows(m, e, 1);
        let inbox = vec![
            id(0x11),
            txt("Inbox"),
            V::N,
            txt("inbox"),
            V::U(0),
            V::B(true),
            V::U(1),
        ];
        let created = vec![V::U(1), V::U(1), V::U(1), V::U(1), id(0x11)];
        assert_eq!(
            rows,
            [
                vec![vec![id(1), V::U(1), V::U(0)]],
                vec![vec![V::U(0); 5]],
                vec![inbox],
                vec![created],
            ]
        );
        // The same account again writes nothing.
        for inbox in [0x11, 0x12] {
            assert_eq!(
                m.txn(e, OWNER, &[create_account(1, inbox)]),
                refused(m, "stale")
            );
            assert_eq!(account_rows(m, e, 1), rows);
        }
        // A device and a selection are what a first change needs.
        ok(m.txn(e, OWNER, &[new_device(1, 0x21)]));
        let v = id(0x70);
        ok(with_body(m, db, e, b"sources", |content| {
            vec![(
                "config_version_add",
                vec![
                    a(v.clone()),
                    u(7),
                    a(bytes(0xC1, 32)),
                    a(content),
                    a(id(EPOCH)),
                ],
            )]
        }));
        ok(m.txn(e, OWNER, &[publish_call(0, 0x70, 0xC1)]));
        let begin = vec![a(id(1)), u(1), u(1), a(v), a(id(0x21)), a(id(EPOCH))];
        assert_eq!(
            ok(m.txn(e, FRONTEND, &[("publish_begin", begin)])),
            [vec![V::U(2)]]
        );
        assert_eq!(holders(m, "account_create"), ["owner"]);
    });
}

#[test]
fn a_new_account_gets_one_folder_for_a_role() {
    with_install(32, |m, _, e, _| {
        let folder = |ordinal: u64, mailbox: u8, name: &str, role: &str| {
            let own = [a(id(1)), u(ordinal), a(id(mailbox)), s(name), s(role)];
            ("account_folder", own.to_vec())
        };
        let new = || create_account(1, 0x11);
        let trash = || folder(2, 0x12, "Trash", "trash");
        let before = account_rows(m, e, 1);
        // What is refused leaves no account either.
        for (last, code) in [
            (folder(1, 0x13, "Sent", "sent"), "integrity"),
            (folder(4, 0x13, "Sent", "sent"), "integrity"),
            (folder(3, 0x12, "Sent", "sent"), "capacity"),
            (folder(3, 0x13, "Bin", "trash"), "conflict"),
            (folder(3, 0x13, "Post", "inbox"), "conflict"),
        ] {
            let end = m.txn(e, OWNER, &[new(), trash(), last]);
            assert_eq!(end, End::Refused(2, m.code(code)), "{code}");
            assert_eq!(account_rows(m, e, 1), before, "{code}");
        }
        // Nor is there a fifth beside the Inbox.
        let more: Vec<_> = (3..=6)
            .map(|n: u8| folder(n.into(), 0x10 + n, &format!("F{n}"), &format!("f{n}")))
            .collect();
        let end = m.txn(e, OWNER, &[vec![new(), trash()], more].concat());
        assert_eq!(end, End::Refused(5, m.code("integrity")));
        assert_eq!(account_rows(m, e, 1), before);
        ok(m.txn(e, OWNER, &[new(), trash(), folder(3, 0x13, "Sent", "sent")]));
        let of = |n: u8, name: &str, role: &str| {
            let flat = [V::N, txt(role), V::U(0), V::B(true), V::U(1)];
            [vec![id(n), txt(name)], flat.to_vec()].concat()
        };
        let rows = account_rows(m, e, 1);
        assert_eq!(
            rows[2],
            [
                of(0x11, "Inbox", "inbox"),
                of(0x12, "Trash", "trash"),
                of(0x13, "Sent", "sent"),
            ]
        );
        let made = |ordinal, n| vec![V::U(1), V::U(ordinal), V::U(1), V::U(1), id(n)];
        assert_eq!(rows[3], [made(1, 0x11), made(2, 0x12), made(3, 0x13)]);
        // An account that anything changed since is no new one.
        ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(3)), u(9)])]));
        let mut late = folder(2, 0x32, "Trash", "trash");
        late.1[0] = a(id(3));
        assert_eq!(m.txn(e, OWNER, &[late]), refused(m, "stale"));
        assert_eq!(holders(m, "account_folder"), ["owner"]);
    });
}

// ---- devices ---------------------------------------------------------------------

/// How long a revoked device stays listed.
const RETENTION: i64 = 30 * 24 * 3_600_000;

/// A device id: `n` after the tag 0x40.
fn did(n: u16) -> V {
    nid(0x40, n)
}

/// device_create's call for the device `n`.
fn creation(account: u8, n: u16) -> (&'static str, Vec<A>) {
    (
        "device_create",
        vec![
            a(id(account)),
            a(did(n)),
            a(bytes(0xA1, 32)),
            a(bytes(0xA2, 32)),
            s("laptop"),
            t(NOW + 1),
            a(id(EPOCH)),
        ],
    )
}

/// device_create's call for a device id from `id(n)`.
fn new_device(account: u8, n: u8) -> (&'static str, Vec<A>) {
    let (name, mut args) = creation(account, 0);
    args[1] = a(id(n));
    (name, args)
}

fn revocation(account: u8, n: u16) -> (&'static str, Vec<A>) {
    (
        "device_revoke",
        vec![a(id(account)), a(did(n)), a(id(EPOCH))],
    )
}

/// The row that `creation` leaves.
fn created_row(n: u16) -> Vec<V> {
    vec![
        did(n),
        bytes(0xA1, 32),
        bytes(0xA2, 32),
        txt("laptop"),
        V::T(NOW + 1),
        V::N,
    ]
}

fn devices(m: &mut Mta<'_>, e: &Eng<'_>, account: u8) -> Vec<Vec<V>> {
    m.query(e, OWNER, "d3_devices", &[a(id(account))])
}

/// Seed devices `from..from + n` of `account`, revoked at `revoked`.
fn seed_devices(m: &mut Mta<'_>, e: &mut Eng<'_>, account: u8, from: u16, n: u16, revoked: A) {
    let ids: Vec<V> = (from..from + n).map(did).collect();
    for chunk in ids.chunks(320) {
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s3_devices",
                vec![a(id(account)), revoked.clone(), arr(chunk)],
            )],
        ));
    }
}

/// Move the store clock 30 days and 5 s past [`NOW`], and the Txns'
/// expiry with it: the retention boundary is then `NOW + 5_000`.
fn thirty_days_on(m: &mut Mta<'_>, clock: &td_db::sim::SimClock) -> i64 {
    let ms = RETENTION + 5_000;
    clock.advance_ms(ms as u64);
    m.expires_ms = (NOW + ms) as u64 + 3_600_000;
    NOW + ms
}

#[test]
fn revoked_devices_never_consume_active_slots() {
    with_install(64, |m, _, e, clock| {
        ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(1)), u(1)])]));
        for n in 1..=512 {
            ok(m.txn(e, OWNER, &[creation(1, n)]));
            ok(m.txn(e, OWNER, &[revocation(1, n)]));
        }
        seed_devices(m, e, 1, 1000, 255, null());
        clock.advance_ms(RETENTION as u64);
        m.expires_ms = (NOW + RETENTION) as u64 + 3_600_000;
        ok(m.txn(e, OWNER, &[creation(1, 513)]));
        assert_eq!(devices(m, e, 1).len(), 768);
        clock.advance_ms(1);
        assert_eq!(m.txn(e, OWNER, &[creation(1, 514)]), refused(m, "quota"));
        assert_eq!(devices(m, e, 1).len(), 768);
        // Free one active slot per cycle and drain the backlog.
        for i in 0..8 {
            ok(m.txn(e, OWNER, &[revocation(1, 513 + i)]));
            ok(m.txn(e, OWNER, &[creation(1, 514 + i)]));
            let rows = devices(m, e, 1);
            assert_eq!(rows.len(), 768 - 63 * usize::from(i + 1));
            assert_eq!(rows.iter().filter(|r| r[5] == V::N).count(), 256);
        }
        let now = V::T(NOW + RETENTION + 1);
        let rows = devices(m, e, 1);
        assert_eq!(rows.iter().filter(|r| r[5] == now).count(), 8);
    });
}

#[test]
fn device_creation_counts_only_active_devices() {
    with_install(48, |m, _, e, clock| {
        let now = thirty_days_on(m, clock);
        let boundary = now - RETENTION;
        for acct in 1..=6 {
            ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(acct)), u(1)])]));
        }
        ok(m.txn(e, OWNER, &[creation(1, 1)]));
        assert_eq!(devices(m, e, 1), [created_row(1)]);
        // An id in use and an account that is missing write nothing.
        assert_eq!(m.txn(e, OWNER, &[creation(1, 1)]), refused(m, "stale"));
        assert_eq!(m.txn(e, OWNER, &[creation(9, 1)]), refused(m, "missing"));
        assert_eq!(devices(m, e, 1), [created_row(1)]);
        ok(m.txn(e, OWNER, &[creation(1, 2)]));
        assert_eq!(devices(m, e, 1), [created_row(1), created_row(2)]);
        // One revoked a millisecond before the boundary goes, one at it
        // stays.
        seed_devices(m, e, 2, 100, 1, t(boundary - 1));
        seed_devices(m, e, 2, 101, 1, t(boundary));
        ok(m.txn(e, OWNER, &[creation(2, 1)]));
        let left: Vec<V> = devices(m, e, 2).iter().map(|r| r[0].clone()).collect();
        assert_eq!(left, [did(1), did(101)]);
        // 255 active take one more; 256 refuse.
        seed_devices(m, e, 3, 100, 255, null());
        ok(m.txn(e, OWNER, &[creation(3, 1)]));
        assert_eq!(m.txn(e, OWNER, &[creation(3, 2)]), refused(m, "quota"));
        // Hundreds of retained revocations ahead of the active rows
        // neither consume slots nor hide active devices from the count.
        seed_devices(m, e, 4, 100, 600, t(boundary));
        seed_devices(m, e, 4, 800, 255, null());
        ok(m.txn(e, OWNER, &[creation(4, 1)]));
        assert_eq!(m.txn(e, OWNER, &[creation(4, 2)]), refused(m, "quota"));
        assert_eq!(devices(m, e, 4).len(), 856);
        // 66 expired rows, seeded in reverse age order and with a tie:
        // the oldest and 63 of the others go.
        seed_devices(m, e, 5, 100, 65, t(boundary - 1));
        seed_devices(m, e, 5, 200, 1, t(boundary - 2));
        ok(m.txn(e, OWNER, &[creation(5, 1)]));
        let left: Vec<V> = devices(m, e, 5).iter().map(|r| r[0].clone()).collect();
        assert_eq!(left, [did(1), did(163), did(164)]);
        // Quota refuses before retiring any expired rows.
        seed_devices(m, e, 6, 100, 256, null());
        seed_devices(m, e, 6, 600, 1, t(boundary - 1));
        assert_eq!(m.txn(e, OWNER, &[creation(6, 1)]), refused(m, "quota"));
        let rows = devices(m, e, 6);
        assert_eq!(rows.len(), 257);
        assert!(rows.iter().any(|r| r[0] == did(600)));
        assert_eq!(holders(m, "device_create"), ["owner"]);
    });
}

#[test]
fn a_revoked_device_changes_nothing_from_that_commit_on() {
    with_install(32, |m, db, e, clock| {
        let now = thirty_days_on(m, clock);
        ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(1)), u(1)])]));
        for n in 1..=3 {
            ok(m.txn(e, OWNER, &[creation(1, n)]));
        }
        ok(m.txn(e, OWNER, &[revocation(1, 1)]));
        let mut want = vec![created_row(1), created_row(2), created_row(3)];
        want[0][5] = V::T(now);
        assert_eq!(devices(m, e, 1), want);
        // Again, a device that is missing and an account that is missing.
        for (call, code) in [
            (revocation(1, 1), "stale"),
            (revocation(1, 9), "stale"),
            (revocation(9, 3), "missing"),
        ] {
            assert_eq!(m.txn(e, OWNER, &[call]), refused(m, code));
            assert_eq!(devices(m, e, 1), want);
        }
        let v = id(0x70);
        ok(with_body(m, db, e, b"sources", |content| {
            vec![(
                "config_version_add",
                vec![
                    a(v.clone()),
                    u(7),
                    a(bytes(0xC1, 32)),
                    a(content),
                    a(id(EPOCH)),
                ],
            )]
        }));
        ok(m.txn(e, OWNER, &[publish_call(0, 0x70, 0xC1)]));
        let begin = || {
            (
                "publish_begin",
                vec![a(id(1)), u(1), u(1), a(v.clone()), a(did(3)), a(id(EPOCH))],
            )
        };
        assert_eq!(ok(m.txn(e, FRONTEND, &[begin()])), [vec![V::U(2)]]);
        ok(m.txn(e, OWNER, &[revocation(1, 3)]));
        assert_eq!(
            m.txn(e, FRONTEND, &[begin()]),
            refused(m, "unauthenticated")
        );
        for st in ["device_revoke", "device_list"] {
            assert_eq!(holders(m, st), ["owner"], "{st}");
        }
    });
}

#[test]
fn device_writes_require_the_observed_mail_epoch() {
    with_install(32, |m, _, e, _| {
        ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(1)), u(1)])]));
        let other = |(name, mut args): (&'static str, Vec<A>)| {
            *args.last_mut().unwrap() = a(id(EPOCH ^ 1));
            (name, args)
        };
        assert_eq!(
            m.txn(e, OWNER, &[other(creation(1, 1))]),
            refused(m, "epoch")
        );
        assert!(devices(m, e, 1).is_empty());
        ok(m.txn(e, OWNER, &[creation(1, 1)]));
        assert_eq!(
            m.txn(e, OWNER, &[other(revocation(1, 1))]),
            refused(m, "epoch")
        );
        assert_eq!(devices(m, e, 1), [created_row(1)]);
    });
}

#[test]
fn the_device_list_pages_over_retained_revocations() {
    with_install(48, |m, _, e, _| {
        ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(1)), u(1)])]));
        seed_devices(m, e, 1, 1000, 200, null());
        seed_devices(m, e, 1, 10, 600, t(NOW - 1));
        let want: Vec<_> = devices(m, e, 1)
            .iter()
            .map(|r| vec![r[0].clone(), r[3].clone(), r[4].clone(), r[5].clone()])
            .collect();
        let mut got = vec![];
        let mut first = id(0);
        for n in [257, 257, 257, 32] {
            let page = m.all(e, OWNER, "device_list", &[a(id(1)), a(first.clone())]);
            assert_eq!(page.len(), n);
            if n > 256 {
                first = page[256][0].clone();
            }
            got.extend(page.into_iter().take(256));
        }
        assert_eq!(got, want);
        assert!(m
            .all(e, OWNER, "device_list", &[a(id(2)), a(id(0))])
            .is_empty());
    });
}

// ---- configuration versions and materials -----------------------------------------

/// Each kind's most bytes, as the table's checks bound them.
const KINDS: &[(u64, usize)] = &[
    (1, 1026),
    (2, 65536),
    (3, 16384),
    (4, 131072),
    (5, 16384),
    (6, 16384),
];

#[test]
fn material_publication_rechecks_the_local_epoch() {
    let src = source();
    let sch = schema(&src);
    let p = plans(&sch);
    with_store(32, |db, e, _| {
        let cat = bootstrap(e, &sch);
        let mut m = Mta::new(&sch, &p, &cat);
        let body = b"x";
        let publish = |m: &mut Mta<'_>, e: &mut Eng<'_>, epoch| {
            with_body(m, db, e, body, |content| {
                vec![(
                    "material_add",
                    vec![
                        a(id(1)),
                        u(5),
                        u(1),
                        a(bytes(2, 32)),
                        a(content),
                        a(id(epoch)),
                    ],
                )]
            })
        };
        assert_eq!(publish(&mut m, e, EPOCH), refused(&m, "epoch"));
        ok(m.txn(e, OWNER, &[("store_install", vec![a(id(EPOCH))])]));
        assert_eq!(publish(&mut m, e, EPOCH + 1), refused(&m, "epoch"));
        assert!(m.query(e, OWNER, "material", &[a(id(1))]).is_empty());
        ok(m.txn(e, OWNER, &[("maintenance_enter", vec![a(id(EPOCH))])]));
        ok(publish(&mut m, e, EPOCH));
        assert_eq!(
            m.query(e, OWNER, "material", &[a(id(1))]),
            [vec![V::U(5), V::U(1), bytes(2, 32), blob(body)]]
        );
    });
}

#[test]
fn source_publication_rechecks_the_local_epoch() {
    let src = source();
    let sch = schema(&src);
    let p = plans(&sch);
    with_store(32, |db, e, _| {
        let cat = bootstrap(e, &sch);
        let mut m = Mta::new(&sch, &p, &cat);
        let body = b"x";
        let publish = |m: &mut Mta<'_>, e: &mut Eng<'_>, epoch| {
            with_body(m, db, e, body, |content| {
                vec![(
                    "config_version_add",
                    vec![a(id(1)), u(1), a(bytes(2, 32)), a(content), a(id(epoch))],
                )]
            })
        };
        assert_eq!(publish(&mut m, e, EPOCH), refused(&m, "epoch"));
        ok(m.txn(e, OWNER, &[("store_install", vec![a(id(EPOCH))])]));
        assert_eq!(publish(&mut m, e, EPOCH + 1), refused(&m, "epoch"));
        assert!(m.query(e, OWNER, "config_version", &[a(id(1))]).is_empty());
        ok(m.txn(e, OWNER, &[("maintenance_enter", vec![a(id(EPOCH))])]));
        ok(publish(&mut m, e, EPOCH));
        assert_eq!(
            m.query(e, OWNER, "config_version", &[a(id(1))]),
            [vec![V::U(1), bytes(2, 32), blob(body)]]
        );
    });
}

#[test]
fn versions_and_materials_are_stored_within_their_bounds() {
    with_install(48, |m, db, e, _| {
        let add_version = |m: &mut Mta<'_>, e: &mut Eng<'_>, n: u8, body: &[u8], length: u64| {
            with_body(m, db, e, body, |content| {
                vec![(
                    "config_version_add",
                    vec![
                        a(id(n)),
                        u(length),
                        a(bytes(n, 32)),
                        a(content),
                        a(id(EPOCH)),
                    ],
                )]
            })
        };
        // A version, read back with its content's blob; its id again is
        // stale (td-mta's re-read answers Ok or Conflict).
        let small = b"[server]\n".as_slice();
        ok(add_version(m, e, 1, small, small.len() as u64));
        let read = m.query(e, FRONTEND, "config_version", &[a(id(1))]);
        assert_eq!(read, [vec![V::U(9), bytes(1, 32), blob(small)]]);
        assert_eq!(add_version(m, e, 1, b"other", 5), refused(m, "stale"));
        assert_eq!(m.query(e, OWNER, "d3_versions", &[]).len(), 1);
        // The length check's ends: 1 and 2,098,176 stored, 0 and one
        // past refused.
        let most = vec![b'x'; 2_098_176];
        ok(add_version(m, e, 2, &most, 2_098_176));
        ok(add_version(m, e, 3, b"y", 1));
        let past = vec![b'z'; 2_098_177];
        assert_eq!(add_version(m, e, 4, &past, 2_098_177), End::Refused(0, 0));
        assert_eq!(add_version(m, e, 5, b"w", 0), End::Refused(0, 0));
        let ids: Vec<V> = m
            .query(e, OWNER, "d3_versions", &[])
            .iter()
            .map(|r| r[0].clone())
            .collect();
        assert_eq!(ids, [id(1), id(2), id(3)]);
        for role in ["frontend", "receive", "relay", "owner"] {
            assert_eq!(m.query(e, role, "config_version", &[a(id(2))]).len(), 1);
        }
        assert_eq!(
            holders(m, "config_version"),
            ["frontend", "receive", "relay", "owner"]
        );
        assert_eq!(holders(m, "config_version_add"), ["owner"]);

        // Materials: each kind at its most and one past; an empty
        // signature, and an empty material of every other kind;
        // kinds 0 and 7; a used id.
        let add = |m: &mut Mta<'_>, e: &mut Eng<'_>, n: u8, kind: u64, body: &[u8]| {
            with_body(m, db, e, body, |content| {
                vec![(
                    "material_add",
                    vec![
                        a(id(n)),
                        u(kind),
                        u(body.len() as u64),
                        a(bytes(n, 32)),
                        a(content),
                        a(id(EPOCH)),
                    ],
                )]
            })
        };
        let mut want = vec![];
        let mut n = 0x10;
        for &(kind, most) in KINDS {
            let body = vec![kind as u8; most];
            ok(add(m, e, n, kind, &body));
            want.push(vec![
                id(n),
                V::U(kind),
                V::U(most as u64),
                bytes(n, 32),
                blob(&body),
            ]);
            let over = vec![kind as u8; most + 1];
            assert_eq!(add(m, e, n + 1, kind, &over), End::Refused(0, 0), "{kind}");
            let empty = add(m, e, n + 2, kind, b"");
            if kind >= 5 {
                ok(empty);
                want.push(vec![
                    id(n + 2),
                    V::U(kind),
                    V::U(0),
                    bytes(n + 2, 32),
                    blob(b""),
                ]);
            } else {
                assert_eq!(empty, End::Refused(0, 0), "{kind}");
            }
            n += 0x10;
        }
        for kind in [0, 7] {
            assert_eq!(add(m, e, 0x90, kind, b"k"), End::Refused(0, 0));
        }
        assert_eq!(add(m, e, 0x10, 1, b"again"), End::Refused(0, 0));
        assert_eq!(m.query(e, OWNER, "d3_materials", &[]), want);
        assert_eq!(
            m.query(e, OWNER, "material", &[a(id(0x20))]),
            [want[1][1..].to_vec()]
        );
        assert!(m.query(e, OWNER, "material", &[a(id(0x21))]).is_empty());
        for st in ["material", "material_add"] {
            assert_eq!(holders(m, st), ["owner"], "{st}");
        }
    });
}

// ---- selections ------------------------------------------------------------------

fn publish_call(expected: u64, version: u8, source: u8) -> (&'static str, Vec<A>) {
    (
        "selection_publish",
        vec![
            u(expected),
            a(id(version)),
            a(bytes(source, 32)),
            a(id(EPOCH)),
        ],
    )
}

#[test]
fn the_last_32_configurations_stay() {
    with_install(32, |m, db, e, _| {
        let add = |m: &mut Mta<'_>, e: &mut Eng<'_>, v: u8| {
            ok(with_body(m, db, e, &[v], |content| {
                vec![(
                    "config_version_add",
                    vec![a(id(v)), u(1), a(bytes(v, 32)), a(content), a(id(EPOCH))],
                )]
            }))
        };
        let kept = |m: &mut Mta<'_>, e: &Eng<'_>| -> Vec<V> {
            let rows = m.query(e, OWNER, "d3_versions", &[]);
            rows.iter().map(|row| row[0].clone()).collect()
        };
        for n in 1..=32 {
            add(m, e, n);
            ok(m.txn(e, OWNER, &[publish_call(u64::from(n) - 1, n, n)]));
        }
        assert_eq!(kept(m, e), (1..=32).map(id).collect::<Vec<_>>());
        // Of two commands at once one is faster. What the other stored stays
        // until it is as old as the rest.
        add(m, e, 0x80);
        add(m, e, 0x81);
        ok(m.txn(e, OWNER, &[publish_call(32, 0x80, 0x80)]));
        let late = m.txn(e, OWNER, &[publish_call(32, 0x81, 0x81)]);
        assert_eq!(late, refused(m, "stale"));
        let left = (2..=32).chain([0x80, 0x81]);
        assert_eq!(kept(m, e), left.map(id).collect::<Vec<_>>());
        // One that is selected again is the last one again.
        ok(m.txn(e, OWNER, &[publish_call(33, 2, 2)]));
        for n in 34..=65u8 {
            add(m, e, n);
            ok(m.txn(e, OWNER, &[publish_call(n.into(), n, n)]));
            let known = kept(m, e);
            assert_eq!(known.contains(&id(2)), n < 65, "{n}");
            assert_eq!(known.contains(&id(0x81)), n < 64, "{n}");
        }
        assert_eq!(kept(m, e), (34..=65).map(id).collect::<Vec<_>>());
    });
}

/// What a command stored and never selected is told from what was in use, and
/// takes no place of it.
#[test]
fn a_configuration_that_was_never_selected_is_told_apart() {
    with_install(48, |m, db, e, clock| {
        let add = |m: &mut Mta<'_>, e: &mut Eng<'_>, v: u8| {
            ok(with_body(m, db, e, &[v], |content| {
                vec![(
                    "config_version_add",
                    vec![a(id(v)), u(1), a(bytes(v, 32)), a(content), a(id(EPOCH))],
                )]
            }))
        };
        let rows = |m: &mut Mta<'_>, e: &Eng<'_>| m.query(e, OWNER, "d3_selections", &[]);
        // A hundred commands end between the two steps, and then one does not.
        for v in 101..=200 {
            add(m, e, v);
        }
        add(m, e, 1);
        clock.set_wall_ms(NOW + 7);
        ok(m.txn(e, OWNER, &[publish_call(0, 1, 1)]));
        let row = |v, selected| vec![id(v), V::U(1), V::T(NOW), selected];
        let left = (101..=200).map(|v| row(v, V::N));
        let want: Vec<_> = [row(1, V::T(NOW + 7))].into_iter().chain(left).collect();
        assert_eq!(rows(m, e), want);

        let used = |m: &mut Mta<'_>, e: &Eng<'_>| -> (Vec<V>, usize) {
            let rows = rows(m, e);
            let (used, not): (Vec<_>, Vec<_>) = rows.iter().partition(|row| row[3] != V::N);
            (used.iter().map(|row| row[0].clone()).collect(), not.len())
        };
        let last = |n: u8| {
            (n.saturating_sub(31).max(1)..=n)
                .map(id)
                .collect::<Vec<_>>()
        };
        for n in 2..=34u8 {
            add(m, e, n);
            ok(m.txn(e, OWNER, &[publish_call(u64::from(n) - 1, n, n)]));
            let (used, not) = used(m, e);
            // The 33rd selection has more to delete than it does at once, and
            // the next one deletes the rest.
            let old = used.iter().filter(|v| !last(n).contains(v)).count();
            let kept: Vec<_> = used.into_iter().filter(|v| last(n).contains(v)).collect();
            assert_eq!(kept, last(n), "{n}");
            let gone = match n {
                ..=32 => 101,
                33 => 101 - 64,
                _ => 0,
            };
            assert_eq!(old + not + usize::from(n <= 32), gone, "{n}");
        }
    });
}

#[test]
fn a_selection_replaces_only_the_one_it_was_prepared_from() {
    with_install(32, |m, db, e, _| {
        // 0x71 with checksum 0xC1, 0x72 with 0xC2.
        for (v, sum) in [(0x71, 0xC1), (0x72, 0xC2)] {
            ok(with_body(m, db, e, &[v], |content| {
                vec![(
                    "config_version_add",
                    vec![a(id(v)), u(1), a(bytes(sum, 32)), a(content), a(id(EPOCH))],
                )]
            }));
        }
        let selected = |m: &mut Mta<'_>, e: &Eng<'_>| m.query(e, OWNER, "selection_state", &[]);
        let publish = |m: &mut Mta<'_>, e: &mut Eng<'_>, call| m.txn(e, OWNER, &[call]);
        assert_eq!(selected(m, e), [vec![V::U(0), V::N]]);
        assert_eq!(
            ok(publish(m, e, publish_call(0, 0x71, 0xC1))),
            [vec![V::U(1)]]
        );
        assert_eq!(
            ok(publish(m, e, publish_call(1, 0x72, 0xC2))),
            [vec![V::U(2)]]
        );
        // The selection moved, or was never so far; a version whose
        // source is another; a version that is missing.
        for (call, code) in [
            (publish_call(1, 0x71, 0xC1), "stale"),
            (publish_call(3, 0x71, 0xC1), "stale"),
            (publish_call(2, 0x71, 0xC2), "conflict"),
            (publish_call(2, 0x7F, 0xC1), "conflict"),
        ] {
            assert_eq!(publish(m, e, call), refused(m, code));
            assert_eq!(selected(m, e), [vec![V::U(2), id(0x72)]]);
        }
        let (name, mut args) = publish_call(2, 0x71, 0xC1);
        *args.last_mut().unwrap() = a(id(EPOCH + 1));
        assert_eq!(publish(m, e, (name, args)), refused(m, "epoch"));
        assert_eq!(selected(m, e), [vec![V::U(2), id(0x72)]]);
        assert_eq!(holders(m, "selection_publish"), ["owner"]);
    });
}
