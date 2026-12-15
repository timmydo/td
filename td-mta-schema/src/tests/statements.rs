//! statements.tdb run in td-db's executor against td-db alone. Each
//! test loads rows, runs the statements as td-mta's port would (a
//! snapshot read, td-mta's own checks, one guarded Txn) and holds the
//! results to what the PostgreSQL statement each replaces returns on
//! the same rows, written by hand from reading that SQL.

use super::exec::*;
use std::collections::{BTreeMap, BTreeSet};
use td_db_server::exec::Upload;

/// Seeding and inspection statements the tests add to the schema; the
/// store's own schema is `SCHEMA` and these.
pub(super) const SEED: &str = "
command seed_account(id bytes(16), sequence u64) for owner {
    insert accounts (id, sequence, floor) values ($id, $sequence, 0);
}
command seed_selection(generation u64, version bytes(16), content blob)
        for owner {
    insert config_versions (id, length, checksum, content)
        values ($version, 1, x'0000000000000000000000000000000000000000000000000000000000000000',
            $content);
    insert config_selection (singleton, generation, version_id)
        values (true, $generation, $version);
}
command seed_select(generation u64) for owner {
    update config_selection set generation = $generation where singleton = true;
}
command seed_device(account bytes(16), id bytes(16)) for owner {
    insert devices (account, id, salt, verifier, label, created_at,
            creation_digest)
        values ($account, $id,
            x'1111111111111111111111111111111111111111111111111111111111111111',
            x'2222222222222222222222222222222222222222222222222222222222222222',
            'phone', 1,
            x'3333333333333333333333333333333333333333333333333333333333333333');
}
command seed_revoke(account bytes(16), id bytes(16), at time) for owner {
    update devices set revoked_at = $at, revocation_id = $id,
            revocation_digest = x'4444444444444444444444444444444444444444444444444444444444444444'
        where account = $account and id = $id;
}
command seed_mailbox(account bytes(16), id bytes(16), name text(1024),
                     parent bytes(16)?, role text(64)?, changed u64) for owner {
    insert mailboxes (account, id, name, parent_id, role, sort_order,
            subscribed, changed)
        values ($account, $id, $name, $parent, $role, 0, true, $changed);
}
command seed_email(account bytes(16), id bytes(16), thread bytes(16),
                   received time, mailbox bytes(16), body blob, changed u64)
        for owner {
    insert blob_ids (account, id) values ($account, $id);
    insert blobs (account, id, length, digest, created_at, changed, body)
        values ($account, $id, 4,
            x'5555555555555555555555555555555555555555555555555555555555555555',
            0, $changed, $body);
    insert threads (account, id, changed) values ($account, $thread, $changed)
        on conflict ignore;
    insert emails (account, id, blob_id, thread_id, received_at, origin, changed)
        values ($account, $id, $id, $thread, $received, 2, $changed);
    insert memberships (account, email_id, mailbox_id, changed)
        values ($account, $id, $mailbox, $changed);
    let joined = insert mailbox_threads (account, mailbox_id, thread_id,
            total, unread)
        values ($account, $mailbox, $thread, 1, 1)
        on conflict update set total = total + 1, unread = unread + 1
        returning total, unread;
    insert mailbox_counts (account, mailbox_id, total, unread, threads,
            unread_threads)
        values ($account, $mailbox, 1, 1, 1, 1)
        on conflict update set total = total + 1, unread = unread + 1,
            threads = threads + case when joined.total = 1 then 1 else 0 end,
            unread_threads = unread_threads
                + case when joined.unread = 1 then 1 else 0 end;
}
command seed_membership(account bytes(16), email bytes(16), mailbox bytes(16),
                        changed u64) for owner {
    insert memberships (account, email_id, mailbox_id, changed)
        values ($account, $email, $mailbox, $changed);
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
                + case when mail.unread and joined.unread = 1 then 1 else 0 end;
}
command seed_thread_changed(account bytes(16), id bytes(16), changed u64)
        for owner {
    update threads set changed = $changed where account = $account and id = $id;
}
command seed_keyword(account bytes(16), email bytes(16), keyword text(255),
                     changed u64) for owner {
    let turned = select m.mailbox_id, e.thread_id
        from memberships as m
            join emails as e on e.account = m.account and e.id = m.email_id
        where m.account = $account and m.email_id = $email
            and $keyword in ('$seen', '$draft')
            and not exists(select keyword from keywords as s
                where s.account = $account and s.email_id = $email
                    and s.keyword = '$seen')
            and not exists(select keyword from keywords as d
                where d.account = $account and d.email_id = $email
                    and d.keyword = '$draft')
        limit 256;
    insert keywords (account, email_id, keyword, changed)
        values ($account, $email, $keyword, $changed);
    for r in turned {
        let fewer = update mailbox_threads set unread = unread - 1
            where account = $account and mailbox_id = r.mailbox_id
                and thread_id = r.thread_id
            returning unread;
        update mailbox_counts set unread = unread - 1,
                unread_threads = unread_threads
                    - case when fewer = 0 then 1 else 0 end
            where account = $account and mailbox_id = r.mailbox_id;
    }
}
command seed_usage(account bytes(16), body u64, blobs u64, queue u64,
                   submissions u64) for owner {
    insert account_usage (account, body_bytes, blob_count, upload_bytes,
            queue_bytes, queue_submissions)
        values ($account, $body, $blobs, 0, $queue, $submissions);
}
command seed_owner(account bytes(16), route text(64), destination bytes(32),
                   generation u64, boot bytes(16)?, operation bytes(16)?,
                   last time, expires time?) for owner {
    insert route_owners (account, route_name, destination, generation,
            owner_boot, operation, last_clock, expires_at)
        values ($account, $route, $destination, $generation, $boot,
            $operation, $last, $expires);
}
command seed_owners(account bytes(16), routes [text(64); 1024]) for owner {
    for route in $routes {
        insert route_owners (account, route_name, destination, generation,
                last_clock)
            values ($account, route,
                x'6666666666666666666666666666666666666666666666666666666666666666',
                1, 0);
    }
}
command seed_import(account bytes(16), instance bytes(16), kind u8,
                    ref bytes(32), source_account bytes(..998),
                    source_object bytes(..998), local bytes(16),
                    historical bytes(16)?, digest bytes(32)) for owner {
    insert imports (account, source_instance, source_kind, source_ref,
            source_account, source_object, local_object, historical_blob,
            source_digest, changed)
        values ($account, $instance, $kind, $ref, $source_account,
            $source_object, $local, $historical, $digest, 1);
}
-- MAILBOXES' `counts` CTE without its aggregates, which the tests
-- fold into PostgreSQL's counts to hold mailbox_count_list to: two
-- streams in email order, one row a membership of the account with its
-- email's thread, and the account's `$seen` and `$draft` keyword rows,
-- each paged by key from (`after_email`, the second column's
-- successor). Emails and threads are inner joins: their foreign keys
-- hold, so PostgreSQL's LEFT JOINs find them too.
query mailbox_tally(account bytes(16), seq u64, after_email bytes(16),
                    after_mailbox bytes(16))
        for frontend, owner {
    select m.mailbox_id, m.email_id, e.thread_id,
        m.changed <= $seq and e.changed <= $seq and t.changed <= $seq
            as valid
    from memberships as m
        join emails as e on e.account = m.account and e.id = m.email_id
        join threads as t on t.account = e.account and t.id = e.thread_id
    where m.account = $account
        and (m.email_id, m.mailbox_id) >= ($after_email, $after_mailbox)
    order by key limit 4096
}
query keyword_tally(account bytes(16), after_email bytes(16),
                    after_keyword text(255))
        for frontend, owner {
    select email_id, keyword, changed from keywords
    where account = $account
        and (email_id, keyword) >= ($after_email, $after_keyword)
        and keyword in ('$seen', '$draft')
    order by key limit 4096 scan 4096
}
query dump_mailbox_counts(account bytes(16), after bytes(16)) for owner {
    select mailbox_id, total, unread, threads, unread_threads
    from mailbox_counts where account = $account and mailbox_id >= $after
    order by key limit 4096
}
query dump_mailbox_threads(account bytes(16), after_mailbox bytes(16),
                           after_thread bytes(16)) for owner {
    select mailbox_id, thread_id, total, unread from mailbox_threads
    where account = $account
        and (mailbox_id, thread_id) >= ($after_mailbox, $after_thread)
    order by key limit 4096
}
-- The tally as one stream with the keywords as exists lookups, which
-- mailbox_counts_at_scale measures against the two above.
query tally_joined(account bytes(16), seq u64, after_email bytes(16),
                   after_mailbox bytes(16)) for frontend, owner {
    select m.mailbox_id, m.email_id, e.thread_id,
        exists(select keyword from keywords as s
            where s.account = m.account and s.email_id = m.email_id
                and s.keyword = '$seen') as seen,
        exists(select keyword from keywords as d
            where d.account = m.account and d.email_id = m.email_id
                and d.keyword = '$draft') as draft,
        m.changed <= $seq and e.changed <= $seq and t.changed <= $seq
            and not exists(select keyword from keywords as k
                where k.account = m.account and k.email_id = m.email_id
                    and k.keyword in ('$seen', '$draft') and k.changed > $seq
                scan 4)
            as valid
    from memberships as m
        join emails as e on e.account = m.account and e.id = m.email_id
        join threads as t on t.account = e.account and t.id = e.thread_id
    where m.account = $account
        and (m.email_id, m.mailbox_id) >= ($after_email, $after_mailbox)
    order by key limit 4096
}
command seed_flag_receipts(account bytes(16), at time,
                           ops [bytes(16); 1024]) for owner {
    for op in $ops {
        insert flag_receipts (account, operation, request_digest,
                old_sequence, new_sequence, results, created_at)
            values ($account, op,
                x'8888888888888888888888888888888888888888888888888888888888888888',
                1, 2, x'01', $at);
    }
}
query dump_flag_receipts(account bytes(16)) for owner {
    select operation, request_digest, old_sequence, new_sequence, results,
        created_at
    from flag_receipts where account = $account order by key limit 4096
}
query dump_changes(account bytes(16)) for owner {
    select sequence, operation, kind, action, object from changes
    where account = $account order by key limit 4096
}
query dump_memberships(account bytes(16)) for owner {
    select email_id, mailbox_id, changed from memberships
    where account = $account order by key limit 4096
}
query dump_keywords(account bytes(16)) for owner {
    select email_id, keyword, changed from keywords
    where account = $account order by key limit 4096
}
query dump_emails(account bytes(16)) for owner {
    select id, changed from emails where account = $account
    order by key limit 4096
}
query dump_owners(account bytes(16)) for owner {
    select route_name, generation, owner_boot, operation, last_clock,
        expires_at
    from route_owners where account = $account order by key limit 4096
}
query dump_submission(account bytes(16), id bytes(16)) for owner {
    select email_id, thread_id, identity_id, transmitted_blob_id,
        reverse_path, send_at, expires_at, recipient_count, completed_at,
        notification, changed
    from submissions where account = $account and id = $id
}
query dump_route(account bytes(16), id bytes(16)) for owner {
    select submitting_profile, route_name, destination from submission_routes
    where account = $account and submission_id = $id
}
query dump_recipients(account bytes(16), id bytes(16)) for owner {
    select ordinal, address, state, uncertain, attempt_count, phase,
        next_attempt_at, reason, diagnostic, changed
    from recipients where account = $account and submission_id = $id
    order by key limit 1000
}
query dump_blob(account bytes(16), id bytes(16)) for owner {
    select length, created_at, changed, body from blobs
    where account = $account and id = $id
}
";

/// The test schema: td-mta's and the seeding statements.
fn source() -> String {
    format!("{}{SEED}", crate::SCHEMA)
}

pub(super) const OWNER: &str = "owner";
pub(super) const FRONTEND: &str = "frontend";
pub(super) const RELAY: &str = "relay";

pub(super) fn a(v: V) -> A {
    A::V(v)
}

pub(super) fn u(n: u64) -> A {
    A::V(V::U(n))
}

pub(super) fn t(n: i64) -> A {
    A::V(V::T(n))
}

pub(super) fn s(x: &str) -> A {
    A::V(txt(x))
}

pub(super) fn null() -> A {
    A::V(V::N)
}

pub(super) fn bytes(n: u8, len: usize) -> V {
    V::By(vec![n; len])
}

pub(super) fn ok(end: End) -> Vec<Vec<V>> {
    match end {
        End::Committed(rows) => rows,
        e => panic!("{e:?}"),
    }
}

pub(super) const ACCOUNT: u8 = 1;
pub(super) const VERSION: u8 = 0x70;
pub(super) const DEVICE: u8 = 30;
const REVOKED: u8 = 31;
// Mailboxes.
pub(super) const INBOX: u8 = 10;
pub(super) const ARCHIVE: u8 = 11;
pub(super) const DRAFTS: u8 = 12;
pub(super) const EMPTY: u8 = 13;

/// One transaction of `seed_email` calls, each referencing one upload
/// of `body`; the blob is shared, as td-db stores by content.
pub(super) fn seed_emails(
    m: &mut Mta<'_>,
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    rows: &[(u8, V, u8, i64, u8, u64)],
) {
    let body = b"body";
    for chunk in rows.chunks(64) {
        let tk = upload(db, body);
        let up = [Upload {
            add: tk.add(),
            trigrams: None,
        }];
        let blob = V::Blob(td_db::checksum::sha256(body));
        let calls: Vec<(&str, Vec<A>)> = chunk
            .iter()
            .map(|(acct, email, thread, received, mailbox, changed)| {
                let (acct, thread, received, mailbox, changed) =
                    (*acct, *thread, *received, *mailbox, *changed);
                (
                    "seed_email",
                    vec![
                        a(id(acct)),
                        a(email.clone()),
                        a(id(thread)),
                        t(received),
                        a(id(mailbox)),
                        a(blob.clone()),
                        u(changed),
                    ],
                )
            })
            .collect();
        ok(m.txn_op(e, OWNER, [0; 16], &calls, &up));
    }
}

/// The fixture most tests share: account 1 at sequence 10, a selected
/// configuration, an active and a revoked device, four mailboxes and
/// six emails in three threads.
///
/// | email | thread | mailboxes      | keywords            |
/// |-------|--------|----------------|---------------------|
/// | 1     | 50     | Inbox          | $seen               |
/// | 2     | 50     | Inbox          |                     |
/// | 3     | 51     | Inbox, Archive | $seen               |
/// | 4     | 51     | Archive        |                     |
/// | 5     | 52     | Drafts         | $draft              |
/// | 6     | 52     | Archive        | $flagged            |
pub(super) fn fixture(m: &mut Mta<'_>, db: &SDb<'_>, e: &mut Eng<'_>) {
    ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(ACCOUNT)), u(10)])]));
    let content = b"configuration";
    let tk = upload(db, content);
    let up = [Upload {
        add: tk.add(),
        trigrams: None,
    }];
    let blob = V::Blob(td_db::checksum::sha256(content));
    ok(m.txn_op(
        e,
        OWNER,
        [0; 16],
        &[("seed_selection", vec![u(1), a(id(VERSION)), a(blob)])],
        &up,
    ));
    ok(m.txn(
        e,
        OWNER,
        &[
            ("seed_device", vec![a(id(ACCOUNT)), a(id(DEVICE))]),
            ("seed_device", vec![a(id(ACCOUNT)), a(id(REVOKED))]),
            (
                "seed_revoke",
                vec![a(id(ACCOUNT)), a(id(REVOKED)), t(NOW - 1)],
            ),
        ],
    ));
    let boxes = [
        (INBOX, "Inbox", Some("inbox")),
        (ARCHIVE, "Archive", None),
        (DRAFTS, "Drafts", Some("drafts")),
        (EMPTY, "Empty", None),
    ];
    for (b, name, role) in boxes {
        let role = role.map_or(null(), s);
        let args = vec![a(id(ACCOUNT)), a(id(b)), s(name), null(), role, u(1)];
        ok(m.txn(e, OWNER, &[("seed_mailbox", args)]));
    }
    seed_emails(
        m,
        db,
        e,
        &[
            (ACCOUNT, id(1), 50, 100, INBOX, 2),
            (ACCOUNT, id(2), 50, 200, INBOX, 3),
            (ACCOUNT, id(3), 51, 200, INBOX, 4),
            (ACCOUNT, id(4), 51, 300, ARCHIVE, 5),
            (ACCOUNT, id(5), 52, 50, DRAFTS, 6),
            (ACCOUNT, id(6), 52, 400, ARCHIVE, 7),
        ],
    );
    let kw = |email: u8, k: &str| {
        (
            "seed_keyword",
            vec![a(id(ACCOUNT)), a(id(email)), s(k), u(8)],
        )
    };
    ok(m.txn(
        e,
        OWNER,
        &[
            (
                "seed_membership",
                vec![a(id(ACCOUNT)), a(id(3)), a(id(ARCHIVE)), u(8)],
            ),
            kw(1, "$seen"),
            kw(3, "$seen"),
            kw(5, "$draft"),
            kw(6, "$flagged"),
        ],
    ));
}

