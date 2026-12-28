//! Landing 4b's statements run in td-db's executor: the install, account
//! creation, devices, configuration versions, materials and selections,
//! and the usage and account audits. Each test drives a statement as
//! td-mta's port would (a snapshot read, td-mta's decision over it, one
//! guarded Txn, a re-read after `stale`) and holds the outcome and every
//! row it leaves to a model of the PostgreSQL it replaces, written from
//! reading that SQL, at boundary inputs.

use super::exec::*;
use super::statements::{a, bytes, null, ok, s, successor, t, u, FRONTEND, OWNER, SEED};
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
                creation_digest, revoked_at, revocation_id, revocation_digest)
            values ($account, x,
                x'1111111111111111111111111111111111111111111111111111111111111111',
                x'2222222222222222222222222222222222222222222222222222222222222222',
                'old', 1,
                x'3333333333333333333333333333333333333333333333333333333333333333',
                $revoked, case when $revoked is null then null else x end,
                case when $revoked is null then null else
                    x'4444444444444444444444444444444444444444444444444444444444444444'
                end);
    }
}
query d3_devices(account bytes(16)) for owner {
    select id, salt, verifier, label, created_at, creation_digest,
        revoked_at, revocation_id, revocation_digest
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
query d3_receipts() for owner {
    select operation, request_digest, generation, version_id
    from config_selection_receipts order by key limit 4096
}
query d3_versions() for owner {
    select id, length, checksum, content from config_versions
    order by key limit 64
}
query d3_materials() for owner {
    select id, kind, length, checksum, content from config_materials
    order by key limit 64
}
command s3_select(generation u64, version bytes(16)) for owner {
    update config_selection set generation = $generation,
            version_id = $version
        where singleton = true;
}
command s3_receipt(operation bytes(16), generation u64, version bytes(16))
        for owner {
    insert config_selection_receipts (operation, request_digest, generation,
            version_id)
        values ($operation,
            x'5555555555555555555555555555555555555555555555555555555555555555',
            $generation, $version);
}
command s3_blobs(account bytes(16), length u64, changed u64, body blob,
                 ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert blob_ids (account, id) values ($account, x);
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
command s3_over(account bytes(16), id bytes(16)) for owner {
    update submissions set charged = false where account = $account and id = $id;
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

/// The paged audit queries, each also as a copy whose page holds 8.
const PAGED: &[&str] = &[
    "usage_blobs",
    "usage_submissions",
    "mailbox_roles",
    "audit_blobs",
];

/// A copy of query `name` as `name_8`, its `order by key limit` at 8,
/// so that a test reaches a whole page and its keyset continuation.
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

/// The test schema: td-mta's, 4a's seeding statements, these and the
/// small copies.
fn source() -> String {
    let mut src = format!("{}{SEED}{SEED3}", crate::SCHEMA);
    for name in PAGED {
        src.push_str(&small(name));
    }
    src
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
const ROLES: &[&str] = &["frontend", "receive", "relay", "acme", "owner"];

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
fn an_install_writes_what_postgres_s_migrations_insert() {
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
        // The schema_migrations epoch and the four migrations' rows.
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
        // Every login reads the epoch, as each read schema_migrations.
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

/// What postgres_accounts::publish answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Created {
    Ok,
    Exists,
    Conflict,
}

/// An account's rows as account_create writes them: the account, its
/// usage, mailboxes, changes and bootstrap.
fn account_rows(m: &mut Mta<'_>, e: &Eng<'_>, account: u8) -> Vec<Vec<Vec<V>>> {
    let acct = [a(id(account))];
    vec![
        m.query(e, OWNER, "d3_account", &acct),
        m.query(e, OWNER, "account_usage", &acct),
        m.query(e, OWNER, "mailbox_list", &acct),
        m.query(e, OWNER, "dump_changes", &acct),
        m.query(e, OWNER, "account_bootstrap", &acct),
    ]
}

/// postgres_accounts::publish on `before`, the rows account_rows reads:
/// an existing account answers from its bootstrap, a new one gets
/// sequence 1, zero usage, INITIAL_INBOX, its Created change at
/// operation 1 and the bootstrap.
fn pg_create_account(
    before: &[Vec<Vec<V>>],
    account: u8,
    inbox: u8,
) -> (Created, Vec<Vec<Vec<V>>>) {
    if !before[0].is_empty() {
        let out = match before[4].first() {
            None => Created::Exists,
            Some(r) if r[0] == id(inbox) => Created::Ok,
            Some(_) => Created::Conflict,
        };
        return (out, before.to_vec());
    }
    let after = vec![
        vec![vec![id(account), V::U(1), V::U(0)]],
        vec![vec![V::U(0); 5]],
        vec![vec![
            id(inbox),
            txt("Inbox"),
            V::N,
            txt("inbox"),
            V::U(0),
            V::B(true),
            V::U(1),
        ]],
        vec![vec![V::U(1), V::U(1), V::U(1), V::U(1), id(inbox)]],
        vec![vec![id(inbox)]],
    ];
    (Created::Ok, after)
}

/// td-mta's port: the snapshot decides an existing account's answer,
/// account_create writes a new one, and `stale` reads again.
fn port_create_account(m: &mut Mta<'_>, e: &mut Eng<'_>, account: u8, inbox: u8) -> Created {
    for _ in 0..2 {
        let acct = a(id(account));
        if !m
            .query(e, OWNER, "account_state", std::slice::from_ref(&acct))
            .is_empty()
        {
            return match m.query(e, OWNER, "account_bootstrap", &[acct]).first() {
                None => Created::Exists,
                Some(r) if r[0] == id(inbox) => Created::Ok,
                Some(_) => Created::Conflict,
            };
        }
        match m.txn(e, OWNER, &[create_account(account, inbox)]) {
            End::Committed(_) => return Created::Ok,
            End::Refused(0, c) if c == m.code("stale") => continue,
            other => panic!("{other:?}"),
        }
    }
    panic!("stale twice")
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
        // Inject a late refusal after even the receipt has been
        // written. No prefix of this transaction may survive.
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
fn an_account_is_created_as_postgres_creates_it() {
    with_install(32, |m, db, e, _| {
        // A new account, then the same creation again (Ok, nothing
        // written), another Inbox (Conflict) and an account without a
        // bootstrap (Exists).
        ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(3)), u(9)])]));
        for (account, inbox) in [(1, 0x11), (1, 0x11), (1, 0x12), (3, 0x31)] {
            let before = account_rows(m, e, account);
            let (want, after) = pg_create_account(&before, account, inbox);
            assert_eq!(port_create_account(m, e, account, inbox), want);
            assert_eq!(account_rows(m, e, account), after, "{account} {inbox}");
        }
        // An account created since the snapshot is stale, nothing
        // written; the re-read then finds it.
        let before = account_rows(m, e, 1);
        assert_eq!(
            m.txn(e, OWNER, &[create_account(1, 0x11)]),
            refused(m, "stale")
        );
        assert_eq!(account_rows(m, e, 1), before);
        // The new account at sequence 1 is what 4a's publications
        // expect: a device, a selection, then publish_begin from 1.
        ok(m.txn(e, OWNER, &[new_device(1, 0x21, 0xD1)]));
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
        ok(m.txn(e, OWNER, &[publish_call(0x51, 0xD5, 0, 0x70, 0xC1)]));
        let begin = vec![a(id(1)), u(1), u(1), a(v), a(id(0x21))];
        assert_eq!(
            ok(m.txn(e, FRONTEND, &[("publish_begin", begin)])),
            [vec![V::U(2)]]
        );
        assert_eq!(holders(m, "account_create"), ["owner"]);
        assert_eq!(holders(m, "account_bootstrap"), ["owner"]);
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

/// postgres_devices::REVOKED_RETENTION_MS.
const RETENTION: i64 = 30 * 24 * 3_600_000;

/// What publish_creation and publish_revocation answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dev {
    Recorded,
    AlreadyRevoked,
    Conflict,
    Stale,
    Missing,
    Quota,
}

/// A device id: `n` after the tag 0x40.
fn did(n: u16) -> V {
    nid(0x40, n)
}

/// A Creation's columns: the device, salt, verifier, label, creation
/// time and digest, each derived from `n` and `digest`.
fn creation(account: u8, n: u16, digest: u8) -> Vec<A> {
    vec![
        a(id(account)),
        a(did(n)),
        a(bytes(0xA1, 32)),
        a(bytes(0xA2, 32)),
        s("laptop"),
        t(NOW + 1),
        a(bytes(digest, 32)),
        a(id(EPOCH)),
    ]
}

/// device_create's call for a device id from `id(n)`.
pub(super) fn new_device(account: u8, n: u8, digest: u8) -> (&'static str, Vec<A>) {
    let mut args = creation(account, 0, digest);
    args[1] = a(id(n));
    ("device_create", args)
}

/// A scalar argument's value.
fn val(x: &A) -> V {
    match x {
        A::V(v) => v.clone(),
        A::Arr(_) => panic!("array"),
    }
}

/// The row device_create writes for `creation`'s columns.
fn created_row(c: &[A]) -> Vec<V> {
    let mut row: Vec<V> = c[1..7].iter().map(val).collect();
    row.extend([V::N, V::N, V::N]);
    row
}

/// Device creation on the account's rows (d3_devices'
/// columns) at the database clock `now`: the receipt, staleness, the
/// retirement, the active quota and the insert.
fn model_create_device(
    rows: &[Vec<V>],
    account: bool,
    now: i64,
    c: &[A],
    stale: bool,
) -> (Dev, Vec<Vec<V>>) {
    let row = created_row(c);
    if !account {
        return (Dev::Missing, rows.to_vec());
    }
    if let Some(r) = rows.iter().find(|r| r[0] == row[0]) {
        let out = if r[5] == row[5] {
            Dev::Recorded
        } else {
            Dev::Conflict
        };
        return (out, rows.to_vec());
    }
    if stale {
        return (Dev::Stale, rows.to_vec());
    }
    let mut aged: Vec<_> = rows
        .iter()
        .filter_map(|r| match r[6] {
            V::T(at) if at < now - RETENTION => Some((at, &r[0])),
            _ => None,
        })
        .collect();
    aged.sort();
    aged.truncate(64);
    let mut kept: Vec<_> = rows
        .iter()
        .filter(|r| !aged.iter().any(|(_, id)| *id == &r[0]))
        .cloned()
        .collect();
    if kept.iter().filter(|r| r[6] == V::N).count() >= 256 {
        return (Dev::Quota, rows.to_vec());
    }
    kept.push(row);
    kept.sort();
    (Dev::Recorded, kept)
}

/// td-mta's port of publish_creation: account_state (Missing) and
/// device_creation (the receipt) in the snapshot, the lifetime, then
/// device_create, reading again after `stale`.
fn port_create_device(m: &mut Mta<'_>, e: &mut Eng<'_>, c: &[A], stale: bool) -> Dev {
    for _ in 0..2 {
        if m.query(e, OWNER, "account_state", &c[..1]).is_empty() {
            return Dev::Missing;
        }
        if let Some(r) = m.query(e, OWNER, "device_creation", &c[..2]).first() {
            return if r[0] == val(&c[6]) {
                Dev::Recorded
            } else {
                Dev::Conflict
            };
        }
        if stale {
            return Dev::Stale;
        }
        match m.txn(e, OWNER, &[("device_create", c.to_vec())]) {
            End::Committed(_) => return Dev::Recorded,
            End::Refused(0, x) if x == m.code("missing") => return Dev::Missing,
            End::Refused(0, x) if x == m.code("quota") => return Dev::Quota,
            End::Refused(0, x) if x == m.code("stale") => continue,
            other => panic!("{other:?}"),
        }
    }
    panic!("stale twice")
}

/// postgres_devices::revoke on the account's rows at `now`: the
/// receipt by revocation id, the device, then the UPDATE.
fn pg_revoke(
    rows: &[Vec<V>],
    account: bool,
    now: i64,
    device: &V,
    op: &V,
    digest: &V,
) -> (Dev, Vec<Vec<V>>) {
    if !account {
        return (Dev::Missing, rows.to_vec());
    }
    if let Some(r) = rows.iter().find(|r| &r[7] == op) {
        let out = if &r[0] == device && &r[8] == digest {
            Dev::Recorded
        } else {
            Dev::Conflict
        };
        return (out, rows.to_vec());
    }
    let mut after = rows.to_vec();
    let Some(r) = after.iter_mut().find(|r| &r[0] == device) else {
        return (Dev::Missing, rows.to_vec());
    };
    if r[6] != V::N {
        return (Dev::AlreadyRevoked, rows.to_vec());
    }
    r[6] = V::T(now);
    r[7] = op.clone();
    r[8] = digest.clone();
    (Dev::Recorded, after)
}

/// td-mta's port of publish_revocation: account_state,
/// device_revocation and device_credential in the snapshot, then
/// device_revoke, reading again after `stale`.
fn port_revoke(
    m: &mut Mta<'_>,
    e: &mut Eng<'_>,
    account: u8,
    device: &V,
    op: &V,
    digest: &V,
) -> Dev {
    let acct = a(id(account));
    for _ in 0..2 {
        if m.query(e, OWNER, "account_state", std::slice::from_ref(&acct))
            .is_empty()
        {
            return Dev::Missing;
        }
        let found = m.query(
            e,
            OWNER,
            "device_revocation",
            &[acct.clone(), a(op.clone())],
        );
        if let Some(r) = found.first() {
            return if &r[0] == device && &r[1] == digest {
                Dev::Recorded
            } else {
                Dev::Conflict
            };
        }
        let cred = m.query(
            e,
            OWNER,
            "device_credential",
            &[acct.clone(), a(device.clone())],
        );
        match cred.first() {
            None => return Dev::Missing,
            Some(r) if r[2] != V::N => return Dev::AlreadyRevoked,
            Some(_) => {}
        }
        let call = (
            "device_revoke",
            vec![
                acct.clone(),
                a(device.clone()),
                a(op.clone()),
                a(digest.clone()),
                a(id(EPOCH)),
            ],
        );
        match m.txn(e, OWNER, &[call]) {
            End::Committed(_) => return Dev::Recorded,
            End::Refused(0, x) if x == m.code("missing") => return Dev::Missing,
            End::Refused(0, x) if x == m.code("stale") => continue,
            other => panic!("{other:?}"),
        }
    }
    panic!("stale twice")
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

/// Create on each account as the model and the port, comparing the
/// answer and the rows.
fn check_create(m: &mut Mta<'_>, e: &mut Eng<'_>, now: i64, c: &[A], stale: bool) -> Dev {
    let account = val(&c[0]).by()[0];
    let exists = !m.query(e, OWNER, "account_state", &c[..1]).is_empty();
    let before = devices(m, e, account);
    let (want, after) = model_create_device(&before, exists, now, c, stale);
    let got = port_create_device(m, e, c, stale);
    assert_eq!(got, want);
    assert_eq!(devices(m, e, account), after);
    got
}

#[test]
fn revoked_devices_never_consume_active_slots() {
    with_install(64, |m, _, e, clock| {
        ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(1)), u(1)])]));
        for n in 1..=512 {
            ok(m.txn(e, OWNER, &[("device_create", creation(1, n, 0xC1))]));
            assert_eq!(
                port_revoke(m, e, 1, &did(n), &nid(0x91, n), &bytes(0xB1, 32)),
                Dev::Recorded
            );
        }
        seed_devices(m, e, 1, 1000, 255, null());
        clock.advance_ms(RETENTION as u64);
        m.expires_ms = (NOW + RETENTION) as u64 + 3_600_000;
        ok(m.txn(e, OWNER, &[("device_create", creation(1, 513, 0xC1))]));
        assert_eq!(devices(m, e, 1).len(), 768);
        clock.advance_ms(1);
        assert_eq!(
            m.txn(e, OWNER, &[("device_create", creation(1, 514, 0xC1))]),
            refused(m, "quota")
        );
        assert_eq!(devices(m, e, 1).len(), 768);
        // Free one active slot per cycle and drain the backlog.
        for i in 0..8 {
            assert_eq!(
                port_revoke(m, e, 1, &did(513 + i), &nid(0x92, i), &bytes(0xB1, 32)),
                Dev::Recorded
            );
            ok(m.txn(e, OWNER, &[("device_create", creation(1, 514 + i, 0xC1))]));
            let rows = devices(m, e, 1);
            assert_eq!(rows.len(), 768 - 63 * usize::from(i + 1));
            assert_eq!(rows.iter().filter(|r| r[6] == V::N).count(), 256);
        }
        let rows = devices(m, e, 1);
        assert_eq!(
            rows.iter()
                .filter(|r| r[6] == V::T(NOW + RETENTION + 1))
                .count(),
            8
        );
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
        // Account 1: a creation, its receipt, a Conflict, a stale
        // Creation and a missing account.
        assert_eq!(
            check_create(m, e, now, &creation(1, 1, 0xC1), false),
            Dev::Recorded
        );
        assert_eq!(
            check_create(m, e, now, &creation(1, 1, 0xC1), false),
            Dev::Recorded
        );
        assert_eq!(
            check_create(m, e, now, &creation(1, 1, 0xC2), false),
            Dev::Conflict
        );
        assert_eq!(
            check_create(m, e, now, &creation(1, 2, 0xC1), true),
            Dev::Stale
        );
        assert_eq!(
            check_create(m, e, now, &creation(9, 1, 0xC1), false),
            Dev::Missing
        );
        // A device stored since the snapshot is stale, nothing written.
        let before = devices(m, e, 1);
        assert_eq!(
            m.txn(e, OWNER, &[("device_create", creation(1, 1, 0xC1))]),
            refused(m, "stale")
        );
        assert_eq!(
            m.txn(e, OWNER, &[("device_create", creation(9, 1, 0xC1))]),
            refused(m, "missing")
        );
        assert_eq!(devices(m, e, 1), before);
        // Two active devices: their null revocation ids do not collide
        // in the unique index.
        assert_eq!(
            check_create(m, e, now, &creation(1, 2, 0xC1), false),
            Dev::Recorded
        );
        // Account 2, retention: one revoked a millisecond before the
        // boundary goes, one at it stays.
        seed_devices(m, e, 2, 100, 1, t(boundary - 1));
        seed_devices(m, e, 2, 101, 1, t(boundary));
        assert_eq!(
            check_create(m, e, now, &creation(2, 1, 0xC1), false),
            Dev::Recorded
        );
        let left: Vec<V> = devices(m, e, 2).iter().map(|r| r[0].clone()).collect();
        assert_eq!(left, [did(1), did(101)]);
        // Account 3, active: 255 active take one more; 256 refuse.
        seed_devices(m, e, 3, 100, 255, null());
        assert_eq!(
            check_create(m, e, now, &creation(3, 1, 0xC1), false),
            Dev::Recorded
        );
        assert_eq!(
            check_create(m, e, now, &creation(3, 2, 0xC1), false),
            Dev::Quota
        );
        // Hundreds of retained revocations ahead of the active rows
        // neither consume slots nor hide active devices from the count.
        seed_devices(m, e, 4, 100, 600, t(boundary));
        seed_devices(m, e, 4, 800, 255, null());
        assert_eq!(
            check_create(m, e, now, &creation(4, 1, 0xC1), false),
            Dev::Recorded
        );
        assert_eq!(
            check_create(m, e, now, &creation(4, 2, 0xC1), false),
            Dev::Quota
        );
        // Expired rows in reverse age order, including a tie.
        seed_devices(m, e, 5, 100, 65, t(boundary - 1));
        seed_devices(m, e, 5, 200, 1, t(boundary - 2));
        assert_eq!(
            check_create(m, e, now, &creation(5, 1, 0xC1), false),
            Dev::Recorded
        );
        // Account 6: quota refuses before retiring any expired rows.
        seed_devices(m, e, 6, 100, 256, null());
        seed_devices(m, e, 6, 600, 1, t(boundary - 1));
        assert_eq!(
            check_create(m, e, now, &creation(6, 1, 0xC1), false),
            Dev::Quota
        );
        let rows = devices(m, e, 6);
        assert_eq!(rows.len(), 257);
        assert!(rows.iter().any(|r| r[0] == did(600)));
        for st in ["device_creation", "device_create"] {
            assert_eq!(holders(m, st), ["owner"], "{st}");
        }
    });
}

#[test]
fn devices_are_revoked_as_postgres_revokes_them() {
    with_install(32, |m, db, e, clock| {
        let now = thirty_days_on(m, clock);
        ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(1)), u(1)])]));
        for n in 1..=3 {
            ok(m.txn(e, OWNER, &[("device_create", creation(1, n, 0xC1))]));
        }
        let (op1, op2, op3) = (id(0x91), id(0x92), id(0x93));
        let (d1, d2) = (bytes(0xB1, 32), bytes(0xB2, 32));
        let check = |m: &mut Mta<'_>, e: &mut Eng<'_>, acct: u8, dev: &V, op: &V, dg: &V| {
            let exists = !m
                .query(e, OWNER, "account_state", &[a(id(acct))])
                .is_empty();
            let before = devices(m, e, 1);
            let (want, after) = pg_revoke(&before, exists, now, dev, op, dg);
            let got = port_revoke(m, e, acct, dev, op, dg);
            assert_eq!(got, want);
            assert_eq!(devices(m, e, 1), after);
            got
        };
        // A revocation at the store clock; its receipt; the same
        // operation for another device or digest; another operation on
        // the revoked device; a missing device and account.
        assert_eq!(check(m, e, 1, &did(1), &op1, &d1), Dev::Recorded);
        assert_eq!(devices(m, e, 1)[0][6], V::T(now));
        assert_eq!(check(m, e, 1, &did(1), &op1, &d1), Dev::Recorded);
        assert_eq!(check(m, e, 1, &did(2), &op1, &d1), Dev::Conflict);
        assert_eq!(check(m, e, 1, &did(1), &op1, &d2), Dev::Conflict);
        assert_eq!(check(m, e, 1, &did(1), &op2, &d1), Dev::AlreadyRevoked);
        assert_eq!(check(m, e, 1, &did(9), &op2, &d1), Dev::Missing);
        assert_eq!(check(m, e, 9, &did(1), &op2, &d1), Dev::Missing);
        assert_eq!(check(m, e, 1, &did(2), &op2, &d2), Dev::Recorded);
        // Guards: an operation id used since the snapshot, a device
        // revoked since, a missing account; nothing written.
        let before = devices(m, e, 1);
        let revoke = |acct: u8, dev: &V, op: &V| {
            (
                "device_revoke",
                vec![
                    a(id(acct)),
                    a(dev.clone()),
                    a(op.clone()),
                    a(d1.clone()),
                    a(id(EPOCH)),
                ],
            )
        };
        for (call, code) in [
            (revoke(1, &did(3), &op1), "stale"),
            (revoke(1, &did(1), &op3), "stale"),
            (revoke(1, &did(9), &op3), "stale"),
            (revoke(9, &did(3), &op3), "missing"),
        ] {
            assert_eq!(m.txn(e, OWNER, &[call]), refused(m, code));
            assert_eq!(devices(m, e, 1), before);
        }
        // From this commit on publish_begin refuses the device.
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
        ok(m.txn(e, OWNER, &[publish_call(0x51, 0xD5, 0, 0x70, 0xC1)]));
        let begin = |dev: V| {
            (
                "publish_begin",
                vec![a(id(1)), u(1), u(1), a(v.clone()), a(dev)],
            )
        };
        assert_eq!(ok(m.txn(e, FRONTEND, &[begin(did(3))])), [vec![V::U(2)]]);
        assert_eq!(check(m, e, 1, &did(3), &op3, &d1), Dev::Recorded);
        assert_eq!(
            m.txn(e, FRONTEND, &[begin(did(3))]),
            refused(m, "unauthenticated")
        );
        for st in ["device_revocation", "device_revoke", "device_list"] {
            assert_eq!(holders(m, st), ["owner"], "{st}");
        }
    });
}