/// Run `f` over a fresh store holding the fixture.
fn with_fixture(f: impl FnOnce(&mut Mta<'_>, &SDb<'_>, &mut Eng<'_>, &td_db::sim::SimClock)) {
    let src = source();
    let sch = schema(&src);
    let p = plans(&sch);
    with_store(48, |db, e, clock| {
        let cat = bootstrap(e, &sch);
        let mut m = Mta::new(&sch, &p, &cat);
        fixture(&mut m, db, e);
        f(&mut m, db, e, clock);
    });
}

// ---- mailbox counts ----------------------------------------------------

/// A mailbox's counts as MAILBOXES returns them: total, unread,
/// threads, unread threads, valid.
type Counts = (u64, u64, u64, u64, bool);

/// An account's two tally streams, whole: mailbox_tally's membership
/// rows and keyword_tally's keyword rows.
struct Tally {
    members: Vec<Vec<V>>,
    words: Vec<Vec<V>>,
}

/// One membership's part in MAILBOXES' aggregates: its mailbox, thread,
/// whether it is unread (neither $seen nor $draft) and valid.
type Member = (V, V, bool, bool);

/// td-mta's fold of membership rows into MAILBOXES' aggregates:
/// count(*), count(*) FILTER (unseen and not a draft), count(DISTINCT
/// thread_id) with and without that filter, and bool_and(valid); a
/// mailbox with no memberships gets the coalesce defaults, and one
/// past the 257 listed is not counted.
fn fold_members(mailboxes: &[V], members: impl Iterator<Item = Member>) -> BTreeMap<V, Counts> {
    #[derive(Default)]
    struct Acc {
        total: u64,
        unread: u64,
        threads: BTreeSet<V>,
        unread_threads: BTreeSet<V>,
        valid: bool,
    }
    let mut acc: BTreeMap<V, Acc> = mailboxes
        .iter()
        .map(|b| {
            let a = Acc {
                valid: true,
                ..Acc::default()
            };
            (b.clone(), a)
        })
        .collect();
    for (mailbox, thread, unread, valid) in members {
        let Some(x) = acc.get_mut(&mailbox) else {
            continue;
        };
        x.total += 1;
        x.threads.insert(thread.clone());
        if unread {
            x.unread += 1;
            x.unread_threads.insert(thread);
        }
        x.valid &= valid;
    }
    acc.into_iter()
        .map(|(k, x)| {
            let c = (
                x.total,
                x.unread,
                x.threads.len() as u64,
                x.unread_threads.len() as u64,
                x.valid,
            );
            (k, c)
        })
        .collect()
}

/// The fold over the two streams: an email's keyword rows say whether
/// it is seen or a draft (MAILBOXES' LEFT JOINs s and d) and are valid
/// with changed at most `seq`.
fn fold(mailboxes: &[V], t: &Tally, seq: u64) -> BTreeMap<V, Counts> {
    // Per email: (seen, draft, its keyword rows valid).
    let mut words: BTreeMap<&V, (bool, bool, bool)> = BTreeMap::new();
    for w in &t.words {
        let x = words.entry(&w[0]).or_insert((false, false, true));
        match &w[1] {
            V::S(k) if k == "$seen" => x.0 = true,
            V::S(k) if k == "$draft" => x.1 = true,
            k => panic!("keyword_tally returned {k:?}"),
        }
        x.2 &= w[2].u() <= seq;
    }
    let members = t.members.iter().map(|r| {
        let (seen, draft, valid) = words.get(&r[1]).copied().unwrap_or((false, false, true));
        (
            r[0].clone(),
            r[2].clone(),
            !seen && !draft,
            r[3].b() && valid,
        )
    });
    fold_members(mailboxes, members)
}

/// Every row of a keyset-paged statement: `first` its leading
/// arguments, `next` the continuation from the last row, a page of
/// `limit` rows meaning more may follow.
fn keyset(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    name: &str,
    first: &[A],
    start: Vec<A>,
    next: impl Fn(&[V]) -> Vec<A>,
) -> Vec<Vec<V>> {
    let mut out: Vec<Vec<V>> = vec![];
    let mut position = start;
    loop {
        let mut args = first.to_vec();
        args.extend(position);
        let rows = m.all(e, FRONTEND, name, &args);
        let full = rows.len() == 4096;
        position = match rows.last() {
            Some(last) => next(last),
            None => vec![],
        };
        out.extend(rows);
        if !full {
            return out;
        }
    }
}

/// The whole tally of an account.
fn tally(m: &mut Mta<'_>, e: &Eng<'_>, seq: u64) -> Tally {
    let zero = || a(V::By(vec![0; 16]));
    let members = keyset(
        m,
        e,
        "mailbox_tally",
        &[a(id(ACCOUNT)), u(seq)],
        vec![zero(), zero()],
        |l| vec![a(l[1].clone()), a(V::By(successor(l[0].by()).unwrap()))],
    );
    let words = keyset(
        m,
        e,
        "keyword_tally",
        &[a(id(ACCOUNT))],
        vec![zero(), s("")],
        // The next text after k: k and the least byte text holds.
        |l| {
            let V::S(k) = &l[1] else { panic!() };
            vec![a(l[0].clone()), s(&format!("{k}\u{1}"))]
        },
    );
    Tally { members, words }
}

/// The next 16-byte key, or `None` past the last.
pub(super) fn successor(b: &[u8]) -> Option<Vec<u8>> {
    let mut v = b.to_vec();
    for byte in v.iter_mut().rev() {
        if *byte == 0xFF {
            *byte = 0;
        } else {
            *byte += 1;
            return Some(v);
        }
    }
    None
}

#[test]
fn mailbox_counts_equal_postgres_aggregates() {
    with_fixture(|m, _, e, _| {
        let state = m.query(e, FRONTEND, "account_state", &[a(id(ACCOUNT))]);
        assert_eq!(state, [vec![V::U(10), V::U(0)]]);
        let list = m.query(e, FRONTEND, "mailbox_list", &[a(id(ACCOUNT))]);
        let names: Vec<&V> = list.iter().map(|r| &r[1]).collect();
        assert_eq!(
            names,
            [
                &txt("Inbox"),
                &txt("Archive"),
                &txt("Drafts"),
                &txt("Empty")
            ]
        );
        assert_eq!(list[0][3], txt("inbox"));
        assert_eq!(list[1][3], V::N);
        let ids: Vec<V> = list.iter().map(|r| r[0].clone()).collect();

        // MAILBOXES on the fixture, by hand: Inbox holds 1, 2, 3 (2
        // unread, threads 50 and 51, unread thread 50); Archive 3, 4, 6
        // (4 and 6 unread: 6 is only $flagged; threads 51 and 52, both
        // unread); Drafts 5 (a draft is never unread); Empty nothing,
        // so coalesce's zeros and true.
        let want: BTreeMap<V, Counts> = [
            (id(INBOX), (3, 1, 2, 1, true)),
            (id(ARCHIVE), (3, 2, 2, 2, true)),
            (id(DRAFTS), (1, 0, 1, 0, true)),
            (id(EMPTY), (0, 0, 0, 0, true)),
        ]
        .into_iter()
        .collect();
        let t = tally(m, e, 10);
        assert_eq!(t.members.len(), 7, "one row a membership");
        // $flagged is not a tally keyword.
        assert_eq!(t.words.len(), 3);
        assert_eq!(fold(&ids, &t, 10), want);

        // Keyset: from (3, Archive) on, in (email, mailbox) order.
        let args = [a(id(ACCOUNT)), u(10), a(id(3)), a(id(ARCHIVE))];
        let rest = m.query(e, FRONTEND, "mailbox_tally", &args);
        let keys: Vec<(V, V)> = rest.iter().map(|r| (r[1].clone(), r[0].clone())).collect();
        assert_eq!(
            keys,
            [
                (id(3), id(ARCHIVE)),
                (id(4), id(ARCHIVE)),
                (id(5), id(DRAFTS)),
                (id(6), id(ARCHIVE)),
            ]
        );
        // From (3, "$seen\x01"): past email 3's $seen.
        let args = [a(id(ACCOUNT)), a(id(3)), s("$seen\u{1}")];
        let rest = m.all(e, FRONTEND, "keyword_tally", &args);
        assert_eq!(rest, [vec![id(5), txt("$draft"), V::U(8)]]);

        // bool_and(.. s.changed<=$2 ..): a $draft newer than the
        // account's sequence invalidates Inbox and Archive (email 3); a
        // newer $flagged, which MAILBOXES does not join, invalidates
        // nothing; a newer membership invalidates its own mailbox.
        let kw = |email: u8, k: &str| {
            let args = vec![a(id(ACCOUNT)), a(id(email)), s(k), u(11)];
            ("seed_keyword", args)
        };
        ok(m.txn(
            e,
            OWNER,
            &[
                kw(3, "$draft"),
                kw(1, "$flagged"),
                (
                    "seed_membership",
                    vec![a(id(ACCOUNT)), a(id(5)), a(id(EMPTY)), u(11)],
                ),
            ],
        ));
        let mut want = want;
        // Email 3 is a draft too now: it was read already, so the
        // unread counts stand; Inbox and Archive are invalid.
        want.insert(id(INBOX), (3, 1, 2, 1, false));
        want.insert(id(ARCHIVE), (3, 2, 2, 2, false));
        want.insert(id(EMPTY), (1, 0, 1, 0, false));
        assert_eq!(fold(&ids, &tally(m, e, 10), 10), want);
        // An unread email made a draft leaves the unread counts.
        ok(m.txn(e, OWNER, &[kw(4, "$draft")]));
        want.insert(id(ARCHIVE), (3, 1, 2, 1, false));
        assert_eq!(fold(&ids, &tally(m, e, 10), 10), want);
        // t.changed<=$2: thread 52 newer invalidates Drafts (email 5).
        let thread = vec![a(id(ACCOUNT)), a(id(52)), u(11)];
        ok(m.txn(e, OWNER, &[("seed_thread_changed", thread)]));
        want.insert(id(DRAFTS), (1, 0, 1, 0, false));
        assert_eq!(fold(&ids, &tally(m, e, 10), 10), want);
    });
}

// ---- the flag publication ---------------------------------------------

/// One Email/set update: (email, seen, flagged, mailbox).
type Update = (u8, Option<bool>, Option<bool>, Option<u8>);

/// What postgres_email_set::publish_record returns, and the Txn that
/// writes it.
struct Planned {
    results: Vec<u8>,
    calls: Vec<(&'static str, Vec<A>)>,
    /// The operation's flag_receipts row, when it has one: td-mta
    /// answers from it and plans nothing.
    receipt: Option<Vec<V>>,
    digest: V,
    /// The publication's counts, which td-mta's fit holds to one Txn
    /// (else it refuses the batch Capacity).
    fit: crate::fit::FlagBatch,
}

/// The digest of a batch, as td-mta's request digest stands for it.
fn batch_digest(updates: &[Update]) -> V {
    let flag = |v: Option<bool>| v.map_or(0, |b| 1 + u8::from(b));
    let bytes: Vec<u8> = updates
        .iter()
        .flat_map(|u| [u.0, flag(u.1), flag(u.2), u.3.unwrap_or(0)])
        .collect();
    V::By(td_db::checksum::sha256(&bytes).to_vec())
}

/// td-mta's port of publish_record's checks and plan, over one
/// snapshot: the queries here stand for its unnest .. LEFT JOIN
/// LATERAL query and its affected-mailbox query.
fn plan_flags(m: &mut Mta<'_>, e: &Eng<'_>, device: u8, op: u8, updates: &[Update]) -> Planned {
    let acct = || a(id(ACCOUNT));
    let state = m.query(e, FRONTEND, "account_state", &[acct()]);
    let old = state[0][0].u();
    let digest = batch_digest(updates);
    let receipt = m.query(e, FRONTEND, "flag_receipt", &[acct(), a(id(op))]);
    if let Some(r) = receipt.into_iter().next() {
        return Planned {
            results: r[3].by().to_vec(),
            calls: vec![],
            receipt: Some(r),
            digest,
            fit: crate::fit::FlagBatch::default(),
        };
    }
    let sel = m.query(e, FRONTEND, "selection_state", &[]);
    let (generation, version) = (sel[0][0].u(), sel[0][1].clone());
    let cred = m.query(e, FRONTEND, "device_credential", &[acct(), a(id(device))]);
    assert_eq!(
        cred.len(),
        1,
        "the device exists; td-mta checks the password here"
    );
    let requested: Vec<u8> = updates.iter().map(|u| u.0).collect();
    let exist: BTreeMap<V, u64> = m
        .query(e, FRONTEND, "emails_changed", &[acct(), ids(&requested)])
        .into_iter()
        .map(|r| (r[0].clone(), r[1].u()))
        .collect();
    let words = m.query(e, FRONTEND, "flag_keywords", &[acct(), ids(&requested)]);
    let has = |email: u8, k: &str| words.iter().any(|r| r[0] == id(email) && r[1] == txt(k));
    let mut members: BTreeMap<V, Vec<V>> = BTreeMap::new();
    for chunk in requested.chunks(15) {
        for r in m.all(e, FRONTEND, "email_memberships", &[acct(), ids(chunk)]) {
            assert!(r[2].u() <= old && r[3].u() <= old, "valid");
            members.entry(r[0].clone()).or_default().push(r[1].clone());
        }
    }
    let targets: Vec<u8> = updates.iter().filter_map(|u| u.3).collect();
    let boxes: BTreeSet<V> = if targets.is_empty() {
        BTreeSet::new()
    } else {
        m.query(e, FRONTEND, "mailbox_rows", &[acct(), ids(&targets)])
            .into_iter()
            .map(|r| r[0].clone())
            .collect()
    };
    let mut results = vec![];
    let mut changed = vec![];
    let (mut seen_add, mut seen_del, mut flag_add, mut flag_del) = (vec![], vec![], vec![], vec![]);
    let mut adds: BTreeMap<u8, Vec<u8>> = BTreeMap::new();
    let mut removes: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut affected: BTreeSet<Vec<u8>> = BTreeSet::new();
    // An email whose `$seen` changes: its memberships after the moves.
    let mut held: BTreeMap<u8, u64> = BTreeMap::new();
    for &(email, seen, flagged, mailbox) in updates {
        if !exist.contains_key(&id(email)) {
            results.push(2);
            continue;
        }
        let mine = members.get(&id(email)).cloned().unwrap_or_default();
        let mut moved = false;
        if let Some(target) = mailbox {
            if !boxes.contains(&id(target)) {
                results.push(3);
                continue;
            }
            let present = mine.contains(&id(target));
            if mine.len() != 1 || !present {
                moved = true;
                if !present {
                    adds.entry(target).or_default().push(email);
                    affected.insert(vec![target; 16]);
                }
                for b in mine.iter().filter(|b| **b != id(target)) {
                    removes.entry(b.by().to_vec()).or_default().push(email);
                    affected.insert(b.by().to_vec());
                }
            }
        }
        results.push(1);
        let seen = seen.filter(|v| *v != has(email, "$seen"));
        let flagged = flagged.filter(|v| *v != has(email, "$flagged"));
        if seen.is_some() {
            for b in &mine {
                affected.insert(b.by().to_vec());
            }
            held.insert(email, if moved { 1 } else { mine.len() as u64 });
        }
        match seen {
            Some(true) => seen_add.push(email),
            Some(false) => seen_del.push(email),
            None => {}
        }
        match flagged {
            Some(true) => flag_add.push(email),
            Some(false) => flag_del.push(email),
            None => {}
        }
        if seen.is_some() || flagged.is_some() || moved {
            changed.push(email);
        }
    }
    let advance = !changed.is_empty();
    let next = old + u64::from(advance);
    let mut calls: Vec<(&'static str, Vec<A>)> = vec![(
        "publish_begin",
        vec![
            acct(),
            u(old),
            a(V::B(advance)),
            u(generation),
            a(version),
            a(id(device)),
        ],
    )];
    let mut fit = crate::fit::FlagBatch::default();
    if advance {
        calls.push(("emails_touch", vec![acct(), u(next), ids(&changed)]));
        // The membership calls, then the keyword calls, as
        // publish_record orders its statements.
        for (b, emails) in &removes {
            calls.push((
                "memberships_remove",
                vec![acct(), u(next), a(V::By(b.clone())), ids(emails)],
            ));
        }
        for (b, emails) in &adds {
            calls.push((
                "memberships_add",
                vec![acct(), u(next), a(id(*b)), ids(emails)],
            ));
        }
        for (keyword, set, add) in [
            ("$seen", &seen_del, false),
            ("$seen", &seen_add, true),
            ("$flagged", &flag_del, false),
            ("$flagged", &flag_add, true),
        ] {
            let name = if add {
                "keywords_add"
            } else {
                "keywords_remove"
            };
            // `$seen`'s calls filled in id order to 1,023 memberships.
            let mut part: Vec<u8> = vec![];
            let mut sum = 0;
            let mut sorted = set.clone();
            sorted.sort_unstable();
            for x in sorted {
                let n = if keyword == "$seen" { held[&x] } else { 0 };
                if sum + n > crate::fit::KEYWORD_CALL_MEMBERSHIPS {
                    calls.push((name, vec![acct(), u(next), s(keyword), ids(&part)]));
                    fit.keyword_calls += 1;
                    (part, sum) = (vec![], 0);
                }
                part.push(x);
                sum += n;
            }
            if !part.is_empty() {
                calls.push((name, vec![acct(), u(next), s(keyword), ids(&part)]));
                fit.keyword_calls += 1;
            }
        }
        fit.changed = changed.len() as u64;
        fit.keyword_rows = [&seen_del, &seen_add, &flag_del, &flag_add]
            .iter()
            .map(|x| x.len() as u64)
            .sum();
        fit.seen_memberships = held.values().sum();
        fit.removed = removes.values().map(|x| x.len() as u64).sum();
        fit.added = adds.values().map(|x| x.len() as u64).sum();
        fit.mailboxes = affected.len() as u64;
        fit.mailboxes_left = removes.len() as u64;
        fit.mailboxes_gained = adds.len() as u64;
        if !affected.is_empty() {
            let list = A::Arr(affected.iter().map(|b| V::By(b.clone())).collect());
            calls.push((
                "mailboxes_touch",
                vec![acct(), u(next), u(changed.len() as u64), list],
            ));
        }
    }
    calls.push((
        "flag_receipt_add",
        vec![
            acct(),
            u(next),
            a(id(op)),
            a(digest.clone()),
            u(old),
            a(V::By(results.clone())),
        ],
    ));
    Planned {
        results,
        calls,
        receipt: None,
        digest,
        fit,
    }
}

/// The batch of the flag tests, and what publish_record answers it on
/// the fixture: email 1 unseen and flagged, 2 seen and moved Inbox to
/// Archive, 99 missing, 3 moved from Inbox and Archive to Empty, 4 to
/// a mailbox that does not exist, 5 seen.
const BATCH: &[Update] = &[
    (1, Some(false), Some(true), None),
    (2, Some(true), None, Some(ARCHIVE)),
    (99, Some(true), None, None),
    (3, None, None, Some(EMPTY)),
    (4, None, None, Some(77)),
    (5, Some(true), None, None),
];

fn dumps(m: &mut Mta<'_>, e: &Eng<'_>) -> Vec<Vec<Vec<V>>> {
    let acct = [a(id(ACCOUNT))];
    vec![
        m.query(e, OWNER, "account_state", &acct),
        m.query(e, OWNER, "dump_changes", &acct),
        m.query(e, OWNER, "dump_memberships", &acct),
        m.query(e, OWNER, "dump_keywords", &acct),
        m.query(e, OWNER, "dump_emails", &acct),
        m.query(e, OWNER, "mailbox_list", &acct),
        m.query(e, OWNER, "dump_flag_receipts", &acct),
    ]
}

#[test]
fn flag_publication_writes_what_postgres_writes() {
    with_fixture(|m, _, e, _| {
        let p = plan_flags(m, e, DEVICE, 1, BATCH);
        // publish_record's results bytes: Updated 1, NotFound 2,
        // InvalidMailbox 3.
        assert_eq!(p.results, [1, 1, 2, 1, 3, 1]);
        let rows = ok(m.txn(e, FRONTEND, &p.calls));
        assert_eq!(rows, [vec![V::U(11)]], "the new sequence");
        let acct = [a(id(ACCOUNT))];
        assert_eq!(
            m.query(e, OWNER, "account_state", &acct),
            [vec![V::U(11), V::U(0)]]
        );
        // changes: the emails in update order from 0, kind 3 action 2;
        // then the affected mailboxes in id order from 4, kind 1.
        let ch =
            |op: u64, kind: u64, obj: u8| vec![V::U(11), V::U(op), V::U(kind), V::U(2), id(obj)];
        assert_eq!(
            m.query(e, OWNER, "dump_changes", &acct),
            [
                ch(0, 3, 1),
                ch(1, 3, 2),
                ch(2, 3, 3),
                ch(3, 3, 5),
                ch(4, 1, INBOX),
                ch(5, 1, ARCHIVE),
                ch(6, 1, DRAFTS),
                ch(7, 1, EMPTY),
            ]
        );
        let mb = |email: u8, b: u8, c: u64| vec![id(email), id(b), V::U(c)];
        assert_eq!(
            m.query(e, OWNER, "dump_memberships", &acct),
            [
                mb(1, INBOX, 2),
                mb(2, ARCHIVE, 11),
                mb(3, EMPTY, 11),
                mb(4, ARCHIVE, 5),
                mb(5, DRAFTS, 6),
                mb(6, ARCHIVE, 7),
            ]
        );
        let kw = |email: u8, k: &str, c: u64| vec![id(email), txt(k), V::U(c)];
        assert_eq!(
            m.query(e, OWNER, "dump_keywords", &acct),
            [
                kw(1, "$flagged", 11),
                kw(2, "$seen", 11),
                kw(3, "$seen", 8),
                kw(5, "$draft", 8),
                kw(5, "$seen", 11),
                kw(6, "$flagged", 8),
            ]
        );
        let em = |email: u8, c: u64| vec![id(email), V::U(c)];
        assert_eq!(
            m.query(e, OWNER, "dump_emails", &acct),
            [
                em(1, 11),
                em(2, 11),
                em(3, 11),
                em(4, 5),
                em(5, 11),
                em(6, 7)
            ]
        );
        let changed: Vec<V> = m
            .query(e, OWNER, "mailbox_list", &acct)
            .into_iter()
            .map(|r| r[6].clone())
            .collect();
        assert_eq!(changed, [V::U(11), V::U(11), V::U(11), V::U(11)]);

        // Its receipt: receipt() and inspect_batch read the old and new
        // sequence and the results by the operation.
        let receipt = vec![
            p.digest.clone(),
            V::U(10),
            V::U(11),
            V::By(vec![1, 1, 2, 1, 3, 1]),
        ];
        let op = |n: u8| [a(id(ACCOUNT)), a(id(n))];
        assert_eq!(
            m.query(e, OWNER, "flag_receipt", &op(1)),
            std::slice::from_ref(&receipt)
        );
        // The operation again is answered from it, whatever the role or
        // op id of the Txn that wrote it; td-mta refuses another
        // digest (Conflict).
        let resent = plan_flags(m, e, DEVICE, 1, BATCH);
        assert_eq!(resent.receipt, Some(receipt));
        assert!(resent.calls.is_empty());
        let other = plan_flags(m, e, DEVICE, 1, &BATCH[..1]);
        assert_ne!(Some(&other.digest), other.receipt.as_ref().map(|r| &r[0]));
        // The same batch under a new operation changes nothing: the
        // sequence stays, and only its receipt is written, at
        // PostgreSQL's next == old.
        let before = dumps(m, e);
        let again = plan_flags(m, e, DEVICE, 2, BATCH);
        assert_eq!(again.results, [1, 1, 2, 1, 3, 1]);
        let names: Vec<&str> = again.calls.iter().map(|c| c.0).collect();
        assert_eq!(names, ["publish_begin", "flag_receipt_add"]);
        assert_eq!(ok(m.txn(e, FRONTEND, &again.calls)), [vec![V::U(11)]]);
        let after = dumps(m, e);
        assert_eq!(after[..6], before[..6]);
        assert_eq!(
            m.query(e, OWNER, "flag_receipt", &op(2)),
            [vec![
                again.digest,
                V::U(11),
                V::U(11),
                V::By(vec![1, 1, 2, 1, 3, 1])
            ]]
        );
    });
}

/// td-mta's largest flag batch, MAX_UPDATES 256 updates over
/// MAX_MAILBOXES 256 affected mailboxes (postgres_email_set.rs:594-597),
/// as one Txn with one sequence advance: each update moves its email
/// from one of 256 mailboxes to the next, so that every mailbox loses
/// an email and gains one, and sets or clears `$seen` or `$flagged`.
/// That is publish_begin, emails_touch, 256 memberships_remove and 256
/// memberships_add calls, four keyword calls, mailboxes_touch and
/// flag_receipt_add: 520 calls, td-db's most, and 3,394 rows by
/// td-mta's fit (fit.rs). One call more is not a Txn a client sends.
#[test]
fn the_largest_flag_batch_is_one_txn() {
    with_fixture(|m, db, e, _| {
        const N: usize = 256;
        let acct = || a(id(ACCOUNT));
        let tagged = |tag: u8, i: usize| {
            let mut v = vec![tag; 16];
            v[1] = i as u8;
            V::By(v)
        };
        let ring = |i: usize| tagged(0xB0, i % N);
        let mail = |i: usize| tagged(0xE0, i);
        let boxes: Vec<(&str, Vec<A>)> = (0..N)
            .map(|i| {
                let name = format!("Ring {i}");
                let args = vec![acct(), a(ring(i)), s(&name), null(), null(), u(1)];
                ("seed_mailbox", args)
            })
            .collect();
        ok(m.txn(e, OWNER, &boxes));
        let body = b"body";
        for chunk in (0..N).collect::<Vec<_>>().chunks(64) {
            let tk = upload(db, body);
            let up = [Upload {
                add: tk.add(),
                trigrams: None,
            }];
            let blob = V::Blob(td_db::checksum::sha256(body));
            let calls: Vec<(&str, Vec<A>)> = chunk
                .iter()
                .map(|&i| {
                    let args = vec![
                        acct(),
                        a(mail(i)),
                        a(id(60)),
                        t(1_000),
                        a(ring(i)),
                        a(blob.clone()),
                        u(9),
                    ];
                    ("seed_email", args)
                })
                .collect();
            ok(m.txn_op(e, OWNER, [0; 16], &calls, &up));
        }
        let words: Vec<(&str, Vec<A>)> = (0..N)
            .filter_map(|i| match i % 4 {
                2 => Some((i, "$seen")),
                3 => Some((i, "$flagged")),
                _ => None,
            })
            .map(|(i, k)| ("seed_keyword", vec![acct(), a(mail(i)), s(k), u(9)]))
            .collect();
        ok(m.txn(e, OWNER, &words));

        // The publication, as plan_flags builds it from the snapshot.
        let old = m.query(e, FRONTEND, "account_state", &[acct()])[0][0].u();
        let next = old + 1;
        let sel = m.query(e, FRONTEND, "selection_state", &[]);
        let emails = |r: usize| A::Arr((0..N).filter(|i| i % 4 == r).map(mail).collect());
        let mut calls: Vec<(&'static str, Vec<A>)> = vec![
            (
                "publish_begin",
                vec![
                    acct(),
                    u(old),
                    a(V::B(true)),
                    u(sel[0][0].u()),
                    a(sel[0][1].clone()),
                    a(id(DEVICE)),
                ],
            ),
            (
                "emails_touch",
                vec![acct(), u(next), A::Arr((0..N).map(mail).collect())],
            ),
        ];
        // The membership calls, then the keyword calls, as
        // publish_record orders its statements: a moved email's `$seen`
        // turns it in its target alone.
        for i in 0..N {
            calls.push((
                "memberships_remove",
                vec![acct(), u(next), a(ring(i)), A::Arr(vec![mail(i)])],
            ));
        }
        for i in 0..N {
            calls.push((
                "memberships_add",
                vec![acct(), u(next), a(ring(i + 1)), A::Arr(vec![mail(i)])],
            ));
        }
        calls.extend([
            (
                "keywords_remove",
                vec![acct(), u(next), s("$seen"), emails(2)],
            ),
            ("keywords_add", vec![acct(), u(next), s("$seen"), emails(0)]),
            (
                "keywords_remove",
                vec![acct(), u(next), s("$flagged"), emails(3)],
            ),
            (
                "keywords_add",
                vec![acct(), u(next), s("$flagged"), emails(1)],
            ),
        ]);
        calls.push((
            "mailboxes_touch",
            vec![
                acct(),
                u(next),
                u(N as u64),
                A::Arr((0..N).map(ring).collect()),
            ],
        ));
        calls.push((
            "flag_receipt_add",
            vec![
                acct(),
                u(next),
                a(id(1)),
                a(bytes(0xD1, 32)),
                u(old),
                a(V::By(vec![1; N])),
            ],
        ));
        assert_eq!(calls.len(), td_db_client::wire::CALLS_MAX);
        // td-mta's fit: 256 emails moved, 128 of them turning read or
        // unread in their target, 256 keyword rows.
        let fit = crate::fit::FlagBatch {
            changed: N as u64,
            keyword_rows: N as u64,
            seen_memberships: N as u64 / 2,
            removed: N as u64,
            added: N as u64,
            mailboxes: N as u64,
            keyword_calls: 4,
            mailboxes_left: N as u64,
            mailboxes_gained: N as u64,
        };
        assert_eq!((fit.rows(), fit.calls()), (Some(3_394), Some(520)));
        assert!(fit.fits());

        let before = dumps(m, e);
        let mut over = calls.clone();
        over.push(calls[1].clone());
        assert_eq!(
            m.txn(e, FRONTEND, &over),
            End::Other("NotSent(Range(\"calls\"))".into())
        );
        assert_eq!(dumps(m, e), before);

        assert_eq!(ok(m.txn(e, FRONTEND, &calls)), [vec![V::U(next)]]);
        let acct1 = [acct()];
        assert_eq!(
            m.query(e, OWNER, "account_state", &acct1),
            [vec![V::U(next), V::U(0)]]
        );
        let ringed = |r: &Vec<V>| r[0].by()[0] == 0xE0;
        let members: Vec<Vec<V>> = m
            .query(e, OWNER, "dump_memberships", &acct1)
            .into_iter()
            .filter(ringed)
            .collect();
        let moved: Vec<Vec<V>> = (0..N)
            .map(|i| vec![mail(i), ring(i + 1), V::U(next)])
            .collect();
        assert_eq!(members, moved);
        let words: Vec<Vec<V>> = m
            .query(e, OWNER, "dump_keywords", &acct1)
            .into_iter()
            .filter(ringed)
            .collect();
        let set: Vec<Vec<V>> = (0..N)
            .filter_map(|i| match i % 4 {
                0 => Some(vec![mail(i), txt("$seen"), V::U(next)]),
                1 => Some(vec![mail(i), txt("$flagged"), V::U(next)]),
                _ => None,
            })
            .collect();
        assert_eq!(words, set);
        // A change an email in update order, then one a mailbox in id
        // order, all at `next`.
        let mut want: Vec<Vec<V>> = (0..N)
            .map(|i| vec![V::U(next), V::U(i as u64), V::U(3), V::U(2), mail(i)])
            .collect();
        want.extend((0..N).map(|i| {
            let op = (N + i) as u64;
            vec![V::U(next), V::U(op), V::U(1), V::U(2), ring(i)]
        }));
        assert_eq!(m.query(e, OWNER, "dump_changes", &acct1), want);
        super::counters::assert_counted(m, e, &id(ACCOUNT), "the largest batch");
        assert_eq!(
            m.query(e, OWNER, "flag_receipt", &[acct(), a(id(1))]),
            [vec![
                bytes(0xD1, 32),
                V::U(old),
                V::U(next),
                V::By(vec![1; N])
            ]]
        );
    });
}

/// The mailbox counts make a flag batch's row writes depend on its
/// emails' memberships, and td-mta's fit (fit.rs) holds a batch to one
/// Txn: 16 unread emails holding 3,783 memberships over 256 mailboxes,
/// `$seen` set on all of them, are 8,192 rows by the fit and commit,
/// as does clearing it; one membership more is refused by the fit; and
/// 16 emails in each of 256 mailboxes, which td-mta must refuse
/// Capacity, end Budget when sent, their `$seen` calls split as the fit
/// splits them.
#[test]
fn a_flag_batch_fits_one_txn_by_its_memberships() {
    with_fixture(|m, db, e, _| {
        let acct = || a(id(ACCOUNT));
        let ring: Vec<V> = (0..252u8)
            .map(|i| {
                let mut v = vec![0xB0; 16];
                v[1] = i;
                V::By(v)
            })
            .collect();
        let boxes: Vec<(&str, Vec<A>)> = ring
            .iter()
            .map(|b| {
                let args = vec![acct(), a(b.clone()), s("Ring"), null(), null(), u(1)];
                ("seed_mailbox", args)
            })
            .collect();
        ok(m.txn(e, OWNER, &boxes));
        let mut all: Vec<V> = [INBOX, ARCHIVE, DRAFTS, EMPTY].map(id).to_vec();
        all.extend(ring);
        // Email k's j-th mailbox; it is seeded into its 0th.
        let mailbox = |k: usize, j: usize| all[(13 * k + j) % all.len()].clone();
        let mails: Vec<u8> = (0x40..0x50).collect();
        let body = b"body";
        let tk = upload(db, body);
        let up = [Upload {
            add: tk.add(),
            trigrams: None,
        }];
        let blob = V::Blob(td_db::checksum::sha256(body));
        let calls: Vec<(&str, Vec<A>)> = mails
            .iter()
            .enumerate()
            .map(|(k, &x)| {
                let args = vec![
                    acct(),
                    a(id(x)),
                    a(id(60)),
                    t(1_000),
                    a(mailbox(k, 0)),
                    a(blob.clone()),
                    u(9),
                ];
                ("seed_email", args)
            })
            .collect();
        ok(m.txn_op(e, OWNER, [0; 16], &calls, &up));
        // Memberships 1.. of email k up to `count(k)`, 256 calls a Txn.
        let file = |m: &mut Mta<'_>,
                    e: &mut Eng<'_>,
                    from: &dyn Fn(usize) -> usize,
                    to: &dyn Fn(usize) -> usize| {
            let calls: Vec<(&str, Vec<A>)> = mails
                .iter()
                .enumerate()
                .flat_map(|(k, &x)| (from(k)..to(k)).map(move |j| (k, x, j)))
                .map(|(k, x, j)| {
                    let args = vec![acct(), a(id(x)), a(mailbox(k, j)), u(9)];
                    ("seed_membership", args)
                })
                .collect();
            for chunk in calls.chunks(256) {
                ok(m.txn(e, OWNER, chunk));
            }
        };
        // 3,783 memberships: seven emails in 237 mailboxes, nine in 236.
        let fitting = |k: usize| if k < 7 { 237 } else { 236 };
        file(m, e, &|_| 1, &fitting);
        let seen = |on: bool| -> Vec<Update> {
            mails.iter().map(|&x| (x, Some(on), None, None)).collect()
        };
        let fit = crate::fit::FlagBatch {
            changed: 16,
            keyword_rows: 16,
            seen_memberships: 3_783,
            mailboxes: 256,
            keyword_calls: 4,
            ..Default::default()
        };
        assert_eq!((fit.rows(), fit.calls()), (Some(8_192), Some(8)));
        for (op, on) in [(1, true), (2, false)] {
            let p = plan_flags(m, e, DEVICE, op, &seen(on));
            assert_eq!(p.fit, fit, "the fit's counts, $seen {on}");
            assert!(p.fit.fits());
            let names: Vec<&str> = p.calls.iter().map(|c| c.0).collect();
            let word = if on {
                "keywords_add"
            } else {
                "keywords_remove"
            };
            assert_eq!(names.iter().filter(|n| **n == word).count(), 4);
            ok(m.txn(e, FRONTEND, &p.calls));
            super::counters::assert_counted(m, e, &id(ACCOUNT), "the fitting batch");
        }
        // One membership more: 8,194 rows by the fit, refused Capacity.
        file(m, e, &fitting, &|k| fitting(k) + usize::from(k == 0));
        let p = plan_flags(m, e, DEVICE, 3, &seen(true));
        assert_eq!(p.fit.seen_memberships, 3_784);
        assert_eq!(p.fit.rows(), Some(8_194));
        assert!(!p.fit.fits());
        // Sixteen emails in each of 256 mailboxes: 4,096 memberships,
        // five `$seen` calls of three emails' 768 and a sixth of one
        // email's 256, 8,818 rows by the fit. Sent anyway, the Txn ends
        // Budget, nothing applied.
        file(m, e, &|k| fitting(k) + usize::from(k == 0), &|_| 256);
        let p = plan_flags(m, e, DEVICE, 3, &seen(true));
        assert_eq!(p.fit.seen_memberships, 4_096);
        assert_eq!((p.fit.rows(), p.fit.keyword_calls), (Some(8_818), 6));
        assert!(!p.fit.fits());
        let before = dumps(m, e);
        let end = m.txn(e, FRONTEND, &p.calls);
        assert!(
            matches!(&end, End::Other(o) if o.starts_with("Aborted(Budget {")),
            "{end:?}"
        );
        assert_eq!(dumps(m, e), before);
    });
}

#[test]
fn queued_foreign_keys_fit_both_server_limits() {
    use crate::fit::{DestroyBatch, FlagBatch, ForeignKeys, TXN_FK_BYTES, TXN_FK_CHECKS};
    assert_eq!(TXN_FK_CHECKS, td_db_server::exec::FK_CHECKS as u64);
    assert_eq!(TXN_FK_BYTES, td_db_server::exec::FK_BYTES as u64);
    let limit = ForeignKeys {
        checks: TXN_FK_CHECKS,
        bytes: TXN_FK_BYTES,
    };
    assert!(limit.fits());
    assert!(!ForeignKeys {
        checks: limit.checks + 1,
        ..limit
    }
    .fits());
    assert!(!ForeignKeys {
        bytes: limit.bytes + 1,
        ..limit
    }
    .fits());
    let flags = FlagBatch {
        changed: 256,
        added: 256,
        mailboxes: 256,
        keyword_rows: 512,
        ..Default::default()
    };
    assert_eq!(
        flags.foreign_keys().unwrap(),
        ForeignKeys {
            checks: 2817,
            bytes: 436272
        }
    );
    assert!(flags.fits());
    let destroy = DestroyBatch {
        emails: 256,
        mailboxes: 256,
        threads: 256,
        blobs: 256,
        ..Default::default()
    };
    assert_eq!(
        destroy.foreign_keys().unwrap(),
        ForeignKeys {
            checks: 2817,
            bytes: 164912
        }
    );
    assert!(destroy.fits());
    assert!(FlagBatch {
        added: u64::MAX,
        ..flags
    }
    .foreign_keys()
    .is_none());
    assert!(DestroyBatch {
        blobs: u64::MAX,
        ..destroy
    }
    .foreign_keys()
    .is_none());
}

#[test]
fn foreign_key_estimates_match_the_schema() {
    use crate::fit::{DestroyBatch, FlagBatch, ForeignKeys};
    let src = source();
    let sch = schema(&src);
    let plan = plans(&sch);
    // threads_settle plans both inserts into changes. The live and
    // dead paths are exclusive, so the fit reserves one per thread.
    for (name, checks) in [
        ("publish_begin", 0),
        ("emails_touch", 256),
        ("memberships_add", 256 * 5),
        ("memberships_remove", 0),
        ("keywords_add", 256 * 2),
        ("keywords_remove", 0),
        ("mailboxes_touch", 256),
        ("flag_receipt_add", 1),
        ("email_destroy", 16 * 5),
        ("email_destroy_wide", 5),
        ("threads_settle", 64 * 3),
        ("blobs_retire", 16 * 3),
    ] {
        let stmt = plan.statement(sch.statement(name).unwrap()).unwrap();
        assert_eq!(stmt.bounds.fk_checks, checks, "{name}");
    }
    let key = |id: u32| u64::from(sch.tables()[id as usize].key_max);
    let insert = |name| {
        let id = sch.table(name).unwrap();
        let checks = plan.tables()[id as usize].insert.fk_checks;
        let parents: Vec<_> = plan
            .foreign_keys()
            .iter()
            .filter(|f| f.child == id)
            .collect();
        assert_eq!(checks, parents.len() as u64, "{name}");
        ForeignKeys {
            checks,
            bytes: parents.iter().map(|f| key(id) + key(f.parent)).sum(),
        }
    };
    let delete = |name| {
        let id = sch.table(name).unwrap();
        let checks = plan.tables()[id as usize].delete.fk_checks;
        let children = plan
            .foreign_keys()
            .iter()
            .filter(|f| f.parent == id && f.cascade == 0)
            .count();
        for fk in sch
            .foreign_keys()
            .iter()
            .filter(|fk| fk.table == id && fk.cascade == 0)
        {
            for part in &sch.parts()[fk.columns.range()] {
                assert!(!sch.columns()[part.column as usize].nullable, "{name}");
            }
        }
        // Detect new checks in cascades too. A direct child prefix
        // encodes the same columns as the parent's primary key.
        assert_eq!(checks, children as u64, "{name}");
        ForeignKeys {
            checks,
            bytes: checks * 2 * key(id),
        }
    };
    for name in [
        "keywords",
        "memberships",
        "mailbox_threads",
        "thread_anchors",
        "smtp_receipt_recipients",
        "flag_receipts",
    ] {
        assert_eq!(delete(name).checks, 0, "{name}");
    }
    let total = |terms: &[(u64, ForeignKeys)]| ForeignKeys {
        checks: terms.iter().map(|(n, k)| n * k.checks).sum(),
        bytes: terms.iter().map(|(n, k)| n * k.bytes).sum(),
    };
    let base = insert("flag_receipts");
    let change = insert("changes");
    let flags = FlagBatch::default();
    let destroy = DestroyBatch::default();
    assert_eq!(flags.foreign_keys(), Some(base));
    assert_eq!(destroy.foreign_keys(), Some(base));
    assert_eq!(
        FlagBatch {
            keyword_rows: 1,
            ..flags
        }
        .foreign_keys(),
        Some(total(&[(1, base), (1, insert("keywords"))]))
    );
    assert_eq!(
        FlagBatch {
            changed: 1,
            mailboxes: 2,
            added: 1,
            ..flags
        }
        .foreign_keys(),
        Some(total(&[
            (1, base),
            (3, change),
            (1, insert("memberships")),
            (1, insert("mailbox_threads")),
            (1, insert("mailbox_counts"))
        ]))
    );
    assert_eq!(
        DestroyBatch {
            emails: 3,
            mailboxes: 4,
            threads: 2,
            blobs: 1,
            ..destroy
        }
        .foreign_keys(),
        Some(total(&[
            (1, base),
            (9, change),
            (3, delete("emails")),
            (2, delete("threads")),
            (1, delete("blobs"))
        ]))
    );
}

#[test]
fn flag_fit_reserves_the_full_keyword_keys() {
    use crate::fit::FlagBatch;
    // A 255-byte keyword has a 288-byte key. Two parent checks
    // retain it twice alongside 16 and 32 bytes of parent key.
    let batch = |keyword_rows| FlagBatch {
        keyword_rows,
        keyword_calls: 141,
        ..Default::default()
    };
    assert!(batch(840).fits());
    assert!(!batch(841).fits());
    with_fixture(|m, _, e, _| {
        let add = |n: usize, emails: &[u8]| {
            (
                "keywords_add",
                vec![a(id(ACCOUNT)), u(10), s(&format!("{n:0255}")), ids(emails)],
            )
        };
        let mut calls = vec![(
            "flag_receipt_add",
            vec![
                a(id(ACCOUNT)),
                u(10),
                a(id(9)),
                a(bytes(1, 32)),
                u(10),
                a(V::By(vec![])),
            ],
        )];
        calls.extend((0..140).map(|i| add(i, &[1, 2, 3, 4, 5, 6])));
        calls.push(add(140, &[1]));
        let before = dumps(m, e);
        let end = m.txn(e, FRONTEND, &calls);
        assert!(
            matches!(&end, End::Other(o) if o.starts_with("Aborted(Budget {")),
            "{end:?}"
        );
        assert_eq!(dumps(m, e), before);
        calls.pop();
        ok(m.txn(e, FRONTEND, &calls));
    });
}

/// The fit's sizes as fit.rs states them.
#[test]
fn flag_fit_sizes_are_fit_rs_s() {
    use crate::fit::{FlagBatch, TXN_CALLS, TXN_ROW_WRITES};
    assert_eq!(TXN_ROW_WRITES, td_db::txn::MAX_ROW_WRITES);
    assert_eq!(TXN_CALLS, td_db_client::wire::CALLS_MAX as u64);
    // 256 emails' `$seen`, no moves: 3,423 memberships fit, 3,424 not.
    let flip = |held| FlagBatch {
        changed: 256,
        keyword_rows: 256,
        seen_memberships: held,
        mailboxes: 256,
        keyword_calls: 4,
        ..Default::default()
    };
    assert!(flip(3_423).fits() && !flip(3_424).fits());
    // 256 emails each moved out of two mailboxes into a third, both
    // keywords changed: 4,930 rows.
    let moved = FlagBatch {
        changed: 256,
        keyword_rows: 512,
        seen_memberships: 256,
        removed: 512,
        added: 256,
        mailboxes: 256,
        keyword_calls: 4,
        mailboxes_left: 255,
        mailboxes_gained: 1,
    };
    assert_eq!(moved.rows(), Some(4_930));
    assert!(moved.fits());
    // Calls: four keyword and 512 membership calls fit, 513 not.
    let calls = |left| FlagBatch {
        keyword_calls: 4,
        mailboxes_left: left,
        mailboxes_gained: 256,
        ..Default::default()
    };
    assert!(calls(256).fits() && !calls(257).fits());
    // Nothing overflows.
    let huge = FlagBatch {
        removed: u64::MAX,
        ..Default::default()
    };
    assert_eq!(huge.rows(), None);
    assert!(!huge.fits());
}

fn receipt_op(n: u16) -> V {
    let mut v = vec![0xEE; 16];
    v[..2].copy_from_slice(&n.to_be_bytes());
    V::By(v)
}

#[test]
fn flag_receipts_sweep_one_page() {
    with_fixture(|m, _, e, _| {
        for (age, range) in [
            (60_000, 0..1024),
            (60_001, 1024..1088),
            (60_002, 1088..1089),
        ] {
            let ops = A::Arr(range.map(receipt_op).collect());
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "seed_flag_receipts",
                    vec![a(id(ACCOUNT)), t(NOW - age), ops],
                )],
            ));
        }
        let p = plan_flags(m, e, DEVICE, 1, BATCH);
        assert_eq!(ok(m.txn(e, FRONTEND, &p.calls)), [vec![V::U(11)]]);
        let left = m.all(e, OWNER, "dump_flag_receipts", &[a(id(ACCOUNT))]);
        assert_eq!(left.len(), 1026);
        let at = |age| left.iter().filter(|r| r[5] == V::T(NOW - age)).count();
        assert_eq!(at(60_000), 1024);
        assert_eq!(at(60_001), 1);
        assert_eq!(at(0), 1);
        let p = plan_flags(m, e, DEVICE, 2, BATCH);
        ok(m.txn(e, FRONTEND, &p.calls));
        let left = m.all(e, OWNER, "dump_flag_receipts", &[a(id(ACCOUNT))]);
        let at = |age| left.iter().filter(|r| r[5] == V::T(NOW - age)).count();
        assert_eq!(at(60_001), 0);
        assert_eq!(at(60_000), 1024);
    });
}