#[test]
fn device_writes_require_the_observed_mail_epoch() {
    with_install(32, |m, _, e, _| {
        ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(1)), u(1)])]));
        let mut wrong = creation(1, 1, 0xC1);
        *wrong.last_mut().unwrap() = a(id(EPOCH ^ 1));
        assert_eq!(
            m.txn(e, OWNER, &[("device_create", wrong)]),
            refused(m, "epoch")
        );
        assert!(devices(m, e, 1).is_empty());
        ok(m.txn(e, OWNER, &[("device_create", creation(1, 1, 0xC1))]));
        let before = devices(m, e, 1);
        let revoke = (
            "device_revoke",
            vec![
                a(id(1)),
                a(did(1)),
                a(id(7)),
                a(bytes(8, 32)),
                a(id(EPOCH ^ 1)),
            ],
        );
        assert_eq!(m.txn(e, OWNER, &[revoke]), refused(m, "epoch"));
        assert_eq!(devices(m, e, 1), before);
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
            .map(|r| vec![r[0].clone(), r[3].clone(), r[4].clone(), r[6].clone()])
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

/// postgres_materials::Kind::max_bytes.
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
fn versions_and_materials_are_stored_as_postgres_stores_them() {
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

/// postgres_selection's errors a publication answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sel {
    Conflict,
    Integrity,
    Expired,
    Missing,
}