#[test]
fn sustained_flag_receipts_drain_tied_timestamps() {
    with_fixture(|m, _, e, clock| {
        let receipt = |n| {
            (
                "flag_receipt_add",
                vec![
                    a(id(ACCOUNT)),
                    u(10),
                    a(receipt_op(n)),
                    a(bytes(0xD1, 32)),
                    u(10),
                    a(V::By(vec![1])),
                ],
            )
        };
        for start in (0..2048).step_by(32) {
            let calls: Vec<_> = (start..start + 32).map(receipt).collect();
            ok(m.txn(e, FRONTEND, &calls));
        }
        clock.advance_ms(60_000);
        ok(m.txn(e, FRONTEND, &[receipt(2048)]));
        assert_eq!(
            m.all(e, OWNER, "dump_flag_receipts", &[a(id(ACCOUNT))])
                .len(),
            2049
        );
        clock.advance_ms(1);
        for n in 2049..2081 {
            ok(m.txn(e, FRONTEND, &[receipt(n)]));
        }
        let left = m.all(e, OWNER, "dump_flag_receipts", &[a(id(ACCOUNT))]);
        assert_eq!(left.len(), 33);
        assert!(left.iter().all(|r| r[5] != V::T(NOW)));
    });
}

/// flag_receipt_add ties `old` to `next` as receipt() requires on read
/// (new_sequence is old_sequence or one past it); another pair is
/// refused integrity. Its boundary: alone, without publish_begin, it
/// commits a receipt at the current sequence with no policy or device
/// guard, which td-mta's facade must not send (gap 11).
#[test]
fn a_flag_receipt_s_sequences_are_tied() {
    with_fixture(|m, _, e, _| {
        let acct = || a(id(ACCOUNT));
        let receipt = |op: u8, old: u64| {
            (
                "flag_receipt_add",
                vec![
                    acct(),
                    u(10),
                    a(id(op)),
                    a(bytes(0xD1, 32)),
                    u(old),
                    a(V::By(vec![1])),
                ],
            )
        };
        let before = dumps(m, e);
        for old in [3, 11] {
            assert_eq!(
                m.txn(e, FRONTEND, &[receipt(1, old)]),
                End::Refused(0, m.code("integrity")),
                "old {old}"
            );
        }
        assert_eq!(dumps(m, e), before);
        ok(m.txn(e, FRONTEND, &[receipt(1, 9)]));
        ok(m.txn(e, FRONTEND, &[receipt(2, 10)]));
        let rows = m.query(e, OWNER, "dump_flag_receipts", &[acct()]);
        let pairs: Vec<(V, V)> = rows.iter().map(|r| (r[2].clone(), r[3].clone())).collect();
        assert_eq!(pairs, [(V::U(9), V::U(10)), (V::U(10), V::U(10))]);
    });
}

#[test]
fn a_publication_s_guards_refuse_and_apply_nothing() {
    with_fixture(|m, _, e, _| {
        let stale = m.code("stale");
        let before = dumps(m, e);
        // Two publishers read one snapshot; the first commits, the
        // second's sequence guard refuses it, PostgreSQL's FOR UPDATE
        // wait and state compare.
        let first = plan_flags(m, e, DEVICE, 1, &[(1, Some(false), None, None)]);
        let second = plan_flags(m, e, DEVICE, 2, BATCH);
        ok(m.txn(e, FRONTEND, &first.calls));
        let after_first = dumps(m, e);
        assert_eq!(m.txn(e, FRONTEND, &second.calls), End::Refused(0, stale));
        assert_eq!(dumps(m, e), after_first);
        // From a fresh snapshot it commits at the next sequence.
        let retry = plan_flags(m, e, DEVICE, 2, BATCH);
        assert_eq!(ok(m.txn(e, FRONTEND, &retry.calls)), [vec![V::U(12)]]);
        assert_ne!(dumps(m, e), before);
    });
    with_fixture(|m, _, e, _| {
        let before = dumps(m, e);
        let p = plan_flags(m, e, DEVICE, 1, BATCH);
        // A revoked device: postgres_devices::authenticate's active test.
        let revoked = plan_flags(m, e, REVOKED, 1, BATCH);
        assert_eq!(
            m.txn(e, FRONTEND, &revoked.calls),
            End::Refused(0, m.code("unauthenticated"))
        );
        // A later call's guard refuses the whole Txn: publish_begin's
        // sequence advance is not applied either.
        let mut broken = p.calls.clone();
        broken.push((
            "keywords_remove",
            vec![a(id(ACCOUNT)), u(11), s("$seen"), ids(&[4])],
        ));
        let at = (broken.len() - 1) as u16;
        assert_eq!(
            m.txn(e, FRONTEND, &broken),
            End::Refused(at, m.code("integrity"))
        );
        // A write call without its publish_begin: the sequence it names
        // is not the account's.
        assert_eq!(
            m.txn(e, FRONTEND, &p.calls[1..]),
            End::Refused(0, m.code("stale"))
        );
        assert_eq!(dumps(m, e), before);
        // A selection changed since the snapshot: the FOR SHARE policy
        // compare.
        ok(m.txn(e, OWNER, &[("seed_select", vec![u(2)])]));
        assert_eq!(
            m.txn(e, FRONTEND, &p.calls),
            End::Refused(0, m.code("policy"))
        );
        assert_eq!(dumps(m, e), before);
    });
    // The boundary the statements cannot hold: a write call naming the
    // account's current sequence, without publish_begin, commits rows at
    // an already published state, the sequence not advancing. No state a
    // later call reads tells a publish_begin of its own Txn from an
    // earlier one's, so td-mta's facade must begin every write Txn with
    // publish_begin and pass its result as `next`. A td-db change that
    // closes this (td-db gaps, the commit message) turns this red.
    with_fixture(|m, _, e, _| {
        let acct = || a(id(ACCOUNT));
        let touch = [("emails_touch", vec![acct(), u(10), ids(&[1])])];
        assert_eq!(m.txn(e, FRONTEND, &touch), End::Committed(vec![]));
        assert_eq!(
            m.query(e, OWNER, "account_state", &[acct()])[0][0],
            V::U(10)
        );
        assert_eq!(
            m.query(e, OWNER, "dump_changes", &[acct()]),
            [vec![V::U(10), V::U(0), V::U(3), V::U(2), id(1)]]
        );
    });
    // The same boundary behind a publish_begin that does not advance:
    // only flag_receipt_add may follow one, and a write call that does
    // commits at the old sequence.
    with_fixture(|m, _, e, _| {
        let acct = || a(id(ACCOUNT));
        let calls = [
            (
                "publish_begin",
                vec![
                    acct(),
                    u(10),
                    a(V::B(false)),
                    u(1),
                    a(id(VERSION)),
                    a(id(DEVICE)),
                ],
            ),
            ("emails_touch", vec![acct(), u(10), ids(&[1])]),
        ];
        assert_eq!(
            m.txn(e, FRONTEND, &calls),
            End::Committed(vec![vec![V::U(10)]])
        );
        assert_eq!(
            m.query(e, OWNER, "account_state", &[acct()])[0][0],
            V::U(10)
        );
        assert_eq!(
            m.query(e, OWNER, "dump_changes", &[acct()]),
            [vec![V::U(10), V::U(0), V::U(3), V::U(2), id(1)]]
        );
    });
}

// ---- route owner claims -----------------------------------------------

const ROUTE: &str = "smtp";

fn dest() -> V {
    bytes(0xD0, 32)
}

/// A claimant's identity: boot and claim operation.
#[derive(Clone, Copy)]
struct Claimant {
    boot: u8,
    op: u8,
}

const A_: Claimant = Claimant {
    boot: 0xA1,
    op: 0xA2,
};
const B_: Claimant = Claimant {
    boot: 0xB1,
    op: 0xB2,
};