/// postgres_selection::RETAINED_GENERATIONS.
const RETAINED: u64 = 64;

fn expired(generation: u64, current: u64) -> bool {
    generation <= current.saturating_sub(RETAINED)
}

/// A Change: its operation, request digest, expected generation,
/// version and source digest, each an id or digest from a byte.
#[derive(Clone, Copy)]
struct Change {
    op: u8,
    digest: u8,
    expected: u64,
    version: u8,
    source: u8,
}

fn publish_call(
    op: u8,
    digest: u8,
    expected: u64,
    version: u8,
    source: u8,
) -> (&'static str, Vec<A>) {
    (
        "selection_publish",
        vec![
            a(id(op)),
            a(bytes(digest, 32)),
            u(expected),
            a(id(version)),
            a(bytes(source, 32)),
            a(id(EPOCH)),
        ],
    )
}

/// The selection's state: config_selection, the receipts and the
/// versions' checksums.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Policy {
    generation: u64,
    version: V,
    receipts: Vec<Vec<V>>,
    versions: Vec<(V, V)>,
}

fn policy(m: &mut Mta<'_>, e: &Eng<'_>) -> Policy {
    let sel = m.query(e, OWNER, "selection_state", &[]);
    Policy {
        generation: sel[0][0].u(),
        version: sel[0][1].clone(),
        receipts: m.query(e, OWNER, "d3_receipts", &[]),
        versions: m
            .query(e, OWNER, "d3_versions", &[])
            .iter()
            .map(|r| (r[0].clone(), r[2].clone()))
            .collect(),
    }
}