/// The owner row's generation in the snapshot, 0 for none.
fn old_generation(m: &mut Mta<'_>, e: &Eng<'_>, route: &str) -> u64 {
    m.query(e, RELAY, "route_owner", &[a(id(ACCOUNT)), s(route)])
        .first()
        .map_or(0, |r| r[0].u())
}

fn claim(route: &str, old: u64, c: Claimant) -> Vec<(&'static str, Vec<A>)> {
    vec![
        ("route_reclaim", vec![a(id(ACCOUNT))]),
        (
            "route_claim",
            vec![
                a(id(ACCOUNT)),
                s(route),
                a(dest()),
                u(old),
                a(id(c.boot)),
                a(id(c.op)),
                u(1),
                a(id(VERSION)),
            ],
        ),
    ]
}

fn renew(generation: u64, c: Claimant) -> Vec<(&'static str, Vec<A>)> {
    vec![(
        "route_renew",
        vec![
            a(id(ACCOUNT)),
            s(ROUTE),
            a(dest()),
            u(generation),
            a(id(c.boot)),
            a(id(c.op)),
            u(1),
            a(id(VERSION)),
        ],
    )]
}

fn release(generation: u64, c: Claimant) -> Vec<(&'static str, Vec<A>)> {
    vec![(
        "route_release",
        vec![
            a(id(ACCOUNT)),
            s(ROUTE),
            a(dest()),
            u(generation),
            a(id(c.boot)),
            a(id(c.op)),
        ],
    )]
}

fn grant(generation: u64, at: i64) -> Vec<Vec<V>> {
    vec![
        vec![V::B(false)],
        vec![V::U(generation), V::T(at), V::T(at + 30_000)],
    ]
}

#[test]
fn repeated_route_claims_need_no_mail_receipt_slots() {
    with_fixture(|m, _, e, _| {
        let request = |generation: u64| {
            let mut calls = claim(ROUTE, generation - 1, A_);
            let operation = receipt_op(generation as u16);
            calls[1].1[5] = a(operation.clone());
            let op: [u8; 16] = operation.by().try_into().unwrap();
            (op, calls)
        };
        for generation in 1..=1100_u64 {
            let (op, calls) = request(generation);
            assert_eq!(
                ok(m.txn_op(e, RELAY, op, &calls, &[])),
                grant(generation, NOW)
            );
            let mut done = release(generation, A_);
            done[0].1[5] = a(V::By(op.to_vec()));
            ok(m.txn(e, RELAY, &done));
        }
        for generation in [1, 1100] {
            let (op, calls) = request(generation);
            assert_eq!(
                m.txn_op(e, RELAY, op, &calls, &[]),
                End::Committed(grant(generation, NOW))
            );
        }
        assert_eq!(old_generation(m, e, ROUTE), 1100);
    });
}

#[test]
fn short_receipts_drain_while_new_operations_commit() {
    with_fixture(|m, _, e, clock| {
        let role = m.cat.roles()[usize::from(m.s.role(OWNER).unwrap())];
        let calls = [("route_receipts_expire", vec![a(id(ACCOUNT)), s(ROUTE)])];
        let op = |n: u128| n.to_be_bytes();
        let mut now = NOW as u64;
        m.expires_ms = crate::receipt_expiry_ms(now).unwrap();
        let mut first = 1;
        assert!(ok(m.txn_op(e, OWNER, op(first), &calls, &[])).is_empty());
        for _ in 0..3 {
            for n in first + 1..=first + 1024 {
                assert!(ok(m.txn_op(e, OWNER, op(n), &calls, &[])).is_empty());
            }
            // Three minutes to expiry, then an hour to settle.
            clock.advance_ms(3_780_000 - 1);
            assert!(!e.needs_maintenance().unwrap());
            clock.advance_ms(1);
            now += 3_780_000;
            assert!(e.needs_maintenance().unwrap());
            e.checkpoint().unwrap();
            let batch = e.maintain(&[]).unwrap();
            assert_eq!(batch.deleted, 1024);
            let expiry = m.expires_ms;
            assert_eq!(batch.horizon, expiry);
            assert!(batch.more);

            // Begin the next cohort before the previous one has drained.
            let next = first + 1025;
            m.expires_ms = crate::receipt_expiry_ms(now).unwrap();
            assert!(ok(m.txn_op(e, OWNER, op(next), &calls, &[])).is_empty());
            let last = e.maintain(&[]).unwrap();
            assert_eq!(last.deleted, 1);
            assert_eq!(last.horizon, expiry);
            assert_eq!(e.receipt_horizon().unwrap(), expiry);
            assert!(!last.more);
            assert!(!e.needs_maintenance().unwrap());
            for n in first..next {
                assert!(e.receipt(role, &op(n)).unwrap().is_none());
            }
            assert!(e.receipt(role, &op(next)).unwrap().is_some());
            first = next;
        }
    });
}

#[test]
fn a_short_expiry_does_not_shorten_a_resolve_fence() {
    use td_db::engine::{Abort, Outcome, Request, ResolveRequest};
    with_fixture(|m, _, e, clock| {
        let role = m.cat.roles()[usize::from(m.s.role(RELAY).unwrap())];
        let op_id = [0xAC; 16];
        let request = Request::Resolve(ResolveRequest {
            role,
            op_id,
            epoch: e.superblock().store_epoch,
            expires_ms: crate::receipt_expiry_ms(NOW as u64).unwrap(),
            holds: &|_| true,
        });
        let resolve = |e: &mut Eng<'_>| e.run_group(&[request]).unwrap().results()[0];
        assert_eq!(resolve(e), Outcome::Absent);
        let fence = e.receipt(role, &op_id).unwrap().unwrap();
        assert_eq!(fence.expires_ms, NOW as u64 + 86_400_000);
        clock.advance_ms(90_000_000 - 1);
        assert!(!e.needs_maintenance().unwrap());
        assert_eq!(resolve(e), Outcome::Aborted(Abort::Abandoned));
        clock.advance_ms(1);
        assert!(e.needs_maintenance().unwrap());
        assert_eq!(e.maintain(&[]).unwrap().deleted, 1);
        assert_eq!(resolve(e), Outcome::Forgotten);
    });
}

#[test]
fn a_short_operation_expiry_preserves_the_original_receipt() {
    with_fixture(|m, _, e, clock| {
        let calls = claim(ROUTE, 0, A_);
        let op = [0xA9; 16];
        let latest = u64::MAX - 180_000;
        assert_eq!(crate::receipt_expiry_ms(latest), Some(u64::MAX));
        assert_eq!(crate::receipt_expiry_ms(latest + 1), None);
        m.expires_ms = crate::receipt_expiry_ms(NOW as u64).unwrap();
        assert_eq!(m.expires_ms, NOW as u64 + 180_000);
        let done = End::Committed(grant(1, NOW));
        assert_eq!(m.txn_op(e, RELAY, op, &calls, &[]), done);
        clock.advance_ms(180_000);
        // At expiry the claim still runs and sees a stale generation.
        assert_eq!(
            m.txn_op(e, RELAY, [0xAB; 16], &calls, &[]),
            End::Refused(1, m.code("stale"))
        );
        clock.advance_ms(1);
        // A new operation cannot use the old expiry. The original
        // request still resolves through its retained receipt.
        assert_eq!(
            m.txn_op(e, RELAY, [0xAA; 16], &calls, &[]),
            End::Other("Aborted(Expired)".into())
        );
        assert_eq!(m.txn_op(e, RELAY, op, &calls, &[]), done);
        use td_db::engine::{Abort, Outcome, Request, ResolveRequest};
        let role = m.cat.roles()[usize::from(m.s.role(RELAY).unwrap())];
        let seq = e.receipt(role, &op).unwrap().unwrap().commit_seq;
        let epoch = e.superblock().store_epoch;
        let mut resolve = |expires_ms| {
            let request = Request::Resolve(ResolveRequest {
                role,
                epoch,
                op_id: op,
                expires_ms,
                holds: &|_| true,
            });
            e.run_group(&[request]).unwrap().results()[0]
        };
        assert_eq!(resolve(m.expires_ms), Outcome::Committed(seq));
        m.expires_ms += 1;
        assert_eq!(resolve(m.expires_ms), Outcome::Aborted(Abort::Mismatch));
        assert_eq!(
            m.txn_op(e, RELAY, op, &calls, &[]),
            End::Other("Aborted(Mismatch)".into())
        );
        assert_eq!(old_generation(m, e, ROUTE), 1);
    });
}

#[test]
fn route_claims_serialize_two_claimants() {
    with_fixture(|m, _, e, clock| {
        let code = |n: &str| m.code(n);
        let (stale, busy) = (code("stale"), code("busy"));
        // Both read the same snapshot: no owner.
        let old_a = old_generation(m, e, ROUTE);
        let old_b = old_generation(m, e, ROUTE);
        assert_eq!((old_a, old_b), (0, 0));
        let op_a = [0xA9; 16];
        let a_claim = claim(ROUTE, old_a, A_);
        assert_eq!(
            m.txn_op(e, RELAY, op_a, &a_claim, &[]),
            End::Committed(grant(1, NOW))
        );
        // B's claim from the same snapshot: the row it saw absent exists.
        assert_eq!(
            m.txn(e, RELAY, &claim(ROUTE, old_b, B_)),
            End::Refused(1, stale)
        );
        // B reads again: A's lease is live (expires_at > now): busy.
        let seen = old_generation(m, e, ROUTE);
        assert_eq!(seen, 1);
        assert_eq!(
            m.txn(e, RELAY, &claim(ROUTE, seen, B_)),
            End::Refused(1, busy)
        );
        // A resends its claim, say after a lost answer: the engine's
        // receipt answers the original grant and writes nothing.
        let owners = m.query(e, OWNER, "dump_owners", &[a(id(ACCOUNT))]);
        assert_eq!(
            m.txn_op(e, RELAY, op_a, &a_claim, &[]),
            End::Committed(grant(1, NOW))
        );
        assert_eq!(m.query(e, OWNER, "dump_owners", &[a(id(ACCOUNT))]), owners);
        // A renews within its lease.
        clock.advance_ms(10_000);
        assert_eq!(
            ok(m.txn(e, RELAY, &renew(1, A_))),
            [vec![V::T(NOW + 40_000)]]
        );
        // The lease runs out at expires_at exactly (PostgreSQL's busy
        // test is expiry > timestamp): B takes over with the next
        // generation.
        clock.advance_ms(30_000);
        let at = NOW + 40_000;
        // An expired lease does not renew: current(.., unexpired).
        assert_eq!(m.txn(e, RELAY, &renew(1, A_)), End::Refused(0, stale));
        assert_eq!(old_generation(m, e, ROUTE), 1);
        assert_eq!(ok(m.txn(e, RELAY, &claim(ROUTE, 1, B_))), grant(2, at));
        // A's renewal and release name a superseded claim: stale.
        assert_eq!(m.txn(e, RELAY, &renew(1, A_)), End::Refused(0, stale));
        assert_eq!(m.txn(e, RELAY, &release(1, A_)), End::Refused(0, stale));
        // A's original receipt still answers the historical grant.
        assert_eq!(
            m.txn_op(e, RELAY, op_a, &a_claim, &[]),
            End::Committed(grant(1, NOW))
        );
        // B renews, then releases; the released row keeps its
        // generation and its clock.
        clock.advance_ms(5_000);
        assert_eq!(
            ok(m.txn(e, RELAY, &renew(2, B_))),
            [vec![V::T(at + 35_000)]]
        );
        ok(m.txn(e, RELAY, &release(2, B_)));
        assert_eq!(
            m.query(e, OWNER, "dump_owners", &[a(id(ACCOUNT))]),
            [vec![
                txt(ROUTE),
                V::U(2),
                V::N,
                V::N,
                V::T(at + 5_000),
                V::N
            ]]
        );
        // Released, a renewal is stale (no lease) and a claim from the
        // snapshot takes generation 3 at once.
        assert_eq!(m.txn(e, RELAY, &renew(2, B_)), End::Refused(0, stale));
        assert_eq!(
            ok(m.txn(e, RELAY, &claim(ROUTE, 2, A_))),
            grant(3, at + 5_000)
        );
    });
}

#[test]
fn route_claims_reclaim_fence_and_count() {
    with_fixture(|m, _, e, clock| {
        let acct = a(id(ACCOUNT));
        // An expired owner of another route, and one whose clock is ahead
        // of the store's (a row converted from a faster clock).
        let owner = |route: &str, last: i64, expires: Option<i64>| {
            let lease = |b: u8| expires.map_or(null(), |_| a(id(b)));
            (
                "seed_owner",
                vec![
                    a(id(ACCOUNT)),
                    s(route),
                    a(dest()),
                    u(4),
                    lease(0xC1),
                    lease(0xC2),
                    t(last),
                    expires.map_or(null(), t),
                ],
            )
        };
        ok(m.txn(
            e,
            OWNER,
            &[
                owner("old", NOW - 50_000, Some(NOW - 1)),
                owner("skew", NOW + 60_000, None),
            ],
        ));
        // reclaim_abandoned fences the expired lease in the claim's Txn.
        assert_eq!(ok(m.txn(e, RELAY, &claim(ROUTE, 0, A_))), grant(1, NOW));
        let rows = m.query(e, OWNER, "dump_owners", std::slice::from_ref(&acct));
        assert_eq!(
            rows[0],
            vec![txt("old"), V::U(4), V::N, V::N, V::T(NOW - 50_000), V::N]
        );
        // current()'s clock test: now < last_clock.
        assert_eq!(
            m.txn(e, RELAY, &claim("skew", 4, B_)),
            End::Refused(1, m.code("clock"))
        );
        // A policy changed since the claim was prepared.
        ok(m.txn(e, OWNER, &[("seed_select", vec![u(2)])]));
        assert_eq!(
            m.txn(e, RELAY, &claim("new", 0, B_)),
            End::Refused(1, m.code("policy"))
        );
        ok(m.txn(e, OWNER, &[("seed_select", vec![u(1)])]));
        // Old configurations leave idle owner rows. They must not
        // prevent either a new claim or a reclaim of an existing row.
        let routes: Vec<V> = (0..1021).map(|n| txt(&format!("r{n:04}"))).collect();
        ok(m.txn(
            e,
            OWNER,
            &[("seed_owners", vec![acct.clone(), A::Arr(routes)])],
        ));
        assert_eq!(
            m.query(e, OWNER, "dump_owners", std::slice::from_ref(&acct))
                .len(),
            1024
        );
        assert_eq!(ok(m.txn(e, RELAY, &claim("new", 0, B_))), grant(1, NOW));
        clock.advance_ms(1);
        assert_eq!(
            ok(m.txn(e, RELAY, &claim("r0007", 1, B_))),
            grant(2, NOW + 1)
        );
        // The partial index has more than a page of expired leases.
        let leases: Vec<_> = (0..1024)
            .map(|n| owner(&format!("z{n:04}"), NOW, Some(NOW + 1)))
            .collect();
        for chunk in leases.chunks(256) {
            ok(m.txn(e, OWNER, chunk));
        }
        clock.advance_ms(30_001);
        // The first 64 expired leases do not include r0007. Take it
        // over anyway. The next 15 pages must leave the two later
        // expiries and the new live lease untouched.
        let mut expected = grant(3, NOW + 30_002);
        expected[0] = vec![V::B(true)];
        assert_eq!(ok(m.txn(e, RELAY, &claim("r0007", 2, A_))), expected);
        let reclaim = [("route_reclaim", vec![acct.clone()])];
        for _ in 0..15 {
            assert_eq!(ok(m.txn(e, RELAY, &reclaim)), [vec![V::B(true)]]);
        }
        let held = |m: &mut Mta<'_>, e: &Eng<'_>| {
            m.all(e, OWNER, "dump_owners", std::slice::from_ref(&acct))
                .into_iter()
                .filter(|row| row[2] != V::N)
                .map(|row| row[0].clone())
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(held(m, e), [txt(ROUTE), txt("new"), txt("r0007")].into());
        for _ in 0..2 {
            assert_eq!(ok(m.txn(e, RELAY, &reclaim)), [vec![V::B(false)]]);
            assert_eq!(held(m, e), [txt("r0007")].into());
        }
    });
}

// ---- the submission publication and its relay wake ---------------------

const SUBMISSION: u8 = 0x41;
const TRANSMITTED: u8 = 0x42;
const IDENTITY: u8 = 0x43;
const LIFETIME: i64 = 5 * 24 * 60 * 60 * 1000;

/// submission_publish's call at `next`.
fn publish_call(
    next: u64,
    submission: u8,
    blob: u8,
    body: &[u8],
    body_cap: u64,
) -> (&'static str, Vec<A>) {
    let len = body.len() as u64;
    (
        "submission_publish",
        vec![
            a(id(ACCOUNT)),
            u(next),
            a(id(submission)),
            a(id(1)),
            a(id(50)),
            a(id(IDENTITY)),
            a(id(blob)),
            a(V::Blob(td_db::checksum::sha256(body))),
            u(len),
            a(bytes(0x77, 32)),
            s("me@example.org"),
            s("default"),
            s(ROUTE),
            a(dest()),
            u(body_cap),
            u(100),
            u(1 << 30),
            u(100),
        ],
    )
}

/// A recipients_add call at `next` from ordinal `first`.
fn recipients_call(
    next: u64,
    submission: u8,
    first: u64,
    recipients: &[&str],
) -> (&'static str, Vec<A>) {
    (
        "recipients_add",
        vec![
            a(id(ACCOUNT)),
            u(next),
            a(id(submission)),
            u(first),
            A::Arr(recipients.iter().map(|r| txt(r)).collect()),
        ],
    )
}

/// publish()'s Txn: publish_begin, recipients_add 256 a call, and
/// submission_publish.
fn submit(
    old: u64,
    submission: u8,
    blob: u8,
    body: &[u8],
    body_cap: u64,
    recipients: &[&str],
) -> Vec<(&'static str, Vec<A>)> {
    let next = old + 1;
    let mut calls = vec![(
        "publish_begin",
        vec![
            a(id(ACCOUNT)),
            u(old),
            a(V::B(true)),
            u(1),
            a(id(VERSION)),
            a(id(DEVICE)),
        ],
    )];
    for (i, chunk) in recipients.chunks(256).enumerate() {
        calls.push(recipients_call(next, submission, i as u64 * 256, chunk));
    }
    calls.push(publish_call(next, submission, blob, body, body_cap));
    calls
}

#[test]
fn a_submission_publishes_its_rows_and_wakes_the_relay() {
    with_fixture(|m, db, e, _| {
        let acct = || a(id(ACCOUNT));
        ok(m.txn(
            e,
            OWNER,
            &[("seed_usage", vec![acct(), u(100), u(2), u(0), u(0)])],
        ));
        let body = b"From: me\r\n\r\nhello";
        let len = body.len() as u64;
        let tk = upload(db, body);
        let up = [Upload {
            add: tk.add(),
            trigrams: None,
        }];
        let calls = submit(
            10,
            SUBMISSION,
            TRANSMITTED,
            body,
            1 << 20,
            &["a@x.org", "b@y.org"],
        );
        let end = m.txn_op(e, FRONTEND, [0; 16], &calls, &up);
        assert_eq!(
            end,
            End::Committed(vec![vec![V::U(11)], vec![V::T(NOW), V::T(NOW + LIFETIME)]])
        );
        // publish()'s INSERTs, as PostgreSQL makes them.
        let sub = [acct(), a(id(SUBMISSION))];
        assert_eq!(
            m.query(e, OWNER, "dump_submission", &sub),
            [vec![
                id(1),
                id(50),
                id(IDENTITY),
                id(TRANSMITTED),
                txt("me@example.org"),
                V::T(NOW),
                V::T(NOW + LIFETIME),
                V::U(2),
                V::N,
                V::U(0),
                V::U(11),
            ]]
        );
        assert_eq!(
            m.query(e, OWNER, "dump_route", &sub),
            [vec![txt("default"), txt(ROUTE), dest()]]
        );
        let rcpt = |n: u64, addr: &str| {
            vec![
                V::U(n),
                txt(addr),
                V::U(1),
                V::B(false),
                V::U(0),
                V::U(0),
                V::T(NOW),
                V::U(0),
                txt(""),
                V::U(11),
            ]
        };
        assert_eq!(
            m.query(e, OWNER, "dump_recipients", &sub),
            [rcpt(0, "a@x.org"), rcpt(1, "b@y.org")]
        );
        assert_eq!(
            m.query(e, OWNER, "dump_changes", &[acct()]),
            [vec![V::U(11), V::U(0), V::U(5), V::U(1), id(SUBMISSION)]]
        );
        assert_eq!(
            m.query(e, FRONTEND, "account_usage", &[acct()]),
            [vec![V::U(100 + len), V::U(3), V::U(0), V::U(len), V::U(1)]]
        );
        assert_eq!(
            m.query(e, OWNER, "dump_blob", &[acct(), a(id(TRANSMITTED))]),
            [vec![
                V::U(len),
                V::T(NOW),
                V::U(11),
                V::Blob(td_db::checksum::sha256(body))
            ]]
        );
        // The wake: submission_publish alone notifies td_mta_relay, which
        // the server counts at commit and a relay's Wait sees.
        let relay = m.s.channel("td_mta_relay").unwrap();
        for (i, st) in m.s.statements().iter().enumerate() {
            let want = if m.s.text(st.name) == "submission_publish" {
                1 << relay
            } else {
                0
            };
            assert_eq!(st.notify, want, "statement {i}");
        }

        // The same submission id again: the used-id check.
        let tk = upload(db, body);
        let up = [Upload {
            add: tk.add(),
            trigrams: None,
        }];
        let again = submit(11, SUBMISSION, 0x44, body, 1 << 20, &["a@x.org"]);
        assert_eq!(
            m.txn_op(e, FRONTEND, [0; 16], &again, &up),
            End::Refused(1, m.code("conflict"))
        );
        // A body past the cap: admit()'s Quota.
        let over = submit(11, 0x45, 0x46, body, 100 + 2 * len - 1, &["a@x.org"]);
        assert_eq!(
            m.txn_op(e, FRONTEND, [0; 16], &over, &up),
            End::Refused(2, m.code("quota"))
        );
        let fits = submit(11, 0x45, 0x46, body, 100 + 2 * len, &["a@x.org"]);
        assert_eq!(
            m.txn_op(e, FRONTEND, [0; 16], &fits, &up),
            End::Committed(vec![vec![V::U(12)], vec![V::T(NOW), V::T(NOW + LIFETIME)]])
        );
    });
}

/// A submission's recipients are its publication's alone, and its
/// recipient_count is their rows: ordinals 0 to count - 1, as
/// publish()'s unnest .. WITH ORDINALITY wrote them.
#[test]
fn recipients_are_their_publication_s_and_counted() {
    with_fixture(|m, db, e, _| {
        let acct = || a(id(ACCOUNT));
        ok(m.txn(
            e,
            OWNER,
            &[("seed_usage", vec![acct(), u(100), u(2), u(0), u(0)])],
        ));
        let body = b"From: me\r\n\r\nhello";
        let tk = upload(db, body);
        let up = [Upload {
            add: tk.add(),
            trigrams: None,
        }];
        let owned: Vec<String> = (0..300).map(|n| format!("r{n}@x.org")).collect();
        let addrs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let calls = submit(10, SUBMISSION, TRANSMITTED, body, 1 << 20, &addrs);
        assert_eq!(calls.len(), 4);
        ok(m.txn_op(e, FRONTEND, [0; 16], &calls, &up));
        let sub = [acct(), a(id(SUBMISSION))];
        assert_eq!(m.query(e, OWNER, "dump_submission", &sub)[0][7], V::U(300));
        let rows = m.query(e, OWNER, "dump_recipients", &sub);
        let ordinals: Vec<u64> = rows.iter().map(|r| r[0].u()).collect();
        assert_eq!(ordinals, (0..300).collect::<Vec<u64>>());
        assert_eq!(rows[299][1], txt("r299@x.org"));
        let dumps_before = (
            m.query(e, OWNER, "dump_recipients", &sub),
            m.query(e, OWNER, "dump_changes", &[acct()]),
        );
        let unchanged = |m: &mut Mta<'_>, e: &Eng<'_>| {
            assert_eq!(
                (
                    m.query(e, OWNER, "dump_recipients", &sub),
                    m.query(e, OWNER, "dump_changes", &[acct()]),
                ),
                dumps_before
            );
        };

        // A recipient added to the published submission later, at the
        // account's sequence, with or without a publish_begin.
        let late = [recipients_call(11, SUBMISSION, 300, &["late@x.org"])];
        assert_eq!(
            m.txn(e, FRONTEND, &late),
            End::Refused(0, m.code("conflict"))
        );
        let late = [
            (
                "publish_begin",
                vec![
                    acct(),
                    u(11),
                    a(V::B(true)),
                    u(1),
                    a(id(VERSION)),
                    a(id(DEVICE)),
                ],
            ),
            recipients_call(12, SUBMISSION, 300, &["late@x.org"]),
        ];
        assert_eq!(
            m.txn(e, FRONTEND, &late),
            End::Refused(1, m.code("conflict"))
        );
        unchanged(m, e);

        // A new publication's recipients without its publish_begin.
        let bare = [
            recipients_call(12, 0x45, 0, &["a@x.org"]),
            publish_call(12, 0x45, 0x46, body, 1 << 20),
        ];
        // A fresh upload each Txn: a commit spends its ticket.
        let tk = upload(db, body);
        let up = [Upload {
            add: tk.add(),
            trigrams: None,
        }];
        assert_eq!(
            m.txn_op(e, FRONTEND, [0; 16], &bare, &up),
            End::Refused(0, m.code("stale"))
        );
        // A gap in the ordinals: 0, 1, then 3.
        let mut gap = submit(11, 0x45, 0x46, body, 1 << 20, &["a@x.org", "b@x.org"]);
        gap.insert(2, recipients_call(12, 0x45, 3, &["d@x.org"]));
        let tk = upload(db, body);
        let up = [Upload {
            add: tk.add(),
            trigrams: None,
        }];
        assert_eq!(
            m.txn_op(e, FRONTEND, [0; 16], &gap, &up),
            End::Refused(2, m.code("integrity"))
        );
        // No recipients: the submission's check refuses a count of 0.
        let none = submit(11, 0x45, 0x46, body, 1 << 20, &[]);
        // Code 0: a constraint, not a declared abort.
        let tk = upload(db, body);
        let up = [Upload {
            add: tk.add(),
            trigrams: None,
        }];
        assert_eq!(
            m.txn_op(e, FRONTEND, [0; 16], &none, &up),
            End::Refused(1, 0)
        );
        unchanged(m, e);
        assert_eq!(
            m.query(e, OWNER, "account_state", &[acct()])[0][0],
            V::U(11)
        );
    });
}

// ---- keyset email pages -------------------------------------------------

/// An email of the page tests: its id, received_at and one mailbox.
type Paged = (V, i64, u8);

/// Account 2's emails for the page tests: (email, received_at,
/// mailbox). Mailbox 0x40 holds b, d and f.
const PAGED: &[(u8, i64, u8)] = &[
    (0x21, 100, 0x41), // a
    (0x22, 200, 0x40), // b
    (0x23, 200, 0x41), // c
    (0x24, 200, 0x40), // d
    (0x25, 300, 0x41), // e
    (0x26, 50, 0x40),  // f
];

/// Account `account` at sequence 5, its mailboxes 0x40 and 0x41, and
/// `rows`, all in thread 0x30.
fn seed_paged(m: &mut Mta<'_>, db: &SDb<'_>, e: &mut Eng<'_>, account: u8, rows: &[Paged]) {
    ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(account)), u(5)])]));
    for b in [0x40, 0x41] {
        let args = vec![a(id(account)), a(id(b)), s("box"), null(), null(), u(1)];
        ok(m.txn(e, OWNER, &[("seed_mailbox", args)]));
    }
    let rows: Vec<_> = rows
        .iter()
        .map(|(x, r, b)| (account, x.clone(), 0x30, *r, *b, 1))
        .collect();
    seed_emails(m, db, e, &rows);
}

/// The rows each page holds: PostgreSQL's LIMIT 2.
const PAGE: usize = 2;

/// postgres_email_page_{asc,desc}.sql over `rows`, by hand: the
/// mailbox, `$5 <= received_at < $6`, ORDER BY received_at ASC or DESC
/// then id ASC, LIMIT 2 OFFSET 0, 2, 4 ..: each page's ids.
fn limit_offset(
    rows: &[Paged],
    desc: bool,
    mailbox: Option<u8>,
    since: Option<i64>,
    until: Option<i64>,
) -> Vec<Vec<V>> {
    let mut hits: Vec<&Paged> = rows
        .iter()
        .filter(|(_, at, b)| {
            mailbox.is_none_or(|m| m == *b)
                && since.is_none_or(|s| *at >= s)
                && until.is_none_or(|u| *at < u)
        })
        .collect();
    hits.sort_by(|x, y| {
        let at = if desc { y.1.cmp(&x.1) } else { x.1.cmp(&y.1) };
        at.then_with(|| x.0.by().cmp(y.0.by()))
    });
    hits.chunks(PAGE)
        .map(|c| c.iter().map(|r| r.0.clone()).collect())
        .collect()
}

/// td-mta's walk of those pages as keyset pages over `account`'s
/// emails, of which there are `count`: each page's ids.
#[allow(clippy::too_many_arguments)]
fn walk(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    account: u8,
    count: usize,
    desc: bool,
    mailbox: Option<u8>,
    since: Option<i64>,
    until: Option<i64>,
) -> Vec<Vec<V>> {
    let lower = since.unwrap_or(i64::MIN);
    let upper = until.map_or(i64::MAX, |u| u - 1);
    let suffix = if mailbox.is_some() { "_in" } else { "" };
    let mut args = |name: &str, rest: Vec<A>| -> Vec<Vec<V>> {
        let mut v = vec![a(id(account))];
        if let Some(b) = mailbox {
            v.push(a(id(b)));
        }
        v.extend(rest);
        let mut rows = m.all(e, FRONTEND, &format!("{name}{suffix}"), &v);
        rows.truncate(PAGE);
        rows
    };
    let mut pages = vec![];
    // The position past the last row: (received_at, id).
    let mut last: Option<(i64, Vec<u8>)> = None;
    loop {
        let rows = if desc {
            let mut rows = vec![];
            let top = match &last {
                None => upper,
                Some((at, after)) => {
                    rows = args("email_page_desc_tie", vec![t(*at), a(V::By(after.clone()))]);
                    at - 1
                }
            };
            if rows.len() < PAGE {
                rows.extend(args("email_page_desc", vec![t(top), t(lower)]));
            }
            rows.truncate(PAGE);
            rows
        } else {
            let (at, after) = match &last {
                None => (lower, vec![0; 16]),
                Some((at, after)) => match successor(after) {
                    Some(next) => (*at, next),
                    None => (at + 1, vec![0; 16]),
                },
            };
            args("email_page_asc", vec![t(at), a(V::By(after)), t(upper)])
        };
        if rows.is_empty() {
            return pages;
        }
        for r in &rows {
            assert!(r[1].t() >= lower && r[1].t() <= upper);
        }
        let end = rows.last().unwrap();
        last = Some((end[1].t(), end[0].by().to_vec()));
        pages.push(rows.iter().map(|r| r[0].clone()).collect());
        // A walk that repeats a row never ends: more pages than rows.
        assert!(pages.len() <= count, "{pages:?}");
    }
}

#[test]
fn keyset_pages_equal_limit_offset_pages() {
    with_fixture(|m, db, e, _| {
        let rows: Vec<Paged> = PAGED.iter().map(|&(x, r, b)| (id(x), r, b)).collect();
        seed_paged(m, db, e, 2, &rows);
        let pages = |ns: &[&[u8]]| -> Vec<Vec<V>> {
            ns.iter()
                .map(|p| p.iter().map(|&x| id(x)).collect())
                .collect()
        };
        let (a_, b, c, d, e_, f) = (0x21, 0x22, 0x23, 0x24, 0x25, 0x26);
        // The oracle itself. ORDER BY received_at ASC, id ASC: f a b c d
        // e; DESC, id ASC: e b c d a f; the mailbox 0x40: b d f.
        let all = limit_offset(&rows, false, None, None, None);
        assert_eq!(all, pages(&[&[f, a_], &[b, c], &[d, e_]]));
        let all = limit_offset(&rows, true, None, None, None);
        assert_eq!(all, pages(&[&[e_, b], &[c, d], &[a_, f]]));
        let inbox = limit_offset(&rows, true, Some(0x40), Some(51), Some(201));
        assert_eq!(inbox, pages(&[&[b, d]]));
        // Every filter the SQL takes: no mailbox, each mailbox and one
        // with none; $5 and $6 absent, and at and either side of each
        // received_at, $5 inclusive and $6 not.
        let ends = [
            None,
            Some(50),
            Some(51),
            Some(200),
            Some(201),
            Some(300),
            Some(301),
        ];
        for desc in [false, true] {
            for mailbox in [None, Some(0x40), Some(0x41), Some(0x42)] {
                for since in ends {
                    for until in ends {
                        assert_eq!(
                            walk(m, e, 2, rows.len(), desc, mailbox, since, until),
                            limit_offset(&rows, desc, mailbox, since, until),
                            "desc {desc} mailbox {mailbox:?} [{since:?}, {until:?})"
                        );
                    }
                }
            }
        }
        // A row's columns: e.id, e.received_at, e.changed, m.changed.
        let row = m.query(
            e,
            FRONTEND,
            "email_page_desc_in",
            &[a(id(2)), a(id(0x40)), t(i64::MAX), t(i64::MIN)],
        );
        assert_eq!(row[0], vec![id(b), V::T(200), V::U(1), V::U(1)]);
        let row = m.query(
            e,
            FRONTEND,
            "email_page_desc",
            &[a(id(2)), t(i64::MAX), t(i64::MIN)],
        );
        assert_eq!(row[0], vec![id(e_), V::T(300), V::U(1)]);
    });
}

/// A mailbox's pages are not ended by their limit of 256 rows: account
/// 3 has 300 emails in 0x41 received before 0x40's five and 300 after,
/// more than the limit ahead of the mailbox's first row in either
/// order, where a limit counting emails read would return none. They
/// are within one page's storage reads, so no page here is cut;
/// a_cut_mailbox_page_resumes_by_token cuts one.
#[test]
fn mailbox_pages_pass_emails_outside_the_mailbox() {
    with_fixture(|m, db, e, _| {
        let wide = |n: u16| {
            let mut v = vec![0x80; 16];
            v[..2].copy_from_slice(&n.to_be_bytes());
            V::By(v)
        };
        let mut rows = vec![];
        for n in 0..300u16 {
            rows.push((wide(n), i64::from(n), 0x41));
            rows.push((wide(1000 + n), 1000 + i64::from(n), 0x41));
        }
        for (n, at) in [(500, 500), (501, 500), (502, 600), (503, 700), (504, 700)] {
            rows.push((wide(n), at, 0x40));
        }
        seed_paged(m, db, e, 3, &rows);
        for desc in [false, true] {
            for (since, until) in [(None, None), (Some(500), Some(700)), (Some(0), Some(701))] {
                let want = limit_offset(&rows, desc, Some(0x40), since, until);
                assert!(!want.is_empty());
                assert_eq!(
                    walk(m, e, 3, rows.len(), desc, Some(0x40), since, until),
                    want,
                    "desc {desc} [{since:?}, {until:?})"
                );
            }
        }
    });
}