/// postgres_selection::publish: inspect (the receipt, or Expired), the
/// version's revalidation, then under the lock the receipt again, the
/// generation, the sweep, the checksum, the UPDATE and the
/// receipt.
fn pg_publish(p: &Policy, c: Change) -> (Result<u64, Sel>, Policy) {
    let generation = c.expected + 1;
    let receipt = |p: &Policy| -> Option<Result<u64, Sel>> {
        let r = p.receipts.iter().find(|r| r[0] == id(c.op))?;
        Some(if r[1] != bytes(c.digest, 32) {
            Err(Sel::Conflict)
        } else if r[2] != V::U(generation) || r[3] != id(c.version) {
            Err(Sel::Integrity)
        } else {
            Ok(generation)
        })
    };
    if let Some(out) = receipt(p) {
        return (out, p.clone());
    }
    if expired(generation, p.generation) {
        return (Err(Sel::Expired), p.clone());
    }
    let Some((_, checksum)) = p.versions.iter().find(|(v, _)| *v == id(c.version)) else {
        return (Err(Sel::Missing), p.clone());
    };
    if *checksum != bytes(c.source, 32) {
        return (Err(Sel::Conflict), p.clone());
    }
    if p.generation != c.expected {
        return (Err(Sel::Conflict), p.clone());
    }
    let floor = generation.saturating_sub(RETAINED);
    let mut after = p.clone();
    after.receipts.retain(|r| r[2].u() > floor);
    after.generation = generation;
    after.version = id(c.version);
    after.receipts.push(vec![
        id(c.op),
        bytes(c.digest, 32),
        V::U(generation),
        id(c.version),
    ]);
    after.receipts.sort();
    (Ok(generation), after)
}

/// td-mta's port: selection_receipt, selection_state and
/// config_version in the snapshot decide as inspect and read did, then
/// selection_publish, reading again after `stale`.
fn port_publish(m: &mut Mta<'_>, e: &mut Eng<'_>, c: Change) -> Result<u64, Sel> {
    let generation = c.expected + 1;
    for _ in 0..2 {
        if let Some(r) = m
            .query(e, OWNER, "selection_receipt", &[a(id(c.op))])
            .first()
        {
            return if r[2] != bytes(c.digest, 32) {
                Err(Sel::Conflict)
            } else if r[0] != V::U(generation) || r[1] != id(c.version) {
                Err(Sel::Integrity)
            } else {
                Ok(generation)
            };
        }
        let current = m.query(e, OWNER, "selection_state", &[])[0][0].u();
        if expired(generation, current) {
            return Err(Sel::Expired);
        }
        match m
            .query(e, OWNER, "config_version", &[a(id(c.version))])
            .first()
        {
            None => return Err(Sel::Missing),
            Some(r) if r[1] != bytes(c.source, 32) => return Err(Sel::Conflict),
            Some(_) => {}
        }
        if current != c.expected {
            return Err(Sel::Conflict);
        }
        let call = publish_call(c.op, c.digest, c.expected, c.version, c.source);
        match m.txn(e, OWNER, &[call]) {
            End::Committed(rows) => {
                assert_eq!(rows, [vec![V::U(generation)]]);
                return Ok(generation);
            }
            End::Refused(0, x) if x == m.code("conflict") => return Err(Sel::Conflict),
            End::Refused(0, x) if x == m.code("stale") => continue,
            other => panic!("{other:?}"),
        }
    }
    panic!("stale twice")
}

fn check_publish(m: &mut Mta<'_>, e: &mut Eng<'_>, c: Change) -> Result<u64, Sel> {
    let before = policy(m, e);
    let (want, after) = pg_publish(&before, c);
    let got = port_publish(m, e, c);
    assert_eq!(got, want);
    assert_eq!(policy(m, e), after);
    got
}

fn change(op: u8, digest: u8, expected: u64, version: u8, source: u8) -> Change {
    Change {
        op,
        digest,
        expected,
        version,
        source,
    }
}

/// Seed receipts at `generations`, each its own operation from `first`.
fn seed_receipts(m: &mut Mta<'_>, e: &mut Eng<'_>, first: u16, generations: &[u64]) {
    let calls: Vec<(&str, Vec<A>)> = generations
        .iter()
        .zip(first..)
        .map(|(g, n)| ("s3_receipt", vec![a(nid(0x60, n)), u(*g), a(id(0x71))]))
        .collect();
    for chunk in calls.chunks(512) {
        ok(m.txn(e, OWNER, chunk));
    }
}

/// Two versions: 0x71 with checksum 0xC1, 0x72 with 0xC2.
fn two_versions(m: &mut Mta<'_>, db: &SDb<'_>, e: &mut Eng<'_>) {
    for (v, sum) in [(0x71, 0xC1), (0x72, 0xC2)] {
        ok(with_body(m, db, e, &[v], |content| {
            vec![(
                "config_version_add",
                vec![a(id(v)), u(1), a(bytes(sum, 32)), a(content), a(id(EPOCH))],
            )]
        }));
    }
}

#[test]
fn selection_refuses_a_different_epoch_even_for_matching_sources() {
    with_install(32, |m, db, e, _| {
        two_versions(m, db, e);
        let before = policy(m, e);
        let mut call = publish_call(1, 0xD1, 0, 0x71, 0xC1);
        *call.1.last_mut().unwrap() = a(id(EPOCH + 1));
        assert_eq!(m.txn(e, OWNER, &[call]), refused(m, "epoch"));
        assert_eq!(policy(m, e), before);
        ok(m.txn(e, OWNER, &[publish_call(1, 0xD1, 0, 0x71, 0xC1)]));
    });
}