/// A mailbox page cut before its limit: 900 emails outside mailbox
/// 0x40 ahead of its three in each order. A page's 4,096 storage reads
/// (a get its tree's height, each email's membership probe one) cut it
/// well before its scan of 4,096, so it returns partial; resumed by its
/// token it returns every row.
#[test]
fn a_cut_mailbox_page_resumes_by_token() {
    with_fixture(|m, db, e, _| {
        let wide = |n: u16| {
            let mut v = vec![0x80; 16];
            v[..2].copy_from_slice(&n.to_be_bytes());
            V::By(v)
        };
        let mut rows = vec![];
        for n in 0..900u16 {
            rows.push((wide(n), i64::from(n), 0x41));
            rows.push((wide(2000 + n), 2000 + i64::from(n), 0x41));
        }
        for (n, at) in [(1000, 1000), (1001, 1000), (1002, 1100)] {
            rows.push((wide(n), at, 0x40));
        }
        seed_paged(m, db, e, 3, &rows);
        let walk = |m: &mut Mta<'_>, name: &str, rest: Vec<A>| {
            let mut args = vec![a(id(3)), a(id(0x40))];
            args.extend(rest);
            let (mut got, mut cuts) = (vec![], 0);
            let mut cont: Option<Vec<u8>> = None;
            loop {
                let (d, page, next) = m.page(e, FRONTEND, name, &args, cont.as_deref()).unwrap();
                got.extend(page.into_iter().map(|r| r[0].clone()));
                if !d.partial {
                    return (got, cuts);
                }
                cuts += 1;
                assert!(cuts <= rows.len(), "{name} never ends");
                cont = Some(next);
            }
        };
        let (asc, cuts) = walk(
            m,
            "email_page_asc_in",
            vec![t(i64::MIN), a(V::By(vec![0; 16])), t(i64::MAX)],
        );
        assert!(cuts >= 1, "the ascending page was not cut");
        assert_eq!(asc, [wide(1000), wide(1001), wide(1002)]);
        let (desc, cuts) = walk(m, "email_page_desc_in", vec![t(i64::MAX), t(i64::MIN)]);
        assert!(cuts >= 1, "the descending page was not cut");
        assert_eq!(desc, [wide(1002), wide(1000), wide(1001)]);
    });
}

// ---- array_agg and LATERAL prefixes -------------------------------------

#[test]
fn value_prefixes_equal_array_agg() {
    with_fixture(|m, db, e, _| {
        let acct = || a(id(ACCOUNT));
        for b in 14..20u8 {
            let args = vec![acct(), a(id(b)), s("more"), null(), null(), u(1)];
            ok(m.txn(e, OWNER, &[("seed_mailbox", args)]));
        }
        seed_emails(m, db, e, &[(ACCOUNT, id(7), 53, 500, INBOX, 9)]);
        let calls: Vec<(&str, Vec<A>)> = (11..20u8)
            .map(|b| ("seed_membership", vec![acct(), a(id(7)), a(id(b)), u(9)]))
            .collect();
        ok(m.txn(e, OWNER, &calls));
        let words = [
            "e", "d", "c", "b", "alpha", "a", "Zeta", "Beta", "$junk", "$flagged",
        ];
        let calls: Vec<(&str, Vec<A>)> = words
            .iter()
            .map(|k| ("seed_keyword", vec![acct(), a(id(1)), s(k), u(9)]))
            .collect();
        ok(m.txn(e, OWNER, &calls));

        // Window::read's mailboxes for (7, 2, 99): ORDER BY i.id, each
        // the first nine by mailbox id, 99 empty.
        let rows = m.query(
            e,
            FRONTEND,
            "email_mailbox_prefixes",
            &[acct(), ids(&[7, 2, 99])],
        );
        let mut grouped: BTreeMap<u8, Vec<(u8, u64, u64)>> =
            [(2, vec![]), (7, vec![]), (99, vec![])]
                .into_iter()
                .collect();
        for r in &rows {
            grouped
                .get_mut(&r[0].by()[0])
                .unwrap()
                .push((r[1].by()[0], r[2].u(), r[3].u()));
        }
        let mut want: BTreeMap<u8, Vec<(u8, u64, u64)>> = BTreeMap::new();
        want.insert(2, vec![(INBOX, 3, 1)]);
        want.insert(7, (10..19u8).map(|b| (b, 9, 1)).collect());
        want.insert(99, vec![]);
        assert_eq!(grouped, want);
        // An email's rows come in email order, as ORDER BY i.id.
        let order: Vec<u8> = rows.iter().map(|r| r[0].by()[0]).collect();
        assert!(order.windows(2).all(|w| w[0] <= w[1]));

        // Keywords: the first nine of eleven by COLLATE "C".
        let rows = m.query(
            e,
            FRONTEND,
            "email_keyword_prefixes",
            &[acct(), ids(&[1, 4])],
        );
        let got: Vec<(u8, String)> = rows
            .iter()
            .map(|r| {
                (
                    r[0].by()[0],
                    match &r[1] {
                        V::S(k) => k.clone(),
                        v => panic!("{v:?}"),
                    },
                )
            })
            .collect();
        let want: Vec<(u8, String)> = [
            "$flagged", "$junk", "$seen", "Beta", "Zeta", "a", "alpha", "b", "c",
        ]
        .iter()
        .map(|k| (1, k.to_string()))
        .collect();
        assert_eq!(got, want);
    });
}

// ---- imports by local object ----------------------------------------------

fn source_ref(account: &[u8], object: &[u8]) -> V {
    let mut buf = [0u8; 2 * (2 + 998)];
    let n = crate::map::source_ref_preimage(account, object, &mut buf).unwrap();
    V::By(td_db::checksum::sha256(&buf[..n]).to_vec())
}

#[test]
fn imports_are_found_by_digest_and_by_local_object() {
    with_fixture(|m, _, e, _| {
        let (i1, i2) = (0x50u8, 0x51u8);
        let sa = b"me@source.example";
        let row = |inst: u8, kind: u64, obj: &str, local: u8, hist: Option<u8>| {
            (
                "seed_import",
                vec![
                    a(id(ACCOUNT)),
                    a(id(inst)),
                    u(kind),
                    a(source_ref(sa, obj.as_bytes())),
                    a(V::By(sa.to_vec())),
                    a(V::By(obj.as_bytes().to_vec())),
                    a(id(local)),
                    hist.map_or(null(), |h| a(id(h))),
                    a(bytes(0x99, 32)),
                ],
            )
        };
        ok(m.txn(
            e,
            OWNER,
            &[
                row(i1, 1, "INBOX", INBOX, None),
                row(i1, 1, "INBOX/Sub", DRAFTS, None),
                row(i1, 1, "Other", ARCHIVE, None),
                row(i2, 1, "X", INBOX, None),
                row(i1, 3, "msg-1", 1, Some(0x60)),
            ],
        ));
        // postgres_imports' lookup by the pair, now by its digest, the
        // pair rechecked; a missing pair has no row. td-mta sorts by
        // source_object, folders.rs's ORDER BY.
        let refs = A::Arr(
            ["INBOX", "INBOX/Sub", "Missing"]
                .iter()
                .map(|o| source_ref(sa, o.as_bytes()))
                .collect(),
        );
        let mut rows = m.query(
            e,
            OWNER,
            "import_rows",
            &[a(id(ACCOUNT)), a(id(i1)), u(1), refs],
        );
        rows.sort_by(|x, y| x[2].cmp(&y[2]));
        let objs: Vec<(V, V, V, V)> = rows
            .iter()
            .map(|r| (r[1].clone(), r[2].clone(), r[3].clone(), r[4].clone()))
            .collect();
        assert_eq!(
            objs,
            [
                (
                    V::By(sa.to_vec()),
                    V::By(b"INBOX".to_vec()),
                    id(INBOX),
                    V::N
                ),
                (
                    V::By(sa.to_vec()),
                    V::By(b"INBOX/Sub".to_vec()),
                    id(DRAFTS),
                    V::N
                ),
            ]
        );
        // Every claim of Inbox and Drafts, in (local, instance) order.
        let claims = m.query(
            e,
            OWNER,
            "import_claims",
            &[a(id(ACCOUNT)), u(1), ids(&[INBOX, DRAFTS])],
        );
        let got: Vec<(u8, u8, Vec<u8>)> = claims
            .iter()
            .map(|r| (r[0].by()[0], r[1].by()[0], r[3].by().to_vec()))
            .collect();
        assert_eq!(
            got,
            [
                (INBOX, i1, b"INBOX".to_vec()),
                (INBOX, i2, b"X".to_vec()),
                (DRAFTS, i1, b"INBOX/Sub".to_vec()),
            ]
        );
        // folders.rs: NOT EXISTS(a .. same instance and source account,
        // a.local_object = i.local_object, another source_object) for
        // INBOX: true, I2's claim being another instance's.
        let other_object = claims.iter().any(|r| {
            r[0] == id(INBOX)
                && r[1] == id(i1)
                && r[2] == V::By(sa.to_vec())
                && r[3] != V::By(b"INBOX".to_vec())
        });
        assert!(!other_object);
        // mailbox_reconcile.rs: NOT EXISTS(.. local_object = m.id AND
        // (instance <> $3 OR account <> $4 OR object <> $5)) for Inbox
        // as (I1, INBOX): false, I2 claims it.
        let foreign = claims.iter().any(|r| {
            r[0] == id(INBOX)
                && (r[1] != id(i1)
                    || r[2] != V::By(sa.to_vec())
                    || r[3] != V::By(b"INBOX".to_vec()))
        });
        assert!(foreign);
        // mailbox.rs: EXISTS(.. I1, the account, local_object = Archive).
        let claimed = m.query(
            e,
            OWNER,
            "import_claims",
            &[a(id(ACCOUNT)), u(1), ids(&[ARCHIVE])],
        );
        assert!(claimed
            .iter()
            .any(|r| r[1] == id(i1) && r[2] == V::By(sa.to_vec())));
        // The kind is part of the path: an email import is not a folder's.
        assert!(m
            .query(
                e,
                OWNER,
                "import_claims",
                &[a(id(ACCOUNT)), u(1), ids(&[1])]
            )
            .is_empty());
        assert_eq!(
            m.query(
                e,
                OWNER,
                "import_claims",
                &[a(id(ACCOUNT)), u(3), ids(&[1])]
            )
            .len(),
            1
        );
    });
}

// ---- the statements and their grants --------------------------------------

/// statements.tdb's statements in order, each with its roles: the
/// landing's list, which a later landing extends.
const STATEMENTS: &[(&str, &str)] = &[
    (
        "account_state",
        "frontend receive relay migadu owner replica_publisher replica_reader",
    ),
    (
        "selection_state",
        "frontend receive relay migadu owner replica_reader",
    ),
    ("device_credential", "frontend owner replica_reader"),
    ("mailbox_list", "frontend owner replica_reader"),
    ("mailbox_count_list", "frontend owner replica_reader"),
    ("emails_changed", "frontend owner"),
    ("flag_keywords", "frontend owner"),
    ("email_memberships", "frontend owner replica_publisher"),
    ("mailbox_rows", "frontend owner"),
    ("publish_begin", "frontend owner"),
    ("flag_receipt", "frontend owner"),
    ("flag_receipt_add", "frontend owner"),
    ("emails_touch", "frontend owner"),
    ("keywords_add", "frontend owner"),
    ("keywords_remove", "frontend owner"),
    ("memberships_add", "frontend owner"),
    ("memberships_remove", "frontend owner"),
    (
        "mailboxes_touch",
        "frontend receive owner replica_publisher",
    ),
    ("route_owner", "relay migadu owner"),
    ("route_reclaim", "relay migadu owner"),
    ("route_claim", "relay migadu owner"),
    ("route_renew", "relay migadu owner"),
    ("route_release", "relay migadu owner"),
    ("submission_source", "frontend owner"),
    // migadu holds relay's grants, SELECT on account_usage among them.
    ("account_usage", "frontend receive relay migadu owner"),
    ("submission_publish", "frontend owner"),
    ("recipients_add", "frontend owner"),
    ("email_page_asc", "frontend owner replica_reader"),
    ("email_page_asc_in", "frontend owner replica_reader"),
    ("email_page_desc", "frontend owner replica_reader"),
    ("email_page_desc_tie", "frontend owner replica_reader"),
    ("email_page_desc_in", "frontend owner replica_reader"),
    ("email_page_desc_tie_in", "frontend owner replica_reader"),
    ("email_mailbox_prefixes", "frontend owner replica_reader"),
    ("email_keyword_prefixes", "frontend owner replica_reader"),
    ("import_rows", "owner"),
    ("import_claims", "owner"),
    ("search_candidate_blobs", "frontend owner replica_reader"),
    ("search_candidates", "frontend owner replica_reader"),
    ("search_candidates_in", "frontend owner replica_reader"),
    ("search_blob_emails", "frontend owner replica_reader"),
    ("search_blob_emails_in", "frontend owner replica_reader"),
    ("search_unprepared", "frontend owner replica_reader"),
    ("search_unprepared_in", "frontend owner replica_reader"),
    ("role_mailboxes", "frontend receive relay migadu owner"),
    ("receive_mailbox_names", "frontend receive owner"),
    ("thread_anchor", "frontend receive owner"),
    ("receive_deliver", "receive owner"),
    (
        "receive_summaries",
        "frontend receive owner replica_publisher",
    ),
    (
        "receive_interpretations",
        "frontend receive owner replica_publisher",
    ),
    ("receive_authentication", "receive owner"),
    ("receive_signature", "receive owner"),
    ("submission_due", "frontend relay migadu owner"),
    ("due_recipients", "frontend relay migadu owner"),
    ("attempt_row", "relay migadu owner"),
    ("attempt_claim", "relay migadu owner"),
    ("destroy_rows", "frontend owner"),
    ("email_keywords", "frontend owner"),
    ("email_anchors", "frontend owner"),
    ("thread_members", "frontend owner"),
    ("destroy_blob_emails", "frontend owner"),
    ("email_destroy", "frontend owner"),
    ("email_destroy_wide", "frontend owner"),
    ("blobs_retire", "frontend relay migadu owner"),
    ("threads_settle", "frontend owner replica_publisher"),
    ("mailbox_destroy_state", "frontend owner"),
    ("mailbox_destroy", "frontend owner"),
    ("change_page", "frontend relay migadu owner replica_reader"),
    ("change_history", "frontend relay migadu owner"),
    ("history_retire", "owner"),
    (
        "store_epoch",
        "frontend receive relay migadu acme owner replica_publisher replica_reader",
    ),
    ("store_install", "owner"),
    (
        "account_bootstrap",
        "frontend receive relay migadu owner replica_publisher replica_reader",
    ),
    ("account_create", "owner"),
    ("device_creation", "owner"),
    ("device_create", "owner"),
    ("device_revocation", "owner"),
    ("device_revoke", "owner"),
    ("device_list", "owner"),
    (
        "config_version",
        "frontend receive relay migadu owner replica_reader",
    ),
    ("config_version_add", "owner"),
    ("selection_receipt", "owner"),
    ("selection_publish", "owner"),
    ("material", "owner replica_reader"),
    ("material_add", "owner"),
    ("usage_blobs", "frontend relay migadu owner"),
    ("usage_submissions", "frontend relay migadu owner"),
    ("mailbox_roles", "frontend receive relay migadu owner"),
    ("audit_blobs", "frontend relay migadu owner"),
    ("email_metadata", "frontend owner replica_reader"),
    (
        "blob_read",
        "frontend relay migadu owner replica_publisher replica_reader",
    ),
    ("blob_lease", "frontend relay migadu owner replica_reader"),
    ("summary_rows", "frontend owner replica_reader"),
    ("search_descriptors", "frontend owner replica_reader"),
    ("interpretation", "frontend owner replica_reader"),
    ("email_mailboxes_after", "frontend owner replica_reader"),
    ("email_keywords_after", "frontend owner replica_reader"),
    ("email_authentications", "frontend owner replica_reader"),
    ("email_signatures", "frontend owner replica_reader"),
    ("email_total", "frontend owner replica_reader"),
    ("email_total_in", "frontend owner replica_reader"),
    (
        "thread_state",
        "frontend receive relay migadu owner replica_publisher replica_reader",
    ),
    ("thread_emails", "frontend owner replica_reader"),
    (
        "submission_row",
        "frontend relay migadu owner replica_reader",
    ),
    (
        "submission_page_asc",
        "frontend relay migadu owner replica_reader",
    ),
    (
        "submission_page_desc",
        "frontend relay migadu owner replica_reader",
    ),
    (
        "submission_page_desc_tie",
        "frontend relay migadu owner replica_reader",
    ),
    ("audit_emails", "frontend owner"),
    ("audit_receipt_recipients", "frontend owner"),
    ("audit_memberships", "frontend owner"),
    ("audit_keywords", "frontend owner"),
    ("audit_threads", "frontend receive relay migadu owner"),
    ("audit_anchors", "frontend receive owner"),
    ("audit_submissions", "frontend relay migadu owner"),
    ("audit_recipients", "frontend relay migadu owner"),
    ("audit_leases", "frontend relay migadu owner"),
    ("audit_imports", "owner"),
    ("filing_keywords", "frontend owner"),
    ("mailbox_receipt", "frontend owner"),
    ("mailbox_create", "frontend owner"),
    ("mailbox_receipt_add", "frontend owner"),
    ("draft_receipt", "frontend owner"),
    ("draft_attachments", "frontend relay migadu owner"),
    ("draft_create", "frontend owner"),
    ("draft_receipt_add", "frontend owner"),
    // 4d: the outbound queue.
    ("relay_hold", "relay migadu owner"),
    ("relay_begin", "relay migadu owner"),
    ("attempt_recipients", "frontend relay migadu owner"),
    ("envelope_submission", "frontend relay migadu owner"),
    ("envelope_recipients", "frontend relay migadu owner"),
    ("attempt_body", "frontend relay migadu owner"),
    ("attempt_phase_receipt", "relay migadu owner"),
    ("attempt_rcpt_receipt", "relay migadu owner"),
    ("attempt_command_receipt", "relay migadu owner"),
    ("attempt_acceptance_receipt", "relay migadu owner"),
    ("attempt_refusal_receipt", "relay migadu owner"),
    ("attempt_recovery_receipt", "relay migadu owner"),
    ("attempt_reservation", "relay migadu owner"),
    ("attempt_reserve", "relay migadu owner"),
    ("attempt_consume", "relay migadu owner"),
    ("recipient_settle", "relay migadu owner"),
    ("attempt_settle", "relay migadu owner"),
    ("attempt_phase_receipt_add", "relay migadu owner"),
    ("attempt_rcpt_receipt_add", "relay migadu owner"),
    ("attempt_command_receipt_add", "relay migadu owner"),
    ("attempt_acceptance_receipt_add", "relay migadu owner"),
    ("attempt_refusal_receipt_add", "relay migadu owner"),
    ("attempt_recovery_receipt_add", "relay migadu owner"),
    ("reclaim_candidates", "relay migadu owner"),
    ("attempts_reclaim", "relay migadu owner"),
    ("route_active_attempt", "frontend relay migadu owner"),
    ("abandoned_attempts", "frontend relay migadu owner"),
    ("release_canceled", "relay migadu owner"),
    ("route_health_state", "relay migadu owner"),
    ("route_health_receipt", "relay migadu owner"),
    ("route_health_keys", "relay migadu owner"),
    ("route_reserved", "relay migadu owner"),
    ("route_receipt_operations", "relay migadu owner"),
    ("route_health_hold", "relay migadu owner"),
    ("route_receipts_expire", "relay migadu owner"),
    ("route_repair_receipt_expire", "relay migadu owner"),
    ("route_health_fail", "relay migadu owner"),
    ("route_health_reset", "relay migadu owner"),
    ("route_health_repair", "relay migadu owner"),
    ("route_owner_page", "relay migadu owner"),
    ("route_owners_retire", "relay migadu owner"),
    ("route_health_retire", "relay migadu owner"),
    ("upload_receipt", "frontend owner"),
    ("expired_leases", "frontend relay migadu owner"),
    ("lease_reclaim", "frontend relay migadu owner"),
    ("upload_publish", "frontend owner"),
    ("upload_receipt_add", "frontend owner"),
    ("submission_receipt", "frontend owner"),
    ("submission_receipt_add", "frontend owner"),
    ("expiry_candidates", "frontend relay migadu owner"),
    ("expiry_candidates_tie", "frontend relay migadu owner"),
    ("expiry_progress", "relay migadu owner"),
    ("expiry_subset", "relay migadu owner"),
    ("expiry_recipients", "frontend relay migadu owner"),
    ("expiry_reserved", "frontend relay migadu owner"),
    ("submission_expire", "relay migadu owner"),
    ("expiry_receipt", "relay migadu owner"),
    ("expiry_receipt_stage", "relay migadu owner"),
    ("expiry_batch_publish", "relay migadu owner"),
    ("cancel_receipt", "frontend owner"),
    ("cancel_submission", "frontend relay migadu owner"),
    ("cancel_recipients", "frontend relay migadu owner"),
    ("submission_cancel", "frontend owner"),
    ("recipients_cancel", "frontend owner"),
    ("cancel_receipt_add", "frontend owner"),
    ("retention_candidates", "relay migadu owner"),
    ("submission_attempt_ids", "frontend relay migadu owner"),
    ("attempts_retire", "relay migadu owner"),
    ("submission_receipts_sweep", "relay migadu owner"),
    ("submission_retire", "relay migadu owner"),
    ("notice_candidates", "frontend relay migadu owner"),
    ("notice_recipients", "frontend relay migadu owner"),
    ("notice_publish", "relay migadu owner"),
    ("acme_slots", "acme owner"),
    ("acme_profile", "acme owner"),
    ("acme_claim", "acme owner"),
    ("acme_save", "acme owner"),
    ("acme_publish", "acme owner"),
    ("acme_active", "acme owner replica_reader"),
    ("acme_generations", "acme owner replica_reader"),
    ("service_certificate", "frontend receive relay migadu"),
    (
        "service_certificate_generations",
        "frontend receive relay migadu",
    ),
    ("service_material", "frontend receive relay migadu"),
    ("bindings_clear", "owner"),
    ("material_bindings_add", "owner"),
    ("certificate_bindings_add", "owner"),
    (
        "log_state",
        "frontend receive relay migadu owner replica_reader",
    ),
    ("log_page", "frontend receive relay migadu owner"),
    (
        "log_sweep",
        "frontend receive relay migadu owner replica_reader",
    ),
    (
        "log_record",
        "frontend receive relay migadu owner replica_reader",
    ),
    (
        "runtime_admission",
        "frontend receive relay migadu acme owner replica_publisher replica_reader",
    ),
    ("maintenance_enter", "owner"),
    ("blob_summaries_add", "frontend relay migadu owner"),
    ("blob_interpretation_add", "frontend relay migadu owner"),
    ("receive_notice", "receive owner"),
    ("recovery_active_devices", "owner"),
    ("recovery_accounts", "owner"),
    ("recovery_pending", "owner"),
    ("recovery_quarantine", "owner"),
    ("recovery_owners", "owner"),
    ("recovery_attempts", "owner"),
    ("recovery_account", "owner"),
    ("recovery_release", "owner"),
    ("capacity_accounts", "owner"),
    ("capacity_upload_receipts", "owner"),
    ("capacity_draft_receipts", "owner"),
    ("capacity_submission_receipts", "owner"),
    ("capacity_flag_receipts", "owner"),
    ("capacity_mailbox_create_receipts", "owner"),
    ("capacity_cancel_receipts", "owner"),
    ("capacity_mailboxes", "owner"),
    ("capacity_active_devices", "owner"),
    ("capacity_attempts", "owner"),
    ("capacity_route_owners", "owner"),
    ("capacity_reservations", "owner"),
    ("capacity_phase_receipts", "owner"),
    ("capacity_rcpt_receipts", "owner"),
    ("capacity_command_receipts", "owner"),
    ("capacity_acceptance_receipts", "owner"),
    ("capacity_refusal_receipts", "owner"),
    ("capacity_recovery_receipts", "owner"),
    ("capacity_expiry_receipts", "owner"),
    ("capacity_selection_receipts", "owner"),
    ("capacity_log_slots", "owner"),
    (
        "replica_source",
        "frontend receive relay migadu acme owner replica_publisher replica_reader",
    ),
    ("replica_source_bind", "owner"),
    ("replica_progress", "owner replica_publisher"),
    ("replica_pending", "owner replica_publisher"),
    (
        "replica_local_emails",
        "frontend receive relay migadu owner replica_publisher",
    ),
    ("replica_account_create", "owner"),
    ("replica_mailboxes", "frontend owner replica_publisher"),
    ("replica_mailbox_receipts", "owner replica_publisher"),
    ("replica_graph_begin", "owner replica_publisher"),
    ("replica_mailbox_put", "owner replica_publisher"),
    ("replica_mailbox_drop", "owner replica_publisher"),
    ("replica_mailbox_receipts_absent", "owner replica_publisher"),
    (
        "replica_mailbox_receipts_present",
        "owner replica_publisher",
    ),
    ("replica_advance", "owner replica_publisher"),
    ("replica_email_receipt", "owner replica_publisher"),
    ("replica_email", "frontend owner replica_publisher"),
    ("replica_blob_identity", "owner replica_publisher"),
    ("replica_apply_begin", "owner replica_publisher"),
    ("replica_mailboxes_held", "owner replica_publisher"),
    ("replica_email_put", "owner replica_publisher"),
    ("replica_keywords", "owner replica_publisher"),
    ("replica_email_remove", "owner replica_publisher"),
    ("replica_blob_add", "owner replica_publisher"),
    (
        "replica_inventory_upper",
        "frontend receive relay migadu owner replica_reader",
    ),
    (
        "replica_inventory_page",
        "frontend receive owner replica_reader",
    ),
    ("delivery_body", "frontend relay migadu owner"),
    ("blob_last", "frontend relay migadu owner"),
    ("blob_scrub_page", "frontend relay migadu owner"),
    ("backfill_blobs", "frontend relay migadu owner"),
    ("search_prepare_blobs", "frontend owner"),
    ("summary_put", "owner"),
    ("interpretation_put", "owner"),
    ("search_put", "owner"),
    ("search_drop", "owner"),
    ("route_open_submission", "frontend relay migadu owner"),
];

#[test]
fn the_statements_and_their_roles_are_pinned() {
    let b = budget();
    let sch = schema(crate::SCHEMA);
    let roles: Vec<&str> = sch.roles().iter().map(|r| sch.text(*r)).collect();
    assert_eq!(
        roles,
        [
            "frontend",
            "receive",
            "relay",
            "migadu",
            "acme",
            "owner",
            "replica_publisher",
            "replica_reader"
        ]
    );
    let got: Vec<(String, String)> = sch
        .statements()
        .iter()
        .map(|st| {
            let held: Vec<&str> = roles
                .iter()
                .enumerate()
                .filter(|(i, _)| st.roles & (1 << i) != 0)
                .map(|(_, r)| *r)
                .collect();
            (sch.text(st.name).to_string(), held.join(" "))
        })
        .collect();
    let want: Vec<(String, String)> = STATEMENTS
        .iter()
        .map(|(n, r)| (n.to_string(), r.to_string()))
        .collect();
    assert_eq!(got, want);
    // The plans' share of td-db's 4 MiB plan arena.
    let before = b.used();
    let _p = td_db_plan::Plans::new(&sch, &b).unwrap();
    let used = b.used() - before;
    assert!(used < 4 << 20, "{used}");
    // A loop ordinal fills these, so they are u32 (map::WIDENED).
    for (table, column) in [
        ("changes", "operation"),
        ("recipients", "ordinal"),
        ("smtp_receipt_recipients", "ordinal"),
        ("email_dkim_signatures", "ordinal"),
        ("blob_summary_fields", "ordinal"),
    ] {
        let t = &sch.tables()[sch.table(table).unwrap() as usize];
        let c = sch.columns()[t.columns.range()]
            .iter()
            .find(|c| sch.text(c.name) == column)
            .unwrap();
        assert_eq!(c.ty, td_db_types::Type::U32, "{table}.{column}");
    }
}

// ---- the aggregate decision, measured --------------------------------------

/// Mailbox counts at production's scale (PRODUCTION.md: about 33,000
/// stored messages): 33,000 emails in 20,000 threads, an Inbox of
/// 24,000, Archive 5,000, Sent 2,000, Trash 1,000, Junk 500, Drafts
/// 100 and 400 across 20 folders, 988 of them in a second mailbox;
/// 85% seen, 3% flagged, the drafts $draft. Reports the time and work
/// of the whole tally and of td-mta's fold; asserts the counts. Run
/// with `cargo test --release -- --ignored --nocapture
/// mailbox_counts_at_scale`.
#[test]
#[ignore = "a measurement: minutes in a debug build"]
fn mailbox_counts_at_scale() {
    use std::time::Instant;
    const EMAILS: u32 = 33_000;
    // The plan arena the schema takes, tables alone and with statements.
    for (what, text) in [
        ("mail.tdb", include_str!("../../mail.tdb")),
        ("SCHEMA", crate::SCHEMA),
    ] {
        let b = budget();
        let s = schema(text);
        let before = b.used();
        let p = td_db_plan::Plans::new(&s, &b).unwrap();
        eprintln!("plans of {what}: {} bytes", b.used() - before);
        drop(p);
    }
    let src = source();
    let sch = schema(&src);
    let p = plans(&sch);
    with_store_frames(320, 8192, |db, e, _| {
        let cat = bootstrap(e, &sch);
        let mut m = Mta::new(&sch, &p, &cat);
        let m = &mut m;
        ok(m.txn(
            e,
            OWNER,
            &[("seed_account", vec![a(id(ACCOUNT)), u(1_000_000)])],
        ));
        // Mailbox k: 0 Inbox, 1 Archive, 2 Sent, 3 Trash, 4 Junk, 5
        // Drafts, 6.. folders.
        let mbox = |k: u32| -> V { V::By([&[0xB0u8][..], &k.to_be_bytes(), &[0; 11]].concat()) };
        for k in 0..26 {
            let args = vec![a(id(ACCOUNT)), a(mbox(k)), s("box"), null(), null(), u(1)];
            ok(m.txn(e, OWNER, &[("seed_mailbox", args)]));
        }
        let home = |n: u32| match n {
            0..24_000 => 0,
            24_000..29_000 => 1,
            29_000..31_000 => 2,
            31_000..32_000 => 3,
            32_000..32_500 => 4,
            32_500..32_600 => 5,
            n => 6 + n % 20,
        };
        let email = |n: u32| -> V { V::By([&[0xE0u8][..], &n.to_be_bytes(), &[0; 11]].concat()) };
        let thread = |n: u32| -> V {
            V::By([&[0x70u8][..], &(n * 20 / 33).to_be_bytes(), &[0; 11]].concat())
        };
        let start = Instant::now();
        let body = b"body";
        let blob = V::Blob(td_db::checksum::sha256(body));
        let ns: Vec<u32> = (0..EMAILS).collect();
        for chunk in ns.chunks(64) {
            let tk = upload(db, body);
            let up = [Upload {
                add: tk.add(),
                trigrams: None,
            }];
            let calls: Vec<(&str, Vec<A>)> = chunk
                .iter()
                .map(|&n| {
                    let args = vec![
                        a(id(ACCOUNT)),
                        a(email(n)),
                        a(thread(n)),
                        t(i64::from(n)),
                        a(mbox(home(n))),
                        a(blob.clone()),
                        u(5),
                    ];
                    ("seed_email", args)
                })
                .collect();
            ok(m.txn_op(e, OWNER, [0; 16], &calls, &up));
        }
        let mut calls: Vec<(&str, Vec<A>)> = vec![];
        let flush = |m: &mut Mta<'_>, calls: &mut Vec<(&str, Vec<A>)>, e: &mut Eng<'_>| {
            if !calls.is_empty() {
                ok(m.txn(e, OWNER, calls));
                calls.clear();
            }
        };
        for n in 0..EMAILS {
            let kw = |k: &str| {
                (
                    "seed_keyword",
                    vec![a(id(ACCOUNT)), a(email(n)), s(k), u(5)],
                )
            };
            if home(n) == 5 {
                calls.push(kw("$draft"));
            } else if n % 20 < 17 {
                calls.push(kw("$seen"));
            }
            if n % 33 == 0 {
                calls.push(kw("$flagged"));
            }
            if n % 33 == 1 && n < 32_600 {
                calls.push((
                    "seed_membership",
                    vec![a(id(ACCOUNT)), a(email(n)), a(mbox(6 + n % 20)), u(5)],
                ));
            }
            if calls.len() >= 62 {
                flush(m, &mut calls, e);
            }
        }
        flush(m, &mut calls, e);
        eprintln!("load: {EMAILS} emails in {:?}", start.elapsed());

        let list = m.query(e, FRONTEND, "mailbox_list", &[a(id(ACCOUNT))]);
        let boxes: Vec<V> = list.iter().map(|r| r[0].clone()).collect();
        let seq = 1_000_000;
        let zero = || a(V::By(vec![0; 16]));
        let members_next = |l: &[V]| vec![a(l[1].clone()), a(V::By(successor(l[0].by()).unwrap()))];
        let words_next = |l: &[V]| {
            let V::S(k) = &l[1] else { panic!() };
            vec![a(l[0].clone()), s(&format!("{k}\u{1}"))]
        };
        let first = [a(id(ACCOUNT)), u(seq)];
        let mut runs: Vec<(
            std::time::Duration,
            std::time::Duration,
            Stats,
            Stats,
            Stats,
        )> = vec![];
        let mut last = None;
        for _ in 0..5 {
            // The two streams of statements.tdb, and td-mta's fold.
            let t0 = Instant::now();
            let (members, ms) = measure(
                m,
                e,
                "mailbox_tally",
                &first,
                vec![zero(), zero()],
                members_next,
            );
            let (words, ws) = measure(
                m,
                e,
                "keyword_tally",
                &[a(id(ACCOUNT))],
                vec![zero(), s("")],
                words_next,
            );
            let counts = fold(&boxes, &Tally { members, words }, seq);
            let two = t0.elapsed();
            // The one joined stream with exists lookups, for comparison.
            let t1 = Instant::now();
            let (joined, js) = measure(
                m,
                e,
                "tally_joined",
                &first,
                vec![zero(), zero()],
                members_next,
            );
            let folded = fold_members(
                &boxes,
                joined
                    .into_iter()
                    .map(|r| (r[0].clone(), r[2].clone(), !r[3].b() && !r[4].b(), r[5].b())),
            );
            let one = t1.elapsed();
            assert_eq!(folded, counts, "both designs count alike");
            runs.push((two, one, ms, ws, js));
            last = Some(counts);
        }
        runs.sort_by_key(|r| r.0);
        for (two, one, ms, ws, js) in &runs {
            eprintln!(
                "two streams {two:?}: memberships {ms:?}, keywords {ws:?}; joined {one:?}: {js:?}"
            );
        }
        let counts = last.unwrap();
        assert_eq!(
            counts.values().map(|c| c.0).sum::<u64>(),
            u64::from(EMAILS) + 988
        );
        let inbox = counts[&mbox(0)];
        // Inbox: 24,000 emails, every n % 20 >= 17 unseen; its threads
        // are n * 20 / 33 for n below 24,000.
        assert_eq!(inbox.0, 24_000);
        assert_eq!(inbox.1, 24_000 * 3 / 20);
        assert_eq!(inbox.2, 23_999 * 20 / 33 + 1);
        assert!(inbox.4);
        eprintln!("inbox {inbox:?}, drafts {:?}", counts[&mbox(5)]);
    });
}

/// A stream's pages and visits: (rows, pages, visits).
type Stats = (usize, u64, u64);

/// Every row of a keyset-paged query, as [`keyset`] reads it, with its
/// pages and visits.
fn measure(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    name: &str,
    first: &[A],
    start: Vec<A>,
    next: impl Fn(&[V]) -> Vec<A>,
) -> (Vec<Vec<V>>, Stats) {
    let (mut out, mut pages, mut work): (Vec<Vec<V>>, u64, u64) = (vec![], 0, 0);
    let mut position = start;
    loop {
        let mut args = first.to_vec();
        args.extend(position);
        let mut cont: Option<Vec<u8>> = None;
        let mut got = 0;
        loop {
            let (d, rows, token) = m.page(e, FRONTEND, name, &args, cont.as_deref()).unwrap();
            pages += 1;
            work += d.work;
            got += rows.len();
            out.extend(rows);
            if !d.partial {
                break;
            }
            cont = Some(token);
        }
        if got < 4096 {
            let n = out.len();
            return (out, (n, pages, work));
        }
        position = next(out.last().unwrap());
    }
}