#[test]
fn a_selection_is_published_as_postgres_publishes_it() {
    with_install(32, |m, db, e, _| {
        two_versions(m, db, e);
        // The first selection from the install's generation 0; its
        // receipt; the operation under another digest (Conflict) or
        // version (Integrity); a stale expectation (Conflict); a
        // checksum other than the source (Conflict); a missing version.
        assert_eq!(check_publish(m, e, change(1, 0xD1, 0, 0x71, 0xC1)), Ok(1));
        assert_eq!(check_publish(m, e, change(1, 0xD1, 0, 0x71, 0xC1)), Ok(1));
        assert_eq!(
            check_publish(m, e, change(1, 0xD2, 0, 0x71, 0xC1)),
            Err(Sel::Conflict)
        );
        assert_eq!(
            check_publish(m, e, change(1, 0xD1, 0, 0x72, 0xC2)),
            Err(Sel::Integrity)
        );
        assert_eq!(
            check_publish(m, e, change(2, 0xD1, 0, 0x72, 0xC2)),
            Err(Sel::Conflict)
        );
        assert_eq!(
            check_publish(m, e, change(2, 0xD1, 1, 0x72, 0xC1)),
            Err(Sel::Conflict)
        );
        assert_eq!(
            check_publish(m, e, change(2, 0xD1, 1, 0x7F, 0xC1)),
            Err(Sel::Missing)
        );
        assert_eq!(check_publish(m, e, change(2, 0xD1, 1, 0x72, 0xC2)), Ok(2));
        // The guards, each refusing with nothing applied: the
        // generation moved, the operation's receipt stored, the
        // checksum, the version missing.
        let before = policy(m, e);
        for (call, code) in [
            (publish_call(3, 0xD1, 1, 0x71, 0xC1), "stale"),
            (publish_call(2, 0xD1, 2, 0x71, 0xC1), "stale"),
            (publish_call(3, 0xD1, 2, 0x71, 0xC2), "conflict"),
            (publish_call(3, 0xD1, 2, 0x7F, 0xC1), "conflict"),
        ] {
            assert_eq!(m.txn(e, OWNER, &[call]), refused(m, code));
            assert_eq!(policy(m, e), before);
        }
        for st in ["selection_receipt", "selection_publish"] {
            assert_eq!(holders(m, st), ["owner"], "{st}");
        }
    });
}

#[test]
fn selection_receipts_keep_the_postgres_window() {
    with_install(32, |m, db, e, _| {
        two_versions(m, db, e);
        // Expected 63: the new generation 64 sweeps nothing (floor 0),
        // generation 1's receipt kept; expected 64 sweeps it (floor 1).
        ok(m.txn(e, OWNER, &[("s3_select", vec![u(63), a(id(0x71))])]));
        seed_receipts(m, e, 0, &[1, 2]);
        assert_eq!(check_publish(m, e, change(1, 0xD1, 63, 0x72, 0xC2)), Ok(64));
        assert_eq!(policy(m, e).receipts.len(), 3);
        assert_eq!(check_publish(m, e, change(2, 0xD1, 64, 0x71, 0xC1)), Ok(65));
        let gens: Vec<u64> = policy(m, e).receipts.iter().map(|r| r[2].u()).collect();
        assert_eq!(gens.iter().filter(|g| **g <= 2).count(), 1, "{gens:?}");
        // Expected 100: the floor 37 sweeps 30 to 37 and keeps 38 to 40.
        ok(m.txn(e, OWNER, &[("s3_select", vec![u(100), a(id(0x71))])]));
        seed_receipts(m, e, 100, &(30..=40).collect::<Vec<_>>());
        assert_eq!(
            check_publish(m, e, change(3, 0xD1, 100, 0x72, 0xC2)),
            Ok(101)
        );
        let kept: Vec<u64> = policy(m, e)
            .receipts
            .iter()
            .map(|r| r[2].u())
            .filter(|g| (30..=40).contains(g))
            .collect();
        assert_eq!(kept.len(), 3);
        assert!(kept.iter().all(|g| *g >= 38), "{kept:?}");
        // An operation whose generation the sweep has passed is
        // Expired; generation 38's receipt still answers; an absent one
        // within the window is Conflict.
        assert_eq!(
            check_publish(m, e, change(0xA0, 0xD1, 29, 0x71, 0xC1)),
            Err(Sel::Expired)
        );
        assert_eq!(
            m.query(e, OWNER, "selection_receipt", &[a(nid(0x60, 108))]),
            [vec![V::U(38), id(0x71), bytes(0x55, 32)]]
        );
        assert_eq!(
            check_publish(m, e, change(0xA1, 0xD1, 99, 0x71, 0xC1)),
            Err(Sel::Conflict)
        );
        // A sweep is undone with its Txn: at expected 101 the floor 38
        // would sweep generation 38, but the checksum refuses after it.
        let before = policy(m, e);
        assert!(before.receipts.iter().any(|r| r[2] == V::U(38)));
        assert_eq!(
            m.txn(e, OWNER, &[publish_call(0xA2, 0xD1, 101, 0x71, 0xC2)]),
            refused(m, "conflict")
        );
        assert_eq!(policy(m, e), before);
    });
}

#[test]
fn selection_receipts_age_by_generation() {
    with_install(48, |m, db, e, _| {
        two_versions(m, db, e);
        ok(m.txn(e, OWNER, &[("s3_select", vec![u(2500), a(id(0x71))])]));
        // A restored backlog, larger than the old count and scan.
        seed_receipts(m, e, 0, &(1..=2500).collect::<Vec<_>>());
        for expected in 2500..=2627 {
            let mut call = publish_call(1, 0xD1, expected, 0x72, 0xC2);
            call.1[0] = a(nid(0x61, expected as u16));
            assert_eq!(ok(m.txn(e, OWNER, &[call])), [vec![V::U(expected + 1)]]);
            if expected == 2500 {
                let rows = policy(m, e).receipts;
                assert_eq!(rows.len(), 2500 - 64 + 1);
                assert_eq!(rows[0][2], V::U(65));
                assert!(rows.iter().any(|r| r[2] == V::U(2437)));
                // Expired receipts still on disk cannot answer a resend.
                assert!(m
                    .query(e, OWNER, "selection_receipt", &[a(nid(0x60, 2436))])
                    .is_empty());
                assert_eq!(
                    m.query(e, OWNER, "selection_receipt", &[a(nid(0x60, 2437))])
                        .len(),
                    1
                );
            }
        }
        let gens: Vec<_> = policy(m, e).receipts.iter().map(|r| r[2].u()).collect();
        assert_eq!(gens, (2565..=2628).collect::<Vec<_>>());
        // A future generation contradicts the selection row.
        seed_receipts(m, e, 3000, &[2629]);
        assert!(m
            .query(e, OWNER, "selection_receipt", &[a(nid(0x60, 3000))])
            .is_empty());
        let mut same = publish_call(2, 0xD1, 2628, 0x71, 0xC1);
        same.1[0] = a(nid(0x60, 3000));
        assert_eq!(m.txn(e, OWNER, &[same]), refused(m, "integrity"));
        let before = policy(m, e);
        assert_eq!(
            m.txn(e, OWNER, &[publish_call(2, 0xD1, 2628, 0x71, 0xC1)]),
            refused(m, "integrity")
        );
        assert_eq!(policy(m, e), before);
    });
}

#[test]
fn selection_receipt_reuse_respects_the_live_window() {
    with_install(49, |m, db, e, _| {
        two_versions(m, db, e);
        let current = u64::MAX - 1;
        ok(m.txn(e, OWNER, &[("s3_select", vec![u(current), a(id(0x71))])]));
        seed_receipts(m, e, 0, &(1..=64).collect::<Vec<_>>());
        seed_receipts(m, e, 100, &[current - 64, current - 63, current - 62]);
        let publish = |n| {
            let mut call = publish_call(1, 0xD1, current, 0x72, 0xC2);
            call.1[0] = a(nid(0x60, n));
            call
        };
        // The oldest visible receipt still wins before the sweep.
        assert_eq!(m.txn(e, OWNER, &[publish(101)]), refused(m, "stale"));
        // Reuse an expired operation beyond the first cleanup page.
        assert_eq!(ok(m.txn(e, OWNER, &[publish(100)])), [vec![V::U(u64::MAX)]]);
        assert_eq!(
            m.query(e, OWNER, "selection_receipt", &[a(nid(0x60, 100))]),
            [vec![V::U(u64::MAX), id(0x72), bytes(0xD1, 32)]]
        );
        assert!(m
            .query(e, OWNER, "selection_receipt", &[a(nid(0x60, 101))])
            .is_empty());
        assert_eq!(
            m.query(e, OWNER, "selection_receipt", &[a(nid(0x60, 102))])
                .len(),
            1
        );
    });
}

// ---- the usage and account audits -------------------------------------------------

/// Walk `name` for `account` in keyset pages of `limit` rows, each
/// followed through its partial pages by token: every row, and the
/// pages a token continued.
fn walk(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    name: &str,
    account: u8,
    limit: usize,
) -> (Vec<Vec<V>>, usize) {
    let mut out = vec![];
    let mut cut = 0;
    let mut after = vec![0u8; 16];
    loop {
        let args = [a(id(account)), a(V::By(after.clone()))];
        let mut cont: Option<Vec<u8>> = None;
        let mut page = vec![];
        loop {
            let (d, rows, next) = m.page(e, OWNER, name, &args, cont.as_deref()).unwrap();
            page.extend(rows);
            if !d.partial {
                break;
            }
            cut += 1;
            cont = Some(next);
        }
        let full = page.len() == limit;
        let last = page.last().map(|r| r[0].by().to_vec());
        out.extend(page);
        match (full, last.and_then(|l| successor(&l))) {
            (true, Some(next)) => after = next,
            _ => return (out, cut),
        }
    }
}

const BODY_A: &[u8] = b"body a";
const BODY_B: &[u8] = b"a longer body b";

/// One blob of the usage world: its id, length, body, and whether a
/// lease and a submission reach it.
struct Blob {
    id: V,
    length: u64,
    body: &'static [u8],
    leased: bool,
    queued: bool,
}

/// 2,400 blobs of account 1 with successive ids from all zeros, 24
/// lengths, every 7th leased, every 11th transmitted by a submission
/// of its own id or of another (blob 0 by two), and 39 more
/// submissions of blob 11.
fn usage_world(m: &mut Mta<'_>, db: &SDb<'_>, e: &mut Eng<'_>) -> (Vec<Blob>, usize) {
    ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(1)), u(1)])]));
    let ids: Vec<V> = (0..2400u16)
        .map(|n| {
            let mut v = vec![0u8; 16];
            v[14..].copy_from_slice(&n.to_be_bytes());
            V::By(v)
        })
        .collect();
    let mut blobs = vec![];
    for (group, chunk) in ids.chunks(100).enumerate() {
        let length = 1000 * group as u64 + 3;
        let body = if group % 2 == 0 { BODY_A } else { BODY_B };
        for x in chunk {
            let n = u16::from_be_bytes([x.by()[14], x.by()[15]]);
            blobs.push(Blob {
                id: x.clone(),
                length,
                body,
                leased: n % 7 == 0,
                queued: n % 11 == 0,
            });
        }
    }
    for chunk in blobs.chunks(600) {
        for body in [BODY_A, BODY_B] {
            let calls: Vec<Vec<A>> = chunk
                .chunks(100)
                .filter(|c| c[0].body == body)
                .map(|c| {
                    let ids: Vec<V> = c.iter().map(|b| b.id.clone()).collect();
                    vec![a(id(1)), u(c[0].length), u(5), a(blob(body)), arr(&ids)]
                })
                .collect();
            let calls: Vec<(&str, Vec<A>)> = calls.into_iter().map(|c| ("s3_blobs", c)).collect();
            let tk = upload(db, body);
            let up = [Upload {
                add: tk.add(),
                trigrams: None,
            }];
            ok(m.txn_op(e, OWNER, [0; 16], &calls, &up));
        }
    }
    let leased: Vec<V> = blobs
        .iter()
        .filter(|b| b.leased)
        .map(|b| b.id.clone())
        .collect();
    ok(m.txn(e, OWNER, &[("s3_leases", vec![a(id(1)), arr(&leased)])]));
    // Half the transmitted blobs by a submission of their own id, half
    // by one of another, a call each.
    let queued: Vec<&Blob> = blobs.iter().filter(|b| b.queued).collect();
    let (same, other): (Vec<&Blob>, Vec<&Blob>) =
        queued.iter().partition(|b| b.id.by()[15] % 2 == 0);
    let same: Vec<V> = same.iter().map(|b| b.id.clone()).collect();
    ok(m.txn(
        e,
        OWNER,
        &[("s3_submissions", vec![a(id(1)), null(), arr(&same)])],
    ));
    let calls: Vec<(&str, Vec<A>)> = other
        .iter()
        .enumerate()
        .map(|(n, b)| {
            let sub = nid(0xF1, n as u16);
            (
                "s3_submissions",
                vec![a(id(1)), a(b.id.clone()), arr(&[sub])],
            )
        })
        .collect();
    ok(m.txn(e, OWNER, &calls));
    // A second submission of blob 0, and 39 submissions of blob 11.
    let more: Vec<V> = (0..40u16).map(|n| nid(0xF0, n)).collect();
    ok(m.txn(
        e,
        OWNER,
        &[(
            "s3_submissions",
            vec![a(id(1)), a(ids[0].clone()), arr(&more[..1])],
        )],
    ));
    ok(m.txn(
        e,
        OWNER,
        &[(
            "s3_submissions",
            vec![a(id(1)), a(ids[11].clone()), arr(&more[1..])],
        )],
    ));
    // What is over counts neither in the queue nor its body, unless another
    // message that has the body is under way.
    for (n, blob) in [ids[1].clone(), ids[0].clone()].into_iter().enumerate() {
        let over = nid(0xF2, n as u16);
        ok(m.txn(
            e,
            OWNER,
            &[
                (
                    "s3_submissions",
                    vec![a(id(1)), a(blob), arr(std::slice::from_ref(&over))],
                ),
                ("s3_over", vec![a(id(1)), a(over)]),
            ],
        ));
    }
    let submissions = queued.len() + more.len();
    drop(queued);
    (blobs, submissions)
}

#[test]
fn the_usage_audit_sums_what_postgres_sums() {
    with_install(48, |m, db, e, _| {
        let (blobs, submissions) = usage_world(m, db, e);
        // PostgreSQL's aggregate over the rows: the lengths, the count,
        // the leased and transmitted lengths (each blob once, however
        // many reach it), the submissions.
        let sum = |f: &dyn Fn(&Blob) -> bool| {
            blobs.iter().filter(|b| f(b)).map(|b| b.length).sum::<u64>()
        };
        let want = (
            sum(&|_| true),
            blobs.len() as u64,
            sum(&|b| b.leased),
            sum(&|b| b.queued),
            submissions as u64,
        );
        for (blobs_q, subs_q, limit) in [
            ("usage_blobs", "usage_submissions", 4096),
            ("usage_blobs_8", "usage_submissions_8", 8),
        ] {
            let (rows, cut) = walk(m, e, blobs_q, 1, limit);
            if limit == 4096 {
                assert!(cut > 0, "no page of usage_blobs was cut");
            }
            let ids: Vec<V> = rows.iter().map(|r| r[0].clone()).collect();
            assert_eq!(ids, blobs.iter().map(|b| b.id.clone()).collect::<Vec<_>>());
            let got = (
                rows.iter().map(|r| r[1].u()).sum::<u64>(),
                rows.len() as u64,
                rows.iter().filter(|r| r[2].b()).map(|r| r[1].u()).sum(),
                rows.iter().filter(|r| r[3].b()).map(|r| r[1].u()).sum(),
                walk(m, e, subs_q, 1, limit).0.len() as u64,
            );
            assert_eq!(got, want, "{blobs_q}");
        }
        // Another account reads none.
        assert!(walk(m, e, "usage_blobs", 2, 4096).0.is_empty());
        for st in ["usage_blobs", "usage_submissions", "audit_blobs"] {
            assert_eq!(holders(m, st), ["owner"], "{st}");
        }
    });
}

#[test]
fn the_account_audit_reads_what_postgres_reads() {
    with_install(48, |m, db, e, _| {
        let (blobs, _) = usage_world(m, db, e);
        // bodies(): every blob in id order, with its columns and body.
        let want: Vec<Vec<V>> = blobs
            .iter()
            .map(|b| {
                vec![
                    b.id.clone(),
                    V::U(b.length),
                    bytes(0x66, 32),
                    V::T(7),
                    V::U(5),
                    blob(b.body),
                ]
            })
            .collect();
        for (q, limit) in [("audit_blobs", 256), ("audit_blobs_8", 8)] {
            assert_eq!(walk(m, e, q, 1, limit).0, want, "{q}");
        }
        // Mailbox roles among 50 mailboxes: in account 1, 21 with a
        // role (one named twice) and 29 without; in account 3, 20 and
        // 30 with none repeated. PostgreSQL's EXISTS(.. GROUP BY role
        // HAVING count(*)>1) against td-mta's search of the rows.
        ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(3)), u(1)])]));
        let mut roles = vec![];
        for (acct, dup) in [(1u8, true), (3, false)] {
            let mut rows = vec![];
            for n in 0..50u16 {
                let mid = nid(0x50, n);
                let role = (n % 5 < 2).then(|| format!("r{n}"));
                let role = match (dup, n) {
                    (true, 47) => Some("r0".to_string()),
                    _ => role,
                };
                let arg = role.as_deref().map_or(null(), s);
                ok(m.txn(
                    e,
                    OWNER,
                    &[(
                        "s3_mailboxes",
                        vec![a(id(acct)), arg, arr(std::slice::from_ref(&mid))],
                    )],
                ));
                if let Some(r) = role {
                    rows.push(vec![mid, txt(&r)]);
                }
            }
            roles.push((acct, dup, rows));
        }
        for (acct, dup, rows) in roles {
            let mut names: Vec<&V> = rows.iter().map(|r| &r[1]).collect();
            names.sort();
            let pg = names.windows(2).any(|w| w[0] == w[1]);
            assert_eq!(pg, dup);
            for (q, limit) in [("mailbox_roles", 4096), ("mailbox_roles_8", 8)] {
                let (got, _) = walk(m, e, q, acct, limit);
                assert_eq!(got, rows, "{q} {acct}");
            }
        }
        // Account 4: 4,200 mailboxes without a role ahead of one with:
        // the first page is cut by its scan with no row, and its token
        // reaches the role.
        ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(4)), u(1)])]));
        let nulls: Vec<V> = (0..4200u16).map(|n| nid(0x51, n)).collect();
        for part in nulls.chunks(2048) {
            let calls: Vec<(&str, Vec<A>)> = part
                .chunks(256)
                .map(|c| ("s3_mailboxes", vec![a(id(4)), null(), arr(c)]))
                .collect();
            ok(m.txn(e, OWNER, &calls));
        }
        let last = nid(0x52, 0);
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s3_mailboxes",
                vec![a(id(4)), s("inbox"), arr(std::slice::from_ref(&last))],
            )],
        ));
        let args = [a(id(4)), a(V::By(vec![0; 16]))];
        let (first, rows, _) = m.page(e, OWNER, "mailbox_roles", &args, None).unwrap();
        assert!(first.partial && rows.is_empty());
        let (got, cut) = walk(m, e, "mailbox_roles", 4, 4096);
        assert!(cut > 0);
        assert_eq!(got, [vec![last, txt("inbox")]]);
        assert_eq!(holders(m, "mailbox_roles"), ["owner"]);
    });
}
