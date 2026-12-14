//! Slice 4f: the replica's statements (the source binding, an
//! account's initialization, the mailbox graph, page transitions, Email
//! effects, the local work read and the source's inventory), each held
//! to a model written from the PostgreSQL code it replaces
//! (postgres_replica_*, postgres_read_replication).

use super::exec::*;
use super::statements::*;
use std::collections::BTreeMap;
use td_db_server::exec::Upload;

const SEED7: &str = "
command s7_version(id bytes(16), content blob) for owner {
    insert config_versions (id, length, checksum, content)
        values ($id, 1,
            x'0000000000000000000000000000000000000000000000000000000000000000',
            $content);
    update config_selection set version_id = $id, generation = 1
        where singleton = true;
}
command s7_acme() for owner {
    insert acme_profiles (slot, profile, settings_hash, revision, owner,
            lease_until, state)
        values (0, 'default',
            x'0000000000000000000000000000000000000000000000000000000000000000',
            1, x'00000000000000000000000000000000', 0, x'01');
}
command s7_sequence(account bytes(16), sequence u64) for owner {
    update accounts set sequence = $sequence where id = $account;
}
command s7_counts(account bytes(16), emails u64, receipts u64) for owner {
    update replica_progress set email_count = $emails,
            receipt_count = $receipts
        where account = $account;
}
command s7_usage(account bytes(16), body u64, blobs u64) for owner {
    update account_usage set body_bytes = $body, blob_count = $blobs
        where account = $account;
}
command s7_lease(account bytes(16), blob bytes(16)) for owner {
    insert leases (account, blob_id, device_id, expires_at, uses, changed)
        values ($account, $blob, x'1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e', 0, 1, 1);
}
-- The seeds keep the mailbox counts as statements.tdb's statements do.
command s7_keywords(account bytes(16), email bytes(16), changed u64,
                    keywords [text(255); 1024]) for owner {
    for k in $keywords {
        -- Neither keyword the mailbox counts read.
        require one accounts
            where id = $account and k != '$seen' and k != '$draft'
            else integrity;
        insert keywords (account, email_id, keyword, changed)
            values ($account, $email, k, $changed);
    }
}
command s7_unmember(account bytes(16), email bytes(16)) for owner {
    let mail = select thread_id,
            not exists(select keyword from keywords as s
                where s.account = $account and s.email_id = $email
                    and s.keyword = '$seen')
            and not exists(select keyword from keywords as d
                where d.account = $account and d.email_id = $email
                    and d.keyword = '$draft') as unread
        from emails where account = $account and id = $email;
    let unfiled = delete from memberships
        where account = $account and email_id = $email limit 256
        returning mailbox_id;
    for g in unfiled {
        let left = update mailbox_threads set total = total - 1,
                unread = unread - case when mail.unread then 1 else 0 end
            where account = $account and mailbox_id = g.mailbox_id
                and thread_id = mail.thread_id
            returning total, unread;
        update mailbox_counts set total = total - 1,
                unread = unread - case when mail.unread then 1 else 0 end,
                threads = threads - case when left.total = 0 then 1 else 0 end,
                unread_threads = unread_threads
                    - case when mail.unread and left.unread = 0 then 1 else 0 end
            where account = $account and mailbox_id = g.mailbox_id;
        delete from mailbox_threads
            where account = $account and mailbox_id = g.mailbox_id
                and thread_id = mail.thread_id and left.total = 0;
    }
}
command s7_done(account bytes(16), done bytes(128)) for owner {
    update replica_pending set done = $done where account = $account;
}
command s7_blob_ids(account bytes(16), ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert blob_ids (account, id) values ($account, x);
    }
}
command s7_page(account bytes(16), ids bytes(..16384), done bytes(128))
        for owner {
    update replica_pending set kind = 2, ids = $ids, done = $done,
            next_cursor = null, next_state = observed, more = false
        where account = $account;
}
command s7_mailboxes(account bytes(16), changed u64, ids [bytes(16); 1024])
        for owner {
    for x in $ids {
        insert mailboxes (account, id, name, parent_id, role, sort_order,
                subscribed, changed)
            values ($account, x, 'm', null, null, 0, true, $changed);
    }
}
command s7_memberships(account bytes(16), email bytes(16), changed u64,
                       ids [bytes(16); 1024]) for owner {
    let mail = select thread_id,
            not exists(select keyword from keywords as s
                where s.account = $account and s.email_id = $email
                    and s.keyword = '$seen')
            and not exists(select keyword from keywords as d
                where d.account = $account and d.email_id = $email
                    and d.keyword = '$draft') as unread
        from emails where account = $account and id = $email;
    for x in $ids {
        insert memberships (account, email_id, mailbox_id, changed)
            values ($account, $email, x, $changed);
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
command s7_mailbox_receipts(account bytes(16), observed u64, present bool,
                            ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert replica_mailbox_receipts (account, id, observed, present)
            values ($account, x, $observed, $present)
            on conflict update set observed = $observed, present = $present;
    }
}
command s7_email_receipts(account bytes(16), observed u64,
                          ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert replica_email_receipts (account, id, generation, observed,
                digest, present, identity)
            values ($account, x, 1, $observed, null, false, null);
    }
}
command s7_thread_blob(account bytes(16), thread bytes(16), blob bytes(16),
                       body blob) for owner {
    insert threads (account, id, changed) values ($account, $thread, 1);
    insert blob_ids (account, id) values ($account, $blob);
    insert blobs (account, id, length, digest, created_at, changed, body)
        values ($account, $blob, 4,
            x'5555555555555555555555555555555555555555555555555555555555555555',
            0, 1, $body);
}
command s7_emails(account bytes(16), thread bytes(16), blob bytes(16),
                  changed u64, ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert emails (account, id, blob_id, thread_id, received_at, origin,
                changed)
            values ($account, x, $blob, $thread, 0, 3, $changed);
    }
}
query d7_accounts(account bytes(16)) for owner {
    select sequence, floor from accounts where id = $account
}
query d7_usage(account bytes(16)) for owner {
    select body_bytes, blob_count, upload_bytes, queue_bytes,
        queue_submissions
    from account_usage where account = $account
}
query d7_bootstrap(account bytes(16)) for owner {
    select inbox from account_bootstraps where account = $account
}
query d7_replica_account(account bytes(16)) for owner {
    select source, seed_digest, body_limit, blob_limit, email_limit,
        receipt_limit
    from replica_accounts where account = $account
}
query d7_progress(account bytes(16)) for owner {
    select generation, email_cursor, mailbox_checkpoint, inventory_base,
        inventory_cursor, inventory_complete, email_count, receipt_count
    from replica_progress where account = $account
}
query d7_pending(account bytes(16)) for owner {
    select generation, page, kind, observed, ids, done, next_cursor,
        next_state, more
    from replica_pending where account = $account
}
query d7_mailboxes(account bytes(16)) for owner {
    select id, name, parent_id, role, sort_order, subscribed, changed
    from mailboxes where account = $account order by key limit 4096
}
query d7_changes(account bytes(16)) for owner {
    select sequence, operation, kind, action, object from changes
    where account = $account order by key limit 4096
}
query d7_emails(account bytes(16)) for owner {
    select id, blob_id, thread_id, received_at, origin, receipt_count,
        changed
    from emails where account = $account order by key limit 4096
}
query d7_threads(account bytes(16)) for owner {
    select id, changed from threads where account = $account
    order by key limit 4096
}
query d7_memberships(account bytes(16)) for owner {
    select email_id, mailbox_id, changed from memberships
    where account = $account order by key limit 4096
}
query d7_keywords(account bytes(16)) for owner {
    select email_id, keyword, changed from keywords
    where account = $account order by key limit 4096
}
query d7_blob_ids(account bytes(16)) for owner {
    select id from blob_ids where account = $account order by key limit 4096
}
query d7_blobs(account bytes(16)) for owner {
    select id, length, digest, created_at, changed, body from blobs
    where account = $account order by key limit 4096
}
query d7_summaries(account bytes(16)) for owner {
    select blob_id, version, body_length, body_digest from blob_summaries
    where account = $account order by key limit 4096
}
query d7_interpretations(account bytes(16)) for owner {
    select blob_id, version, header_bytes from blob_interpretations
    where account = $account order by key limit 4096
}
query d7_mailbox_receipts(account bytes(16)) for owner {
    select id, observed, present from replica_mailbox_receipts
    where account = $account order by key limit 4096
}
query d7_email_receipts(account bytes(16)) for owner {
    select id, generation, observed, digest, present, identity
    from replica_email_receipts where account = $account
    order by key limit 4096
}
query d7_identities(account bytes(16)) for owner {
    select id, length, digest from replica_blob_identities
    where account = $account order by key limit 4096
}
query d7_source() for owner {
    select singleton, origin, source_epoch, protocol from replica_source
    order by key limit 2
}
";

const PUB: &str = "replica_publisher";
const READER: &str = "replica_reader";

/// The tables a replica's statements write, by name.
const TABLES: &[&str] = &[
    "accounts",
    "usage",
    "bootstrap",
    "replica_account",
    "progress",
    "pending",
    "mailboxes",
    "changes",
    "emails",
    "threads",
    "memberships",
    "keywords",
    "blob_ids",
    "blobs",
    "summaries",
    "interpretations",
    "mailbox_receipts",
    "email_receipts",
    "identities",
];

type State = BTreeMap<&'static str, Vec<Vec<V>>>;
type Call = (&'static str, Vec<A>);

fn source() -> String {
    format!("{}{SEED}{SEED7}", crate::SCHEMA)
}

const LOCAL_EPOCH: u8 = 0xE1;
const SOURCE_EPOCH: u8 = 0xE2;
const ORIGIN: &str = "https://mail.example.test";
const ACCT: u8 = ACCOUNT;
// Mailboxes.
const M_INBOX: u8 = 0x10;
const M_ARCHIVE: u8 = 0x11;
const M_CHILD: u8 = 0x12;
const M_TRASH: u8 = 0x13;
const M_NEW: u8 = 0x14;

fn acct() -> A {
    a(id(ACCT))
}

fn bool_(b: bool) -> A {
    a(V::B(b))
}

fn opt_id(n: Option<u8>) -> A {
    n.map_or(null(), |n| a(id(n)))
}

fn sha(b: &[u8]) -> V {
    V::By(td_db::checksum::sha256(b).to_vec())
}

fn arr(vs: Vec<V>) -> A {
    A::Arr(vs)
}

fn state(m: &mut Mta<'_>, e: &Eng<'_>, account: u8) -> State {
    TABLES
        .iter()
        .map(|t| {
            let name = format!("d7_{t}");
            (*t, m.query(e, OWNER, &name, &[a(id(account))]))
        })
        .collect()
}

fn refused(end: End, call: u16, code: u16) {
    assert_eq!(end, End::Refused(call, code));
}

/// A store bound to the source, before any account.
fn with_bound(f: impl FnOnce(&mut Mta<'_>, &SDb<'_>, &mut Eng<'_>, &td_db::sim::SimClock)) {
    let src = source();
    let sch = schema(&src);
    let p = plans(&sch);
    with_store(64, |db, e, clock| {
        let cat = bootstrap(e, &sch);
        let mut m = Mta::new(&sch, &p, &cat);
        ok(m.txn(e, OWNER, &[("store_install", vec![a(id(LOCAL_EPOCH))])]));
        ok(m.txn(e, OWNER, &[bind_call(ORIGIN)]));
        f(&mut m, db, e, clock);
    });
}

fn bind_call(origin: &str) -> Call {
    ("replica_source_bind", vec![s(origin), a(id(SOURCE_EPOCH))])
}

// ---- mailboxes and graphs --------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
struct Mb {
    id: u8,
    name: String,
    parent: Option<u8>,
    role: Option<&'static str>,
    sort: u64,
    subscribed: bool,
}

fn mb(id: u8, name: &str, parent: Option<u8>, role: Option<&'static str>) -> Mb {
    Mb {
        id,
        name: name.to_string(),
        parent,
        role,
        sort: u64::from(id),
        subscribed: true,
    }
}

/// A mailbox row as d7_mailboxes reads it.
fn mb_row(b: &Mb, changed: u64) -> Vec<V> {
    vec![
        id(b.id),
        txt(&b.name),
        b.parent.map_or(V::N, id),
        b.role.map_or(V::N, txt),
        V::U(b.sort),
        V::B(b.subscribed),
        V::U(changed),
    ]
}

fn put(next: u64, op: u64, action: u64, b: &Mb) -> Call {
    (
        "replica_mailbox_put",
        vec![
            acct(),
            u(next),
            u(op),
            u(action),
            a(id(b.id)),
            s(&b.name),
            opt_id(b.parent),
            b.role.map_or(null(), s),
            u(b.sort),
            bool_(b.subscribed),
        ],
    )
}

/// The first graph and page of the replica fixture.
fn seed_graph() -> Vec<Mb> {
    vec![
        mb(M_INBOX, "Inbox", None, Some("inbox")),
        mb(M_ARCHIVE, "Archive", None, Some("archive")),
        mb(M_CHILD, "Child", Some(M_ARCHIVE), None),
    ]
}

struct Seed {
    graph: Vec<Mb>,
    base: u64,
    mailbox_state: u64,
    observed: u64,
    ids: Vec<u8>,
    next_cursor: Option<String>,
    limits: [u64; 4],
    digest: u8,
}

fn seed() -> Seed {
    Seed {
        graph: seed_graph(),
        base: 20,
        mailbox_state: 30,
        observed: 20,
        ids: vec![0x40, 0x41, 0x42, 0x43, 0x44, 0x45],
        next_cursor: Some(cursor('a')),
        limits: [1 << 30, 1 << 20, 1 << 20, 1 << 20],
        digest: 0xD1,
    }
}

/// A 153-byte inventory cursor's text.
fn cursor(c: char) -> String {
    std::iter::repeat_n(c, 153).collect()
}

fn page_ids(ids: &[u8]) -> V {
    V::By(ids.iter().flat_map(|&n| [n; 16]).collect())
}

fn bitmap(bits: &[usize]) -> V {
    let mut b = vec![0u8; 128];
    for &i in bits {
        b[i / 8] |= 1 << (i % 8);
    }
    V::By(b)
}

/// postgres_replica_accounts::initialize's transaction.
fn init_calls(account: u8, seed: &Seed) -> Vec<Call> {
    let mut calls: Vec<Call> = vec![(
        "replica_account_create",
        vec![
            a(id(account)),
            a(id(M_INBOX)),
            a(bytes(seed.digest, 32)),
            u(seed.limits[0]),
            u(seed.limits[1]),
            u(seed.limits[2]),
            u(seed.limits[3]),
            u(seed.base),
            u(seed.mailbox_state),
            u(seed.observed),
            a(page_ids(&seed.ids)),
            a(bitmap(&[])),
            seed.next_cursor.as_deref().map_or(null(), s),
        ],
    )];
    for (i, b) in seed.graph.iter().enumerate() {
        let mut c = put(1, i as u64 + 1, 1, b);
        c.1[0] = a(id(account));
        calls.push(c);
    }
    calls.push((
        "replica_mailbox_receipts_present",
        vec![
            a(id(account)),
            u(1),
            u(seed.mailbox_state),
            arr(seed.graph.iter().map(|b| id(b.id)).collect()),
        ],
    ));
    calls
}

/// A bound store with the fixture's account initialized.
fn with_replica(f: impl FnOnce(&mut Mta<'_>, &SDb<'_>, &mut Eng<'_>, &td_db::sim::SimClock)) {
    with_bound(|m, db, e, clock| {
        ok(m.txn(e, OWNER, &init_calls(ACCT, &seed())));
        f(m, db, e, clock);
    });
}

/// A complete source graph observation.
struct Graph {
    generation: u64,
    observed: u64,
    list: Vec<Mb>,
}

/// What postgres_replica_mailboxes::publish decides, from the
/// snapshot: its errors, or the Txn's calls, the retained folders and
/// the new sequence.
struct Planned {
    calls: Vec<Call>,
    retained: Vec<u8>,
    next: u64,
}

fn all_receipts(m: &mut Mta<'_>, e: &Eng<'_>) -> Vec<Vec<V>> {
    let mut out = vec![];
    let mut after = vec![0u8; 16];
    loop {
        let rows = m.all(
            e,
            PUB,
            "replica_mailbox_receipts",
            &[acct(), a(V::By(after.clone()))],
        );
        let n = rows.len();
        out.extend(rows);
        if n < 1024 {
            return out;
        }
        match successor(out.last().unwrap()[0].by()) {
            Some(next) => after = next,
            None => return out,
        }
    }
}

/// The port of publish(): the snapshot's reads, its decisions over
/// them, and the Txn it sends.
fn plan_graph(m: &mut Mta<'_>, e: &Eng<'_>, g: &Graph) -> Result<Planned, &'static str> {
    let account = m.query(e, PUB, "account_state", &[acct()]);
    let old = account[0][0].u();
    let progress = m.query(e, PUB, "replica_progress", &[acct()]);
    let p = &progress[0];
    let (generation, checkpoint, base) = (p[5].u(), p[7].u(), p[8].u());
    if generation != g.generation || g.observed < base {
        return Err("stale");
    }
    let inbox = m.query(e, PUB, "account_bootstrap", &[acct()]);
    if !g.list.iter().any(|b| id(b.id) == inbox[0][0]) {
        return Err("integrity");
    }
    let receipts = all_receipts(m, e);
    let latest = receipts.iter().map(|r| r[1].u()).max().ok_or("integrity")?;
    if latest > g.observed {
        return Err("stale");
    }
    if latest < checkpoint {
        return Err("integrity");
    }
    let receipt: BTreeMap<V, (u64, bool)> = receipts
        .iter()
        .map(|r| (r[0].clone(), (r[1].u(), r[2].b())))
        .collect();
    let rows = m.query(e, PUB, "replica_mailboxes", &[acct()]);
    if rows.len() > 256 {
        return Err("capacity");
    }
    struct Stored {
        b: Mb,
        present: bool,
        referenced: bool,
    }
    let mut stored = vec![];
    for r in &rows {
        if r[6].u() > old {
            return Err("integrity");
        }
        let (observed, present) = *receipt.get(&r[0]).ok_or("integrity")?;
        if observed > latest {
            return Err("integrity");
        }
        let b = Mb {
            id: r[0].by()[0],
            name: match &r[1] {
                V::S(x) => x.clone(),
                v => panic!("{v:?}"),
            },
            parent: match &r[2] {
                V::N => None,
                v => Some(v.by()[0]),
            },
            role: match &r[3] {
                V::N => None,
                V::S(x) => Some(Box::leak(x.clone().into_boxed_str())),
                v => panic!("{v:?}"),
            },
            sort: r[4].u(),
            subscribed: r[5].b(),
        };
        stored.push(Stored {
            b,
            present,
            referenced: r[7].b(),
        });
    }
    let present: Vec<u8> = receipts
        .iter()
        .filter(|r| r[2].b())
        .map(|r| r[0].by()[0])
        .collect();
    if present.len() != stored.iter().filter(|s| s.present).count()
        || present
            .iter()
            .any(|p| !stored.iter().any(|s| s.b.id == *p && s.present))
    {
        return Err("integrity");
    }
    let find = |n: u8| g.list.iter().find(|b| b.id == n);
    if latest == g.observed
        && (g.list.len() != present.len()
            || stored
                .iter()
                .filter(|s| s.present)
                .any(|s| find(s.b.id).is_none_or(|o| *o != s.b)))
    {
        return Err("integrity");
    }
    let mut retained: Vec<u8> = stored
        .iter()
        .filter(|s| find(s.b.id).is_none() && s.referenced)
        .map(|s| s.b.id)
        .collect();
    let mut at = 0;
    while let Some(r) = retained.get(at).copied() {
        let s = stored.iter().find(|s| s.b.id == r).unwrap();
        if let Some(parent) = s.b.parent {
            if find(parent).is_none() && !retained.contains(&parent) {
                retained.push(parent);
            }
        }
        at += 1;
    }
    if g.list.len() + retained.len() > 256 {
        return Err("capacity");
    }
    // (id, row, action): write_changes' order.
    let mut changes: Vec<(Mb, u64)> = vec![];
    for b in &g.list {
        match stored.iter().find(|s| s.b.id == b.id) {
            None => changes.push((b.clone(), 1)),
            Some(s) if s.b != *b => changes.push((b.clone(), 2)),
            _ => {}
        }
    }
    for s in &stored {
        if find(s.b.id).is_some() {
            continue;
        }
        if retained.contains(&s.b.id) {
            if s.b.role.is_some() {
                changes.push((
                    Mb {
                        role: None,
                        ..s.b.clone()
                    },
                    2,
                ));
            }
        } else {
            changes.push((s.b.clone(), 3));
        }
    }
    let advance = !changes.is_empty();
    let next = if advance {
        old.checked_add(1).ok_or("capacity")?
    } else {
        old
    };
    let new_checkpoint = if retained.is_empty() {
        g.observed
    } else {
        checkpoint
    };
    let mut calls: Vec<Call> = vec![(
        "replica_graph_begin",
        vec![
            acct(),
            u(old),
            bool_(advance),
            u(g.generation),
            u(checkpoint),
            u(latest),
            u(new_checkpoint),
        ],
    )];
    for (i, (b, action)) in changes.iter().enumerate() {
        let op = i as u64 + 1;
        if *action == 3 {
            calls.push((
                "replica_mailbox_drop",
                vec![acct(), u(next), u(op), a(id(b.id))],
            ));
        } else {
            calls.push(put(next, op, *action, b));
        }
    }
    let absent: Vec<V> = present
        .iter()
        .filter(|p| find(**p).is_none())
        .map(|p| id(*p))
        .collect();
    if !absent.is_empty() {
        calls.push((
            "replica_mailbox_receipts_absent",
            vec![acct(), u(next), u(g.observed), arr(absent)],
        ));
    }
    calls.push((
        "replica_mailbox_receipts_present",
        vec![
            acct(),
            u(next),
            u(g.observed),
            arr(g.list.iter().map(|b| id(b.id)).collect()),
        ],
    ));
    Ok(Planned {
        calls,
        retained,
        next,
    })
}

fn publish_graph(m: &mut Mta<'_>, e: &mut Eng<'_>, g: &Graph) -> Result<(u64, Vec<u8>), End> {
    let p = match plan_graph(m, e, g) {
        Ok(p) => p,
        Err(why) => return Err(End::Other(why.to_string())),
    };
    match m.txn(e, PUB, &p.calls) {
        End::Committed(rows) => {
            assert_eq!(rows[0], vec![V::U(p.next)]);
            Ok((p.next, p.retained))
        }
        end => Err(end),
    }
}

fn change(seq: u64, op: u64, kind: u64, action: u64, object: u8) -> Vec<V> {
    vec![V::U(seq), V::U(op), V::U(kind), V::U(action), id(object)]
}

fn mreceipt(n: u8, observed: u64, present: bool) -> Vec<V> {
    vec![id(n), V::U(observed), V::B(present)]
}

// ---- the source binding ------------------------------------------------------

#[test]
fn the_source_binds_as_postgres_binds_it() {
    let src = source();
    let sch = schema(&src);
    let p = plans(&sch);
    with_store(32, |_, e, _| {
        let cat = bootstrap(e, &sch);
        let mut m = Mta::new(&sch, &p, &cat);
        let m = &mut m;
        ok(m.txn(e, OWNER, &[("store_install", vec![a(id(LOCAL_EPOCH))])]));
        // Empty: primary mode, to every login.
        for role in [
            "frontend", "receive", "relay", "migadu", "acme", OWNER, PUB, READER,
        ] {
            assert!(m.query(e, role, "replica_source", &[]).is_empty());
        }
    });
    // Each occupant alone, then the binding.
    for occupant in 0..4 {
        with_store(32, |db, e, _| {
            let cat = bootstrap(e, &sch);
            let mut m = Mta::new(&sch, &p, &cat);
            let m = &mut m;
            ok(m.txn(e, OWNER, &[("store_install", vec![a(id(LOCAL_EPOCH))])]));
            let content = b"configuration";
            let tk = upload(db, content);
            let up = [Upload {
                add: tk.add(),
                trigrams: None,
            }];
            let blob = V::Blob(td_db::checksum::sha256(content));
            match occupant {
                0 => {
                    ok(m.txn(e, OWNER, &[("seed_account", vec![acct(), u(1)])]));
                }
                1 => {
                    ok(m.txn_op(
                        e,
                        OWNER,
                        [0; 16],
                        &[("s7_version", vec![a(id(0x70)), a(blob)])],
                        &up,
                    ));
                }
                2 => {
                    ok(m.txn(e, OWNER, &[("s7_acme", vec![])]));
                }
                _ => {}
            }
            if occupant < 3 {
                refused(m.txn(e, OWNER, &[bind_call(ORIGIN)]), 0, m.code("occupied"));
                assert!(m.query(e, OWNER, "d7_source", &[]).is_empty());
                return;
            }
            // Unoccupied: bound, and read back by every login.
            ok(m.txn(e, OWNER, &[bind_call(ORIGIN)]));
            let row = vec![V::B(true), txt(ORIGIN), id(SOURCE_EPOCH), V::U(1)];
            for role in [
                "frontend", "receive", "relay", "migadu", "acme", OWNER, PUB, READER,
            ] {
                assert_eq!(m.query(e, role, "replica_source", &[]), vec![row.clone()]);
            }
            // A binding made since the snapshot: stale, whatever it is;
            // td-mta answers the same binding Ok and another Conflict
            // from the row.
            refused(m.txn(e, OWNER, &[bind_call(ORIGIN)]), 0, m.code("stale"));
            refused(
                m.txn(e, OWNER, &[bind_call("https://other.example.test")]),
                0,
                m.code("stale"),
            );
            assert_eq!(m.query(e, OWNER, "d7_source", &[]), vec![row]);
        });
    }
    // The origin's bounds: 1 to 4,096 bytes.
    for (len, stored) in [(4096, true), (1, true), (0, false)] {
        with_store(32, |_, e, _| {
            let cat = bootstrap(e, &sch);
            let mut m = Mta::new(&sch, &p, &cat);
            let origin: String = "o".repeat(len);
            let end = m.txn(e, OWNER, &[bind_call(&origin)]);
            if stored {
                ok(end);
            } else {
                refused(end, 0, 0);
            }
        });
    }
    with_store(32, |_, e, _| {
        let cat = bootstrap(e, &sch);
        let m = Mta::new(&sch, &p, &cat);
        assert!(m
            .encodes("replica_source_bind", &[s(&"o".repeat(4097)), a(id(1))])
            .is_err());
    });
}

// ---- an account's initialization ---------------------------------------------

/// initialize's rows for `seed`, written from its INSERTs.
fn initialized(seed: &Seed) -> State {
    let mut st = State::new();
    for t in TABLES {
        st.insert(t, vec![]);
    }
    st.insert("accounts", vec![vec![V::U(1), V::U(0)]]);
    st.insert("usage", vec![vec![V::U(0); 5]]);
    st.insert("bootstrap", vec![vec![id(M_INBOX)]]);
    st.insert(
        "replica_account",
        vec![vec![
            V::B(true),
            bytes(seed.digest, 32),
            V::U(seed.limits[0]),
            V::U(seed.limits[1]),
            V::U(seed.limits[2]),
            V::U(seed.limits[3]),
        ]],
    );
    st.insert(
        "progress",
        vec![vec![
            V::U(1),
            V::U(seed.base),
            V::U(seed.mailbox_state),
            V::U(seed.base),
            V::N,
            V::B(false),
            V::U(0),
            V::U(0),
        ]],
    );
    st.insert(
        "pending",
        vec![vec![
            V::U(1),
            V::U(1),
            V::U(1),
            V::U(seed.observed),
            page_ids(&seed.ids),
            bitmap(&[]),
            seed.next_cursor.as_deref().map_or(V::N, txt),
            V::N,
            V::B(false),
        ]],
    );
    let mut boxes: Vec<Vec<V>> = seed.graph.iter().map(|b| mb_row(b, 1)).collect();
    boxes.sort();
    st.insert("mailboxes", boxes);
    // The unnest's ordinality, from 1, in the graph's order.
    st.insert(
        "changes",
        seed.graph
            .iter()
            .enumerate()
            .map(|(i, b)| change(1, i as u64 + 1, 1, 1, b.id))
            .collect(),
    );
    let mut receipts: Vec<Vec<V>> = seed
        .graph
        .iter()
        .map(|b| mreceipt(b.id, seed.mailbox_state, true))
        .collect();
    receipts.sort();
    st.insert("mailbox_receipts", receipts);
    st
}

#[test]
fn an_account_is_initialized_as_postgres_initializes_it() {
    with_bound(|m, _, e, _| {
        let seed = seed();
        // Nothing yet: td-mta's snapshot sees no account.
        assert!(m.query(e, OWNER, "replica_progress", &[acct()]).is_empty());
        ok(m.txn(e, OWNER, &init_calls(ACCT, &seed)));
        assert_eq!(state(m, e, ACCT), initialized(&seed));
        // The seed digest td-mta compares for a repeat (Ok when equal,
        // Conflict when not), from the snapshot.
        let p = m.query(e, PUB, "replica_progress", &[acct()]);
        assert_eq!(
            p,
            vec![vec![
                bytes(seed.digest, 32),
                V::U(seed.limits[0]),
                V::U(seed.limits[1]),
                V::U(seed.limits[2]),
                V::U(seed.limits[3]),
                V::U(1),
                V::U(seed.base),
                V::U(seed.mailbox_state),
                V::U(seed.base),
                V::N,
                V::B(false),
                V::U(0),
                V::U(0),
            ]]
        );
        assert_eq!(
            m.query(e, PUB, "replica_pending", &[acct()]),
            initialized(&seed)["pending"]
        );
        // A creation raced by one since: stale, nothing written.
        let before = state(m, e, ACCT);
        refused(
            m.txn(e, OWNER, &init_calls(ACCT, &seed)),
            0,
            m.code("stale"),
        );
        assert_eq!(state(m, e, ACCT), before);
    });
    // A later call's refusal undoes the account: an operation gap, an
    // operation 0, an action 3, a mailbox put twice.
    with_bound(|m, _, e, _| {
        let seed = seed();
        let integrity = m.code("integrity");
        let mut calls = init_calls(2, &seed);
        calls[2].1[2] = u(3);
        refused(m.txn(e, OWNER, &calls), 2, integrity);
        let mut calls = init_calls(2, &seed);
        calls[1].1[2] = u(0);
        refused(m.txn(e, OWNER, &calls), 1, integrity);
        let mut calls = init_calls(2, &seed);
        calls[1].1[3] = u(3);
        refused(m.txn(e, OWNER, &calls), 1, integrity);
        let mut calls = init_calls(2, &seed);
        calls[2].1[2] = u(1);
        refused(m.txn(e, OWNER, &calls), 2, 0);
        // A parent outside the graph: the foreign key at commit.
        let mut bad = seed;
        bad.graph[2].parent = Some(M_TRASH);
        assert!(!matches!(
            m.txn(e, OWNER, &init_calls(2, &bad)),
            End::Committed(_)
        ));
        assert!(state(m, e, 2).values().all(Vec::is_empty));
    });
    // The largest graph, 256 mailboxes of short names, in one Txn of 258
    // calls (long names: a_graph_of_wide_names_is_bounded_by_the_frame).
    with_bound(|m, _, e, _| {
        let mut seed = seed();
        seed.graph = (0..=255u8)
            .map(|n| {
                if n == M_INBOX {
                    mb(n, "Inbox", None, Some("inbox"))
                } else {
                    mb(n, &format!("box {n}"), None, None)
                }
            })
            .collect();
        let calls = init_calls(ACCT, &seed);
        assert_eq!(calls.len(), 258);
        ok(m.txn(e, OWNER, &calls));
        assert_eq!(state(m, e, ACCT), initialized(&seed));
    });
}

// ---- the mailbox graph ---------------------------------------------------------

fn graph(generation: u64, observed: u64, list: Vec<Mb>) -> Graph {
    let mut list = list;
    list.sort_by_key(|b| b.id);
    Graph {
        generation,
        observed,
        list,
    }
}

/// An email in `mailboxes`, its thread and blob seeded, at changed 1.
fn seed_member(m: &mut Mta<'_>, db: &SDb<'_>, e: &mut Eng<'_>, email: u8, mailboxes: &[u8]) {
    let tk = upload(db, b"body");
    let up = [Upload {
        add: tk.add(),
        trigrams: None,
    }];
    let body = V::Blob(td_db::checksum::sha256(b"body"));
    ok(m.txn_op(
        e,
        OWNER,
        [0; 16],
        &[
            (
                "s7_thread_blob",
                vec![acct(), a(id(email)), a(id(email)), a(body)],
            ),
            (
                "s7_emails",
                vec![acct(), a(id(email)), a(id(email)), u(1), ids(&[email])],
            ),
            (
                "s7_memberships",
                vec![acct(), a(id(email)), u(1), ids(mailboxes)],
            ),
        ],
        &up,
    ));
}

#[test]
fn a_mailbox_graph_publishes_what_postgres_publishes() {
    with_replica(|m, db, e, _| {
        let s0 = state(m, e, ACCT);
        let inbox = mb(M_INBOX, "Inbox", None, Some("inbox"));
        let archive = mb(M_ARCHIVE, "Archive", None, Some("archive"));
        let child = mb(M_CHILD, "Child", Some(M_ARCHIVE), None);
        // The same graph at its state: nothing changes, the receipts'
        // observation and the checkpoint stay, no sequence.
        let (next, retained) = publish_graph(
            m,
            e,
            &graph(1, 30, vec![inbox.clone(), archive.clone(), child.clone()]),
        )
        .unwrap();
        assert_eq!((next, retained.len()), (1, 0));
        assert_eq!(state(m, e, ACCT), s0);
        // A newer graph: Inbox renamed, a new Trash, Child moved to the
        // top; no change for Archive. Changes in the graph's order,
        // operations from 1, at sequence 2.
        let inbox2 = Mb {
            name: "INBOX".into(),
            ..inbox.clone()
        };
        let child2 = Mb {
            parent: None,
            ..child.clone()
        };
        let trash = mb(M_TRASH, "Trash", None, Some("trash"));
        let g = graph(
            1,
            40,
            vec![
                inbox2.clone(),
                archive.clone(),
                child2.clone(),
                trash.clone(),
            ],
        );
        assert_eq!(publish_graph(m, e, &g).unwrap(), (2, vec![]));
        let mut want = s0.clone();
        want.insert("accounts", vec![vec![V::U(2), V::U(0)]]);
        want.insert(
            "mailboxes",
            vec![
                mb_row(&inbox2, 2),
                mb_row(&archive, 1),
                mb_row(&child2, 2),
                mb_row(&trash, 2),
            ],
        );
        let mut changes = s0["changes"].clone();
        changes.extend([
            change(2, 1, 1, 2, M_INBOX),
            change(2, 2, 1, 2, M_CHILD),
            change(2, 3, 1, 1, M_TRASH),
        ]);
        want.insert("changes", changes);
        want.insert(
            "mailbox_receipts",
            vec![
                mreceipt(M_INBOX, 40, true),
                mreceipt(M_ARCHIVE, 40, true),
                mreceipt(M_CHILD, 40, true),
                mreceipt(M_TRASH, 40, true),
            ],
        );
        let mut progress = s0["progress"][0].clone();
        progress[2] = V::U(40);
        want.insert("progress", vec![progress.clone()]);
        assert_eq!(state(m, e, ACCT), want);
        // Archive leaves the source while an email keeps it: Archive is
        // retained, its role cleared (action 2),
        // its receipt absent; Trash, unreferenced, is dropped (action
        // 3) and its receipt swept; the checkpoint stays at 40 while a
        // folder is retained.
        seed_member(m, db, e, 0x40, &[M_ARCHIVE]);
        let g = graph(1, 50, vec![inbox2.clone(), child2.clone()]);
        assert_eq!(publish_graph(m, e, &g).unwrap(), (3, vec![M_ARCHIVE]));
        let s3 = state(m, e, ACCT);
        let archive3 = Mb {
            role: None,
            ..archive.clone()
        };
        assert_eq!(
            s3["mailboxes"],
            vec![mb_row(&inbox2, 2), mb_row(&archive3, 3), mb_row(&child2, 2)]
        );
        assert_eq!(
            s3["changes"][s3["changes"].len() - 2..],
            [change(3, 1, 1, 2, M_ARCHIVE), change(3, 2, 1, 3, M_TRASH)]
        );
        assert_eq!(
            s3["mailbox_receipts"],
            vec![
                mreceipt(M_INBOX, 50, true),
                mreceipt(M_ARCHIVE, 50, false),
                mreceipt(M_CHILD, 50, true),
            ]
        );
        assert_eq!(s3["progress"][0][2], V::U(40));
        assert_eq!(s3["accounts"], vec![vec![V::U(3), V::U(0)]]);
        // The same graph again while Archive is referenced: no change,
        // the receipts at 50, no advance.
        assert_eq!(publish_graph(m, e, &g).unwrap(), (3, vec![M_ARCHIVE]));
        assert_eq!(state(m, e, ACCT), s3);
        // The membership clears: the same graph drops Archive, sweeps
        // its receipt and finishes the checkpoint.
        ok(m.txn(e, OWNER, &[("s7_unmember", vec![acct(), a(id(0x40))])]));
        let (next, retained) = publish_graph(m, e, &g).unwrap();
        assert_eq!((next, retained.len()), (4, 0));
        let s4 = state(m, e, ACCT);
        assert_eq!(
            s4["mailboxes"],
            vec![mb_row(&inbox2, 2), mb_row(&child2, 2)]
        );
        assert_eq!(
            s4["mailbox_receipts"],
            vec![mreceipt(M_INBOX, 50, true), mreceipt(M_CHILD, 50, true)]
        );
        assert_eq!(s4["progress"][0][2], V::U(50));
        assert_eq!(
            s4["changes"][s4["changes"].len() - 1..],
            [change(4, 1, 1, 3, M_ARCHIVE)]
        );
        // Retained ancestry: New under Child holds an email; both leave
        // the graph. New and its parent Child are retained, neither has
        // a role, so no change but the receipts; the checkpoint stays.
        let new = mb(M_NEW, "New", Some(M_CHILD), None);
        let g = graph(1, 60, vec![inbox2.clone(), child2.clone(), new.clone()]);
        assert_eq!(publish_graph(m, e, &g).unwrap(), (5, vec![]));
        seed_member(m, db, e, 0x41, &[M_NEW]);
        let g = graph(1, 70, vec![inbox2.clone()]);
        let (next, retained) = publish_graph(m, e, &g).unwrap();
        assert_eq!((next, retained), (5, vec![M_NEW, M_CHILD]));
        let s5 = state(m, e, ACCT);
        assert_eq!(
            s5["mailbox_receipts"],
            vec![
                mreceipt(M_INBOX, 70, true),
                mreceipt(M_CHILD, 70, false),
                mreceipt(M_NEW, 70, false),
            ]
        );
        assert_eq!(s5["progress"][0][2], V::U(60));
        assert_eq!(s5["accounts"], vec![vec![V::U(5), V::U(0)]]);
        // An older graph than the receipts: td-mta's Stale; one at the
        // same state that differs: Integrity.
        assert_eq!(
            plan_graph(m, e, &graph(1, 69, vec![inbox2.clone()])).err(),
            Some("stale")
        );
        assert_eq!(
            plan_graph(m, e, &graph(1, 70, vec![inbox2.clone(), trash.clone()])).err(),
            Some("integrity")
        );
        assert_eq!(
            plan_graph(m, e, &graph(2, 80, vec![inbox2.clone()])).err(),
            Some("stale")
        );
        // A later graph leaves the absent receipts at 70 and moves the
        // Inbox's to 80: a head naming 70 finds a receipt there but one
        // newer (stale), nothing applied.
        let g = graph(1, 80, vec![inbox2.clone()]);
        assert_eq!(publish_graph(m, e, &g).unwrap(), (5, vec![M_NEW, M_CHILD]));
        let s6 = state(m, e, ACCT);
        assert_eq!(
            s6["mailbox_receipts"],
            vec![
                mreceipt(M_INBOX, 80, true),
                mreceipt(M_CHILD, 70, false),
                mreceipt(M_NEW, 70, false),
            ]
        );
        let mut calls = plan_graph(m, e, &g).unwrap().calls;
        calls[0].1[5] = u(70);
        refused(m.txn(e, PUB, &calls), 0, m.code("stale"));
        assert_eq!(state(m, e, ACCT), s6);
    });
}

#[test]
fn a_mailbox_graph_s_guards_refuse_and_apply_nothing() {
    with_replica(|m, db, e, _| {
        let stale = m.code("stale");
        let inbox = mb(M_INBOX, "Inbox", None, Some("inbox"));
        let archive = mb(M_ARCHIVE, "Archive", None, Some("archive"));
        let child = mb(M_CHILD, "Child", Some(M_ARCHIVE), None);
        let trash = mb(M_TRASH, "Trash", None, None);
        let g1 = graph(
            1,
            40,
            vec![inbox.clone(), archive.clone(), child.clone(), trash.clone()],
        );
        let g2 = graph(
            1,
            50,
            vec![
                Mb {
                    name: "In".into(),
                    ..inbox.clone()
                },
                archive.clone(),
                child.clone(),
            ],
        );
        // Two publishers on one snapshot: the second is stale (its
        // sequence), and a no-change graph after a published one is
        // stale by the newest observation.
        let p1 = plan_graph(m, e, &g1).unwrap();
        let p2 = plan_graph(m, e, &g2).unwrap();
        ok(m.txn(e, PUB, &p1.calls));
        let before = state(m, e, ACCT);
        refused(m.txn(e, PUB, &p2.calls), 0, stale);
        assert_eq!(state(m, e, ACCT), before);
        let same = graph(1, 40, g1.list.clone());
        let quiet = plan_graph(m, e, &same).unwrap();
        assert_eq!(quiet.next, 2);
        let newer = graph(1, 45, g1.list.clone());
        let p = plan_graph(m, e, &newer).unwrap();
        ok(m.txn(e, PUB, &p.calls));
        let before = state(m, e, ACCT);
        refused(m.txn(e, PUB, &quiet.calls), 0, stale);
        assert_eq!(state(m, e, ACCT), before);
        // Each of the head's pins: the generation, the checkpoint, the
        // newest observation (equal, and none newer).
        let p = plan_graph(m, e, &g2).unwrap();
        for (arg, value) in [(3, 2), (4, 39), (5, 44), (5, 46)] {
            let mut calls = p.calls.clone();
            calls[0].1[arg] = u(value);
            refused(m.txn(e, PUB, &calls), 0, stale);
            assert_eq!(state(m, e, ACCT), before);
        }
        // A receipt the graph leaves out that is absent already, one
        // there is none of, and a dropped mailbox that holds an email
        // (its foreign key at commit): the head's advance undone.
        seed_member(m, db, e, 0x40, &[M_TRASH]);
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s7_mailbox_receipts",
                vec![acct(), u(30), bool_(false), ids(&[M_NEW])],
            )],
        ));
        let before = state(m, e, ACCT);
        let p = plan_graph(m, e, &g2).unwrap();
        let absent = p
            .calls
            .iter()
            .position(|c| c.0 == "replica_mailbox_receipts_absent")
            .unwrap();
        for named in [M_NEW, 0x78] {
            let mut calls = p.calls.clone();
            calls[absent].1[3] = ids(&[named]);
            refused(m.txn(e, PUB, &calls), absent as u16, m.code("integrity"));
            assert_eq!(state(m, e, ACCT), before);
        }
        let mut calls = plan_graph(m, e, &g2).unwrap().calls;
        calls.insert(
            1,
            (
                "replica_mailbox_drop",
                vec![acct(), u(3), u(1), a(id(M_TRASH))],
            ),
        );
        for (i, c) in calls.iter_mut().enumerate().skip(2) {
            if c.0 == "replica_mailbox_put" || c.0 == "replica_mailbox_drop" {
                c.1[2] = u(i as u64);
            }
        }
        assert!(!matches!(m.txn(e, PUB, &calls), End::Committed(_)));
        assert_eq!(state(m, e, ACCT), before);
        // A drop of a mailbox there is none of, and a put or drop
        // without the head (the sequence not yet advanced).
        let integrity = m.code("integrity");
        let mut calls = plan_graph(m, e, &g2).unwrap().calls;
        calls.insert(
            1,
            (
                "replica_mailbox_drop",
                vec![acct(), u(3), u(1), a(id(0x77))],
            ),
        );
        refused(m.txn(e, PUB, &calls), 1, integrity);
        refused(m.txn(e, PUB, &[put(3, 1, 2, &inbox)]), 0, stale);
        refused(
            m.txn(
                e,
                PUB,
                &[(
                    "replica_mailbox_drop",
                    vec![acct(), u(3), u(1), a(id(M_CHILD))],
                )],
            ),
            0,
            stale,
        );
        assert_eq!(state(m, e, ACCT), before);
    });
}

#[test]
fn a_graph_s_sequence_stops_at_u64_max() {
    with_replica(|m, _, e, _| {
        let inbox = mb(M_INBOX, "Inbox", None, Some("inbox"));
        let renamed = |n: &str, observed: u64| {
            graph(
                1,
                observed,
                vec![
                    Mb {
                        name: n.into(),
                        ..inbox.clone()
                    },
                    mb(M_ARCHIVE, "Archive", None, Some("archive")),
                    mb(M_CHILD, "Child", Some(M_ARCHIVE), None),
                ],
            )
        };
        ok(m.txn(e, OWNER, &[("s7_sequence", vec![acct(), u(u64::MAX - 1)])]));
        assert_eq!(publish_graph(m, e, &renamed("A", 40)).unwrap().0, u64::MAX);
        // At u64::MAX td-mta's checked_add refuses before any Txn; the
        // head refuses one sent anyway.
        assert_eq!(plan_graph(m, e, &renamed("B", 41)).err(), Some("capacity"));
        let before = state(m, e, ACCT);
        let mut calls = plan_graph(m, e, &renamed("A", 40)).unwrap().calls;
        calls[0].1[2] = bool_(true);
        refused(m.txn(e, PUB, &calls), 0, m.code("capacity"));
        assert_eq!(state(m, e, ACCT), before);
    });
}

/// The largest graph: 256 mailboxes stored, 255 of them leaving for 255
/// new ones and the Inbox renamed, 511 changes in a Txn of 514 calls; the
/// sweep then reads 511 receipts and deletes 255. Its names are short:
/// the frame bounds long ones (gap 32).
#[test]
fn the_largest_graph_is_one_txn() {
    with_replica(|m, _, e, _| {
        let stored: Vec<u8> = (0..=255u8)
            .filter(|n| ![M_INBOX, M_ARCHIVE, M_CHILD].contains(n))
            .collect();
        ok(m.txn(
            e,
            OWNER,
            &[
                ("s7_mailboxes", vec![acct(), u(1), ids(&stored)]),
                (
                    "s7_mailbox_receipts",
                    vec![acct(), u(30), bool_(true), ids(&stored)],
                ),
            ],
        ));
        let inbox = mb(M_INBOX, "In", None, Some("inbox"));
        let mut news = vec![];
        for n in 0..255u16 {
            let raw = [0xA0u8, (n >> 8) as u8, n as u8];
            news.push(raw);
        }
        // Mb ids are one repeated byte; the new ones need other ids, so
        // this graph is written by hand.
        let observed = 40u64;
        let next = 2u64;
        let new_id = |raw: &[u8; 3]| -> V {
            let mut v = vec![0xF0u8; 16];
            v[..3].copy_from_slice(raw);
            V::By(v)
        };
        let mut calls: Vec<Call> = vec![(
            "replica_graph_begin",
            vec![acct(), u(1), bool_(true), u(1), u(30), u(30), u(observed)],
        )];
        calls.push(put(next, 1, 2, &inbox));
        let mut op = 2;
        for raw in &news {
            let mut c = put(next, op, 1, &mb(0, "new", None, None));
            c.1[4] = a(new_id(raw));
            calls.push(c);
            op += 1;
        }
        let leaving: Vec<u8> = stored.iter().copied().chain([M_ARCHIVE, M_CHILD]).collect();
        assert_eq!(leaving.len(), 255);
        for n in &leaving {
            calls.push((
                "replica_mailbox_drop",
                vec![acct(), u(next), u(op), a(id(*n))],
            ));
            op += 1;
        }
        calls.push((
            "replica_mailbox_receipts_absent",
            vec![acct(), u(next), u(observed), ids(&leaving)],
        ));
        let mut graph_ids = vec![id(M_INBOX)];
        graph_ids.extend(news.iter().map(new_id));
        calls.push((
            "replica_mailbox_receipts_present",
            vec![acct(), u(next), u(observed), arr(graph_ids)],
        ));
        assert_eq!(calls.len(), 514);
        assert_eq!(ok(m.txn(e, PUB, &calls))[0], vec![V::U(next)]);
        let st = state(m, e, ACCT);
        assert_eq!(st["mailboxes"].len(), 256);
        assert_eq!(st["mailbox_receipts"].len(), 256);
        assert!(st["mailbox_receipts"]
            .iter()
            .all(|r| r[1] == V::U(observed) && r[2] == V::B(true)));
        assert_eq!(
            st["changes"].iter().filter(|c| c[0] == V::U(next)).count(),
            511
        );
    });
}

// ---- a page transition -----------------------------------------------------------

/// The page a transition stages.
#[derive(Clone)]
enum Next {
    Inventory(Option<String>),
    Changes { state: u64, more: bool },
}

/// The port of postgres_replica_transition::advance: its checks over
/// the snapshot, and the call it sends (None for a matching retry,
/// which writes nothing).
fn plan_advance(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    previous: (u64, u64),
    observed: u64,
    next_ids: &[u8],
    next: Next,
    anchor: Next,
) -> Result<Option<Call>, &'static str> {
    let p = m.query(e, PUB, "replica_progress", &[acct()]);
    let p = &p[0];
    let (generation, email_cursor) = (p[5].u(), p[6].u());
    let cursor = p[9].clone();
    let complete = p[10].b();
    let pending = m.query(e, PUB, "replica_pending", &[acct()]);
    let q = pending.first().ok_or("stale")?;
    let ticket = (q[0].u(), q[1].u());
    if generation != previous.0 {
        return Err("stale");
    }
    let staged = (previous.0, previous.1.checked_add(1).ok_or("capacity")?);
    if ticket == staged {
        // A matching retry: the anchor and page as staged, no write.
        let same_anchor = match &anchor {
            Next::Inventory(c) => !complete && cursor == c.as_deref().map_or(V::N, txt),
            Next::Changes { state, .. } => complete && email_cursor == *state,
        };
        let same_page = q[3] == V::U(observed) && q[4] == page_ids(next_ids);
        return if same_anchor && same_page {
            Ok(None)
        } else {
            Err("stale")
        };
    }
    let n = q[4].by().len() / 16;
    let done = q[5].by();
    let all_done = (0..n).all(|i| done[i / 8] & (1 << (i % 8)) != 0);
    if ticket != previous || !all_done {
        return Err("stale");
    }
    let old_observed = q[3].u();
    let advance = match q[2].u() {
        1 => Next::Inventory(match &q[6] {
            V::N => None,
            V::S(c) => Some(c.clone()),
            v => panic!("{v:?}"),
        }),
        _ => Next::Changes {
            state: q[7].u(),
            more: q[8].b(),
        },
    };
    let (new_cursor, new_complete, new_email_cursor) = match (advance, anchor) {
        (Next::Inventory(Some(expected)), Next::Inventory(Some(actual)))
            if expected == actual && observed >= old_observed =>
        {
            (Some(actual), false, email_cursor)
        }
        (Next::Inventory(None), Next::Changes { state: old, .. }) if old == email_cursor => {
            (None, true, old)
        }
        (Next::Changes { state, .. }, Next::Changes { state: old, .. }) if state == old => {
            (None, true, state)
        }
        _ => return Err("stale"),
    };
    let (kind, next_cursor, next_state, more) = match next {
        Next::Inventory(c) => (1, c, None, false),
        Next::Changes { state, more } => (2, None, Some(state), more),
    };
    Ok(Some((
        "replica_advance",
        vec![
            acct(),
            u(generation),
            u(previous.1),
            a(q[5].clone()),
            a(cursor),
            bool_(complete),
            u(email_cursor),
            new_cursor.as_deref().map_or(null(), s),
            bool_(new_complete),
            u(new_email_cursor),
            u(kind),
            u(observed),
            a(page_ids(next_ids)),
            next_cursor.as_deref().map_or(null(), s),
            next_state.map_or(null(), u),
            bool_(more),
        ],
    )))
}

fn set_done(m: &mut Mta<'_>, e: &mut Eng<'_>, bits: &[usize]) {
    ok(m.txn(e, OWNER, &[("s7_done", vec![acct(), a(bitmap(bits))])]));
}

fn absent_receipt(n: V, observed: u64) -> Vec<V> {
    vec![n, V::U(1), V::U(observed), V::N, V::B(false), V::N]
}

#[test]
fn a_page_transition_is_postgres_s() {
    with_replica(|m, _, e, _| {
        let s0 = state(m, e, ACCT);
        // Absent receipts at 10, 19, 20 and 21: behind the cursor (20)
        // only the first two.
        for (n, at) in [(0x30u8, 10u64), (0x31, 19), (0x32, 20), (0x33, 21)] {
            ok(m.txn(
                e,
                OWNER,
                &[("s7_email_receipts", vec![acct(), u(at), ids(&[n])])],
            ));
        }
        // An unfinished page does not advance (td-mta's Stale).
        let a_ = cursor('a');
        let step = |m: &mut Mta<'_>, e: &Eng<'_>| {
            plan_advance(
                m,
                e,
                (1, 1),
                25,
                &[0x46, 0x47],
                Next::Inventory(None),
                Next::Inventory(Some(cursor('a'))),
            )
        };
        set_done(m, e, &[0, 1, 2, 3, 4]);
        assert_eq!(step(m, e).err(), Some("stale"));
        // Inventory to inventory: the page's original cursor becomes
        // the progress's, the Email cursor stays at the anchor.
        set_done(m, e, &[0, 1, 2, 3, 4, 5]);
        let call = step(m, e).unwrap().unwrap();
        ok(m.txn(e, PUB, &[call]));
        let s1 = state(m, e, ACCT);
        let mut progress = s0["progress"][0].clone();
        progress[4] = txt(&a_);
        assert_eq!(s1["progress"], vec![progress.clone()]);
        assert_eq!(
            s1["pending"],
            vec![vec![
                V::U(1),
                V::U(2),
                V::U(1),
                V::U(25),
                page_ids(&[0x46, 0x47]),
                bitmap(&[]),
                V::N,
                V::N,
                V::B(false),
            ]]
        );
        assert_eq!(
            s1["email_receipts"],
            vec![absent_receipt(id(0x32), 20), absent_receipt(id(0x33), 21)]
        );
        assert_eq!(s1["accounts"], s0["accounts"]);
        // A matching retry stages nothing.
        assert!(step(m, e).unwrap().is_none());
        // The last inventory page to the changes: inventory complete,
        // the replay anchor kept; the changes page holds its newState.
        set_done(m, e, &[0, 1]);
        let changes_ids: Vec<u8> = (0x50..0x60).collect();
        let call = plan_advance(
            m,
            e,
            (1, 2),
            35,
            &changes_ids,
            Next::Changes {
                state: 35,
                more: true,
            },
            Next::Changes {
                state: 20,
                more: false,
            },
        )
        .unwrap()
        .unwrap();
        ok(m.txn(e, PUB, &[call]));
        let s2 = state(m, e, ACCT);
        progress[4] = V::N;
        progress[5] = V::B(true);
        assert_eq!(s2["progress"], vec![progress.clone()]);
        assert_eq!(
            s2["pending"],
            vec![vec![
                V::U(1),
                V::U(3),
                V::U(2),
                V::U(35),
                page_ids(&changes_ids),
                bitmap(&[]),
                V::N,
                V::U(35),
                V::B(true),
            ]]
        );
        // Changes to changes: the Email cursor takes the old page's
        // newState; 1,025 absent receipts behind it lose the oldest
        // 1,024 by (observed, id), one at the new cursor stays.
        let old: Vec<V> = (0..1025u32)
            .map(|n| {
                let mut v = vec![0x70u8; 16];
                v[12..].copy_from_slice(&n.to_be_bytes());
                V::By(v)
            })
            .collect();
        ok(m.txn(
            e,
            OWNER,
            &[
                (
                    "s7_email_receipts",
                    vec![acct(), u(34), arr(old[..1].to_vec())],
                ),
                (
                    "s7_email_receipts",
                    vec![acct(), u(30), arr(old[1..].to_vec())],
                ),
                ("s7_email_receipts", vec![acct(), u(35), ids(&[0x34])]),
            ],
        ));
        set_done(m, e, &(0..16).collect::<Vec<_>>());
        let call = plan_advance(
            m,
            e,
            (1, 3),
            40,
            &[0x61],
            Next::Changes {
                state: 40,
                more: false,
            },
            Next::Changes {
                state: 35,
                more: true,
            },
        )
        .unwrap()
        .unwrap();
        ok(m.txn(e, PUB, &[call]));
        let s3 = state(m, e, ACCT);
        progress[1] = V::U(35);
        assert_eq!(s3["progress"], vec![progress.clone()]);
        // Kept: the one at 34 (the 1,025th by (observed, id)), the one
        // at the cursor, and 0x32 and 0x33 ... which were at 20 and 21,
        // behind 35: of the 1,028 behind, the oldest 1,024 go.
        let mut behind: Vec<(u64, V)> = vec![(20, id(0x32)), (21, id(0x33)), (34, old[0].clone())];
        behind.extend(old[1..].iter().map(|v| (30, v.clone())));
        behind.sort();
        let mut kept: Vec<Vec<V>> = behind[1024..]
            .iter()
            .map(|(at, v)| absent_receipt(v.clone(), *at))
            .collect();
        kept.push(absent_receipt(id(0x34), 35));
        kept.sort();
        assert_eq!(s3["email_receipts"], kept);
        assert_eq!(s3["pending"][0][1], V::U(4));
    });
}

#[test]
fn a_page_transition_s_guards_refuse_and_apply_nothing() {
    with_replica(|m, _, e, _| {
        let stale = m.code("stale");
        set_done(m, e, &[0, 1, 2, 3, 4, 5]);
        let call = plan_advance(
            m,
            e,
            (1, 1),
            25,
            &[0x46],
            Next::Inventory(None),
            Next::Inventory(Some(cursor('a'))),
        )
        .unwrap()
        .unwrap();
        let before = state(m, e, ACCT);
        // Each pin: generation, page, bitmap, cursor (a value where
        // none is, and another), phase, Email cursor.
        for (arg, value) in [
            (1, u(2)),
            (2, u(2)),
            (3, a(bitmap(&[0, 1, 2, 3, 4]))),
            (4, s(&cursor('b'))),
            (5, bool_(true)),
            (6, u(19)),
        ] {
            let mut c = call.clone();
            c.1[arg] = value;
            refused(m.txn(e, PUB, &[c]), 0, stale);
            assert_eq!(state(m, e, ACCT), before);
        }
        // An effect's bitmap written since the snapshot: stale.
        set_done(m, e, &[0, 1, 2, 3, 4, 5, 6]);
        let before = state(m, e, ACCT);
        refused(m.txn(e, PUB, std::slice::from_ref(&call)), 0, stale);
        assert_eq!(state(m, e, ACCT), before);
        set_done(m, e, &[0, 1, 2, 3, 4, 5]);
        ok(m.txn(e, PUB, std::slice::from_ref(&call)));
        // The same transition again: the page has moved on.
        let before = state(m, e, ACCT);
        refused(m.txn(e, PUB, &[call]), 0, stale);
        assert_eq!(state(m, e, ACCT), before);
        // The progress's cursor null, as a changes page holds it.
        set_done(m, e, &[0]);
        let call = plan_advance(
            m,
            e,
            (1, 2),
            35,
            &[0x50],
            Next::Changes {
                state: 35,
                more: false,
            },
            Next::Changes {
                state: 20,
                more: false,
            },
        )
        .unwrap()
        .unwrap();
        ok(m.txn(e, PUB, &[call]));
        set_done(m, e, &[0]);
        let call = plan_advance(
            m,
            e,
            (1, 3),
            40,
            &[0x51],
            Next::Changes {
                state: 40,
                more: false,
            },
            Next::Changes {
                state: 35,
                more: false,
            },
        )
        .unwrap()
        .unwrap();
        let before = state(m, e, ACCT);
        // A cursor where the progress holds none: another, and an empty
        // one, which is not null either.
        for value in [s(&cursor('a')), s("")] {
            let mut c = call.clone();
            c.1[4] = value;
            refused(m.txn(e, PUB, &[c]), 0, stale);
            assert_eq!(state(m, e, ACCT), before);
        }
        ok(m.txn(e, PUB, &[call]));
    });
}

// ---- an Email effect ----------------------------------------------------------------

#[derive(Clone)]
struct Mail {
    blob: u8,
    thread: u8,
    received: i64,
    mailboxes: Vec<u8>,
    keywords: Vec<String>,
    body: Option<Vec<u8>>,
    length: u64,
    digest: V,
    derived: bool,
}

#[derive(Clone)]
struct Effect {
    email: u8,
    ticket: (u64, u64),
    observed: u64,
    digest: u8,
    mail: Option<Mail>,
}

fn mail(blob: u8, thread: u8, mailboxes: &[u8], keywords: &[&str], body: &[u8]) -> Mail {
    Mail {
        blob,
        thread,
        received: 5_000 + i64::from(blob),
        mailboxes: mailboxes.to_vec(),
        keywords: keywords.iter().map(|k| k.to_string()).collect(),
        body: Some(body.to_vec()),
        length: body.len() as u64,
        digest: sha(body),
        derived: false,
    }
}

fn effect(email: u8, observed: u64, digest: u8, mail: Option<Mail>) -> Effect {
    Effect {
        email,
        ticket: (1, 1),
        observed,
        digest,
        mail,
    }
}

fn identity(m: &Mail) -> V {
    let mut v = vec![m.blob; 16];
    v.extend([m.thread; 16]);
    v.extend(m.received.to_be_bytes());
    V::By(v)
}

const PART: &[u8] = b"part table";

/// What apply decides from the snapshot: the Txn's calls, the bodies
/// they upload, and the sequence it writes at.
struct Apply {
    calls: Vec<Call>,
    bodies: Vec<Vec<u8>>,
    next: u64,
}

/// The port of postgres_replica_apply::apply: its reads in a snapshot,
/// its decisions over them, and the Txn.
fn plan_apply(m: &mut Mta<'_>, e: &Eng<'_>, eff: &Effect) -> Result<Apply, &'static str> {
    plan_apply_with(m, e, eff, true)
}

/// plan_apply, with mailboxes()'s Capacity past 256 memberships checked
/// or, to send what the statements must refuse, not.
fn plan_apply_with(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    eff: &Effect,
    capped: bool,
) -> Result<Apply, &'static str> {
    let account = m.query(e, PUB, "account_state", &[acct()]);
    let old = account[0][0].u();
    let progress = m.query(e, PUB, "replica_progress", &[acct()]);
    let generation = progress[0][5].u();
    let pending = m.query(e, PUB, "replica_pending", &[acct()]);
    let q = pending.first().ok_or("stale")?;
    // Pending::applied.
    if (q[0].u(), q[1].u()) != eff.ticket || eff.observed < q[3].u() {
        return Err("stale");
    }
    let page: Vec<&[u8]> = q[4].by().chunks(16).collect();
    let index = page
        .binary_search(&&[eff.email; 16][..])
        .map_err(|_| "stale")?;
    let mut done = q[5].by().to_vec();
    done[index / 8] |= 1 << (index % 8);
    let ident = eff.mail.as_ref().map(identity);
    let receipt = m.query(e, PUB, "replica_email_receipt", &[acct(), a(id(eff.email))]);
    let existing = m.query(e, PUB, "replica_email", &[acct(), a(id(eff.email))]);
    let existing = existing.first().cloned();
    let mut equal = false;
    match receipt.first() {
        Some(r) => {
            let present = r[3].b();
            if r[0].u() > generation || r[0].u() == 0 || present != existing.is_some() {
                return Err("integrity");
            }
            if r[1].u() > eff.observed {
                return Err("stale");
            }
            if let (V::By(saved), Some(V::By(now))) = (&r[4], &ident) {
                if saved != now {
                    return Err("integrity");
                }
            }
            equal = if present {
                r[2] == bytes(eff.digest, 32)
            } else {
                eff.mail.is_none()
            };
            if r[1].u() == eff.observed && !equal {
                return Err("integrity");
            }
            if equal && present != eff.mail.is_some() {
                return Err("integrity");
            }
        }
        None => {
            if existing.is_some() {
                return Err("integrity");
            }
        }
    }
    let changed = !equal && (existing.is_some() || eff.mail.is_some());
    if let Some(x) = &existing {
        if x[3].u() > old {
            return Err("integrity");
        }
    }
    let next = if changed {
        old.checked_add(1).ok_or("capacity")?
    } else {
        old
    };
    let created = eff.mail.is_some() && existing.is_none();
    let destroyed = eff.mail.is_none() && existing.is_some() && changed;
    let mut calls: Vec<Call> = vec![(
        "replica_apply_begin",
        vec![
            acct(),
            u(old),
            bool_(changed),
            u(eff.ticket.0),
            u(eff.ticket.1),
            a(q[5].clone()),
            a(V::By(done)),
            a(id(eff.email)),
            receipt.first().map_or(null(), |r| a(r[1].clone())),
            u(eff.observed),
            eff.mail
                .as_ref()
                .map_or(null(), |_| a(bytes(eff.digest, 32))),
            bool_(eff.mail.is_some()),
            ident.clone().map_or(null(), a),
            bool_(created),
            bool_(destroyed),
        ],
    )];
    let mut bodies = vec![];
    let mut blob_added = false;
    if let Some(ml) = &eff.mail {
        if let Some(x) = &existing {
            if x[0] != id(ml.blob) || x[1] != id(ml.thread) || x[2] != V::T(ml.received) {
                return Err("integrity");
            }
        }
        if ml.mailboxes.is_empty() || ml.mailboxes.len() > 256 {
            return Err("capacity");
        }
        calls.push((
            "replica_mailboxes_held",
            vec![acct(), u(old), ids(&ml.mailboxes)],
        ));
        let ident_row = m.query(e, PUB, "replica_blob_identity", &[acct(), a(id(ml.blob))]);
        if let Some(r) = ident_row.first() {
            if r[0] != V::U(ml.length) || r[1] != ml.digest {
                return Err("integrity");
            }
        }
        let blob = m.query(e, PUB, "blob_read", &[acct(), a(id(ml.blob))]);
        if let Some(b) = blob.first() {
            if ident_row.is_empty()
                || b[0] != V::U(ml.length)
                || b[1] != ml.digest
                || b[3].u() > old
            {
                return Err("integrity");
            }
        } else {
            if existing.is_some() {
                return Err("integrity");
            }
            let body = ml.body.as_ref().ok_or("missing_body")?;
            calls.push((
                "replica_blob_add",
                vec![
                    acct(),
                    u(next),
                    a(id(ml.blob)),
                    a(V::Blob(td_db::checksum::sha256(body))),
                    u(ml.length),
                    a(ml.digest.clone()),
                    bool_(!ident_row.is_empty()),
                ],
            ));
            bodies.push(body.clone());
            blob_added = true;
        }
    }
    if changed {
        let old_boxes = m.query(e, PUB, "email_memberships", &[acct(), ids(&[eff.email])]);
        if capped && old_boxes.len() > 256 {
            return Err("capacity");
        }
        let mut affected: Vec<V> = old_boxes.iter().map(|r| r[1].clone()).collect();
        match (&existing, &eff.mail) {
            (Some(_), Some(ml)) | (None, Some(ml)) => {
                let thread = m.query(e, PUB, "thread_state", &[acct(), a(id(ml.thread))]);
                if let Some(t) = thread.first() {
                    if t[0].u() > old {
                        return Err("integrity");
                    }
                }
                if existing.is_some() && thread.is_empty() {
                    return Err("integrity");
                }
                calls.push((
                    "replica_email_put",
                    vec![
                        acct(),
                        u(next),
                        a(id(eff.email)),
                        a(id(ml.blob)),
                        a(id(ml.thread)),
                        t(ml.received),
                        bool_(existing.is_none()),
                        bool_(thread.is_empty()),
                        ids(&ml.mailboxes),
                    ],
                ));
                // Leave two slots for $seen and $flagged.
                if ml.keywords.len() > 1022 {
                    return Err("capacity");
                }
                if !ml.keywords.is_empty() {
                    calls.push((
                        "replica_keywords",
                        vec![
                            acct(),
                            u(next),
                            a(id(eff.email)),
                            arr(ml.keywords.iter().map(|k| txt(k)).collect()),
                        ],
                    ));
                }
                if blob_added && ml.derived {
                    let fields = arr(vec![
                        V::By(b"subject".to_vec()),
                        V::By(b"from".to_vec()),
                        V::By(b"to".to_vec()),
                        V::By(b"date".to_vec()),
                    ]);
                    calls.push((
                        "receive_summaries",
                        vec![
                            ids(&[ACCT]),
                            a(id(eff.email)),
                            a(id(ml.blob)),
                            u(3),
                            u(ml.length),
                            a(ml.digest.clone()),
                            fields,
                        ],
                    ));
                    calls.push((
                        "receive_interpretations",
                        vec![
                            ids(&[ACCT]),
                            a(id(eff.email)),
                            a(id(ml.blob)),
                            u(1),
                            u(ml.length),
                            a(ml.digest.clone()),
                            u(23),
                            a(V::Blob(td_db::checksum::sha256(PART))),
                            a(V::By(vec![0xAB; 32])),
                            a(bytes(0x78, 32)),
                        ],
                    ));
                    bodies.push(PART.to_vec());
                }
                affected.extend(ml.mailboxes.iter().map(|b| id(*b)));
            }
            (Some(x), None) => {
                calls.push((
                    "replica_email_remove",
                    vec![acct(), u(next), a(id(eff.email)), a(x[0].clone())],
                ));
                calls.push((
                    "threads_settle",
                    vec![acct(), u(next), u(1), arr(vec![x[1].clone()])],
                ));
            }
            (None, None) => return Err("integrity"),
        }
        affected.sort();
        affected.dedup();
        for (k, chunk) in affected.chunks(256).enumerate() {
            calls.push((
                "mailboxes_touch",
                vec![acct(), u(next), u(2 + 256 * k as u64), arr(chunk.to_vec())],
            ));
        }
    }
    Ok(Apply {
        calls,
        bodies,
        next,
    })
}

fn send(m: &mut Mta<'_>, db: &SDb<'_>, e: &mut Eng<'_>, plan: &Apply) -> End {
    let tickets: Vec<_> = plan.bodies.iter().map(|b| upload(db, b)).collect();
    let up: Vec<Upload<'_>> = tickets
        .iter()
        .map(|t| Upload {
            add: t.add(),
            trigrams: None,
        })
        .collect();
    m.txn_op(e, PUB, [0; 16], &plan.calls, &up)
}

fn apply(m: &mut Mta<'_>, db: &SDb<'_>, e: &mut Eng<'_>, eff: &Effect) -> End {
    match plan_apply(m, e, eff) {
        Ok(plan) => {
            let end = send(m, db, e, &plan);
            if let End::Committed(rows) = &end {
                assert_eq!(rows[0], vec![V::U(plan.next)]);
            }
            end
        }
        Err(why) => End::Other(why.to_string()),
    }
}

fn email_row(email: u8, ml: &Mail, changed: u64) -> Vec<V> {
    vec![
        id(email),
        id(ml.blob),
        id(ml.thread),
        V::T(ml.received),
        V::U(3),
        V::N,
        V::U(changed),
    ]
}

fn present_receipt(email: u8, observed: u64, digest: u8, ml: &Mail) -> Vec<V> {
    vec![
        id(email),
        V::U(1),
        V::U(observed),
        bytes(digest, 32),
        V::B(true),
        identity(ml),
    ]
}

fn set_row(st: &mut State, table: &'static str, i: usize, col: usize, v: V) {
    st.get_mut(table).unwrap()[i][col] = v;
}

#[test]
fn an_email_effect_publishes_what_postgres_publishes() {
    with_replica(|m, db, e, _| {
        let s0 = state(m, e, ACCT);
        // A new email: a new body with its derived rows, a new thread,
        // two mailboxes, two keywords.
        let mut m1 = mail(
            0x60,
            0x50,
            &[M_INBOX, M_ARCHIVE],
            &["$seen", "work"],
            b"hello",
        );
        m1.derived = true;
        ok(apply(m, db, e, &effect(0x40, 21, 0xD1, Some(m1.clone()))));
        let s1 = state(m, e, ACCT);
        super::counters::assert_counted(m, e, &id(ACCT), "s1");
        let mut want = s0.clone();
        want.insert("accounts", vec![vec![V::U(2), V::U(0)]]);
        want.insert(
            "usage",
            vec![vec![V::U(5), V::U(1), V::U(0), V::U(0), V::U(0)]],
        );
        set_row(&mut want, "progress", 0, 6, V::U(1));
        set_row(&mut want, "progress", 0, 7, V::U(2));
        set_row(&mut want, "pending", 0, 5, bitmap(&[0]));
        want.insert("blob_ids", vec![vec![id(0x60)]]);
        want.insert(
            "blobs",
            vec![vec![
                id(0x60),
                V::U(5),
                sha(b"hello"),
                V::T(NOW),
                V::U(2),
                V::Blob(td_db::checksum::sha256(b"hello")),
            ]],
        );
        want.insert("identities", vec![vec![id(0x60), V::U(5), sha(b"hello")]]);
        want.insert("emails", vec![email_row(0x40, &m1, 2)]);
        want.insert("threads", vec![vec![id(0x50), V::U(2)]]);
        want.insert(
            "memberships",
            vec![
                vec![id(0x40), id(M_INBOX), V::U(2)],
                vec![id(0x40), id(M_ARCHIVE), V::U(2)],
            ],
        );
        want.insert(
            "keywords",
            vec![
                vec![id(0x40), txt("$seen"), V::U(2)],
                vec![id(0x40), txt("work"), V::U(2)],
            ],
        );
        let mut changes = s0["changes"].clone();
        changes.extend([
            change(2, 0, 3, 1, 0x40),
            change(2, 1, 2, 1, 0x50),
            change(2, 2, 1, 2, M_INBOX),
            change(2, 3, 1, 2, M_ARCHIVE),
        ]);
        want.insert("changes", changes);
        set_row(&mut want, "mailboxes", 0, 6, V::U(2));
        set_row(&mut want, "mailboxes", 1, 6, V::U(2));
        want.insert(
            "summaries",
            vec![vec![id(0x60), V::U(3), V::U(5), sha(b"hello")]],
        );
        want.insert("interpretations", vec![vec![id(0x60), V::U(1), V::U(23)]]);
        want.insert("email_receipts", vec![present_receipt(0x40, 21, 0xD1, &m1)]);
        assert_eq!(s1, want);
        // The same observation again: nothing changes, no sequence.
        ok(apply(m, db, e, &effect(0x40, 21, 0xD1, Some(m1.clone()))));
        assert_eq!(state(m, e, ACCT), s1);
        // A newer observation of the same content: only the receipt's
        // observation; the body is reused (no bytes needed).
        let mut reuse = m1.clone();
        reuse.body = None;
        ok(apply(
            m,
            db,
            e,
            &effect(0x40, 25, 0xD1, Some(reuse.clone())),
        ));
        let mut want = s1.clone();
        set_row(&mut want, "email_receipts", 0, 2, V::U(25));
        assert_eq!(state(m, e, ACCT), want);
        // Changed: moved to Child, other keywords. Memberships and
        // keywords replaced; the old and new mailboxes touched in id
        // order from operation 2.
        let m2 = Mail {
            mailboxes: vec![M_CHILD],
            keywords: vec!["$flagged".into()],
            ..reuse.clone()
        };
        ok(apply(m, db, e, &effect(0x40, 26, 0xD2, Some(m2.clone()))));
        let s2 = state(m, e, ACCT);
        super::counters::assert_counted(m, e, &id(ACCT), "s2");
        let mut want = s1.clone();
        want.insert("accounts", vec![vec![V::U(3), V::U(0)]]);
        set_row(&mut want, "emails", 0, 6, V::U(3));
        want.insert("threads", vec![vec![id(0x50), V::U(3)]]);
        want.insert("memberships", vec![vec![id(0x40), id(M_CHILD), V::U(3)]]);
        want.insert("keywords", vec![vec![id(0x40), txt("$flagged"), V::U(3)]]);
        want.get_mut("changes").unwrap().extend([
            change(3, 0, 3, 2, 0x40),
            change(3, 1, 2, 2, 0x50),
            change(3, 2, 1, 2, M_INBOX),
            change(3, 3, 1, 2, M_ARCHIVE),
            change(3, 4, 1, 2, M_CHILD),
        ]);
        for i in 0..3 {
            set_row(&mut want, "mailboxes", i, 6, V::U(3));
        }
        want.insert("email_receipts", vec![present_receipt(0x40, 26, 0xD2, &m2)]);
        assert_eq!(s2, want);
        // A second email of the same body and thread: no blob written,
        // its receipt and email counted.
        let m3 = Mail {
            mailboxes: vec![M_INBOX],
            keywords: vec![],
            received: m1.received,
            ..reuse.clone()
        };
        ok(apply(m, db, e, &effect(0x41, 27, 0xD3, Some(m3.clone()))));
        let s3 = state(m, e, ACCT);
        super::counters::assert_counted(m, e, &id(ACCT), "s3");
        let mut want = s2.clone();
        want.insert("accounts", vec![vec![V::U(4), V::U(0)]]);
        set_row(&mut want, "progress", 0, 6, V::U(2));
        set_row(&mut want, "progress", 0, 7, V::U(3));
        set_row(&mut want, "pending", 0, 5, bitmap(&[0, 1]));
        want.get_mut("emails")
            .unwrap()
            .push(email_row(0x41, &m3, 4));
        want.insert("threads", vec![vec![id(0x50), V::U(4)]]);
        want.get_mut("memberships")
            .unwrap()
            .push(vec![id(0x41), id(M_INBOX), V::U(4)]);
        want.get_mut("changes").unwrap().extend([
            change(4, 0, 3, 1, 0x41),
            change(4, 1, 2, 2, 0x50),
            change(4, 2, 1, 2, M_INBOX),
        ]);
        set_row(&mut want, "mailboxes", 0, 6, V::U(4));
        want.get_mut("email_receipts")
            .unwrap()
            .push(present_receipt(0x41, 27, 0xD3, &m3));
        assert_eq!(s3, want);
        // The first removed: its rows go, the thread stays (the second
        // holds it), the shared body stays; the receipt keeps the
        // identity.
        ok(apply(m, db, e, &effect(0x40, 28, 0xD4, None)));
        let s4 = state(m, e, ACCT);
        super::counters::assert_counted(m, e, &id(ACCT), "s4");
        let mut want = s3.clone();
        want.insert("accounts", vec![vec![V::U(5), V::U(0)]]);
        set_row(&mut want, "progress", 0, 6, V::U(1));
        set_row(&mut want, "progress", 0, 7, V::U(2));
        want.insert("emails", vec![email_row(0x41, &m3, 4)]);
        want.insert("threads", vec![vec![id(0x50), V::U(5)]]);
        want.insert("memberships", vec![vec![id(0x41), id(M_INBOX), V::U(4)]]);
        want.insert("keywords", vec![]);
        want.get_mut("changes").unwrap().extend([
            change(5, 0, 3, 3, 0x40),
            change(5, 1, 2, 2, 0x50),
            change(5, 2, 1, 2, M_CHILD),
        ]);
        set_row(&mut want, "mailboxes", 2, 6, V::U(5));
        want.insert(
            "email_receipts",
            vec![
                vec![
                    id(0x40),
                    V::U(1),
                    V::U(28),
                    V::N,
                    V::B(false),
                    identity(&m2),
                ],
                present_receipt(0x41, 27, 0xD3, &m3),
            ],
        );
        assert_eq!(s4, want);
        // The second removed: the thread goes and the body is collected
        // with its derived rows; usage and both receipts released; the
        // reservation and identity stay.
        ok(apply(m, db, e, &effect(0x41, 29, 0xD5, None)));
        let s5 = state(m, e, ACCT);
        super::counters::assert_counted(m, e, &id(ACCT), "s5");
        let mut want = s4.clone();
        want.insert("accounts", vec![vec![V::U(6), V::U(0)]]);
        want.insert("usage", vec![vec![V::U(0); 5]]);
        set_row(&mut want, "progress", 0, 6, V::U(0));
        set_row(&mut want, "progress", 0, 7, V::U(0));
        for t in [
            "emails",
            "threads",
            "memberships",
            "blobs",
            "summaries",
            "interpretations",
        ] {
            want.insert(t, vec![]);
        }
        want.get_mut("changes").unwrap().extend([
            change(6, 0, 3, 3, 0x41),
            change(6, 1, 2, 3, 0x50),
            change(6, 2, 1, 2, M_INBOX),
        ]);
        set_row(&mut want, "mailboxes", 0, 6, V::U(6));
        set_row(&mut want, "email_receipts", 1, 2, V::U(29));
        set_row(&mut want, "email_receipts", 1, 3, V::N);
        set_row(&mut want, "email_receipts", 1, 4, V::B(false));
        assert_eq!(s5, want);
        // Copied again: the retained identity makes it a reserved write
        // (the blob_ids row kept, none inserted), its thread new again.
        let m6 = Mail {
            mailboxes: vec![M_ARCHIVE],
            keywords: vec![],
            body: Some(b"hello".to_vec()),
            ..m2.clone()
        };
        ok(apply(m, db, e, &effect(0x40, 30, 0xD6, Some(m6.clone()))));
        let s6 = state(m, e, ACCT);
        super::counters::assert_counted(m, e, &id(ACCT), "s6");
        let mut want = s5.clone();
        want.insert("accounts", vec![vec![V::U(7), V::U(0)]]);
        want.insert(
            "usage",
            vec![vec![V::U(5), V::U(1), V::U(0), V::U(0), V::U(0)]],
        );
        set_row(&mut want, "progress", 0, 6, V::U(1));
        set_row(&mut want, "progress", 0, 7, V::U(2));
        want.insert(
            "blobs",
            vec![vec![
                id(0x60),
                V::U(5),
                sha(b"hello"),
                V::T(NOW),
                V::U(7),
                V::Blob(td_db::checksum::sha256(b"hello")),
            ]],
        );
        // The body is new again, so its derived rows are written again.
        want.insert("summaries", s1["summaries"].clone());
        want.insert("interpretations", s1["interpretations"].clone());
        want.insert("emails", vec![email_row(0x40, &m6, 7)]);
        want.insert("threads", vec![vec![id(0x50), V::U(7)]]);
        want.insert("memberships", vec![vec![id(0x40), id(M_ARCHIVE), V::U(7)]]);
        want.get_mut("changes").unwrap().extend([
            change(7, 0, 3, 1, 0x40),
            change(7, 1, 2, 1, 0x50),
            change(7, 2, 1, 2, M_ARCHIVE),
        ]);
        set_row(&mut want, "mailboxes", 1, 6, V::U(7));
        want.get_mut("email_receipts").unwrap()[0] = present_receipt(0x40, 30, 0xD6, &m6);
        assert_eq!(s6, want);
        // An absence of an email never copied: a receipt, no change.
        ok(apply(m, db, e, &effect(0x42, 31, 0xD7, None)));
        let s7 = state(m, e, ACCT);
        super::counters::assert_counted(m, e, &id(ACCT), "s7");
        let mut want = s6.clone();
        set_row(&mut want, "pending", 0, 5, bitmap(&[0, 1, 2]));
        want.get_mut("email_receipts").unwrap().push(vec![
            id(0x42),
            V::U(1),
            V::U(31),
            V::N,
            V::B(false),
            V::N,
        ]);
        assert_eq!(s7, want);
        // td-mta's own refusals: another identity under the receipt
        // (Integrity), an older observation (Stale), conflicting data at
        // the receipt's observation (Integrity), a new body without
        // bytes (MissingBody), an id outside the page (Stale).
        let other = Mail {
            received: 1,
            ..m6.clone()
        };
        let none = |m: &mut Mta<'_>, e: &Eng<'_>, eff: &Effect| plan_apply(m, e, eff).err();
        assert_eq!(
            none(m, e, &effect(0x40, 32, 0xD8, Some(other))),
            Some("integrity")
        );
        assert_eq!(
            none(m, e, &effect(0x40, 29, 0xD6, Some(m6.clone()))),
            Some("stale")
        );
        assert_eq!(
            none(m, e, &effect(0x40, 30, 0xD8, Some(m6.clone()))),
            Some("integrity")
        );
        let mut fresh = mail(0x61, 0x51, &[M_INBOX], &[], b"new");
        fresh.body = None;
        assert_eq!(
            none(m, e, &effect(0x43, 32, 0xD9, Some(fresh))),
            Some("missing_body")
        );
        assert_eq!(none(m, e, &effect(0x49, 32, 0xD9, None)), Some("stale"));
        assert_eq!(state(m, e, ACCT), s7);
    });
}

#[test]
fn an_email_effect_keeps_the_counts() {
    with_replica(|m, db, e, _| {
        let counted = |m: &mut Mta<'_>, e: &Eng<'_>, what: &str| {
            super::counters::assert_counted(m, e, &id(ACCT), what)
        };
        // Unread in two mailboxes, then moved while unread: the left
        // mailboxes lose its unread count and thread.
        let m1 = mail(0x60, 0x50, &[M_INBOX, M_ARCHIVE], &["work"], b"hello");
        ok(apply(m, db, e, &effect(0x40, 21, 0xD1, Some(m1.clone()))));
        counted(m, e, "unread in two");
        let m2 = Mail {
            mailboxes: vec![M_CHILD, M_INBOX],
            body: None,
            ..m1.clone()
        };
        ok(apply(m, db, e, &effect(0x40, 22, 0xD2, Some(m2.clone()))));
        counted(m, e, "moved unread");
        // Read by $seen, then by $draft alone, then unread again, each
        // with a move.
        let steps: [(&[u8], &[&str], u64, u8); 3] = [
            (&[M_ARCHIVE], &["$seen"], 23, 0xD3),
            (&[M_ARCHIVE, M_CHILD], &["$draft", "work"], 24, 0xD4),
            (&[M_INBOX], &[], 25, 0xD5),
        ];
        for (boxes, words, observed, digest) in steps {
            let next = Mail {
                mailboxes: boxes.to_vec(),
                keywords: words.iter().map(|k| k.to_string()).collect(),
                ..m2.clone()
            };
            ok(apply(m, db, e, &effect(0x40, observed, digest, Some(next))));
            counted(m, e, &format!("observation {observed}"));
        }
        ok(apply(m, db, e, &effect(0x40, 26, 0xD6, None)));
        counted(m, e, "removed");
    });
}

#[test]
fn an_email_effect_s_guards_refuse_and_apply_nothing() {
    with_replica(|m, db, e, _| {
        let (stale, integrity) = (m.code("stale"), m.code("integrity"));
        let new_mail = |blob: u8, body: &[u8]| mail(blob, 0x50, &[M_INBOX], &["k"], body);
        // Two publishers on one snapshot: the second is stale.
        let p1 = plan_apply(m, e, &effect(0x40, 21, 0xD1, Some(new_mail(0x60, b"one")))).unwrap();
        let p2 = plan_apply(m, e, &effect(0x41, 21, 0xD2, Some(new_mail(0x61, b"two")))).unwrap();
        ok(send(m, db, e, &p1));
        let before = state(m, e, ACCT);
        refused(send(m, db, e, &p2), 0, stale);
        assert_eq!(state(m, e, ACCT), before);
        // Two unchanged effects on one snapshot: the bitmap tells them
        // apart where the sequence cannot.
        let q1 = plan_apply(m, e, &effect(0x42, 22, 0xD3, None)).unwrap();
        let q2 = plan_apply(m, e, &effect(0x43, 22, 0xD4, None)).unwrap();
        assert_eq!((q1.next, q2.next), (2, 2));
        ok(send(m, db, e, &q1));
        let before = state(m, e, ACCT);
        refused(send(m, db, e, &q2), 0, stale);
        assert_eq!(state(m, e, ACCT), before);
        // The head's pins, each alone: the ticket, the bitmap, the
        // receipt (none where there is one, another observation, one
        // where there is none).
        let p = plan_apply(m, e, &effect(0x40, 23, 0xD1, Some(new_mail(0x60, b"one")))).unwrap();
        let p_new = plan_apply(m, e, &effect(0x44, 23, 0xD5, None)).unwrap();
        for (plan, arg, value) in [
            (&p, 3, u(2)),
            (&p, 4, u(2)),
            (&p, 5, a(bitmap(&[]))),
            (&p, 8, null()),
            (&p, 8, u(20)),
            (&p_new, 8, u(1)),
        ] {
            let mut c = plan.calls.clone();
            c[0].1[arg] = value;
            let plan = Apply {
                calls: c,
                bodies: plan.bodies.clone(),
                next: plan.next,
            };
            refused(send(m, db, e, &plan), 0, stale);
            assert_eq!(state(m, e, ACCT), before);
        }
        // created and destroyed at once.
        let mut c = p_new.calls.clone();
        c[0].1[13] = bool_(true);
        c[0].1[14] = bool_(true);
        refused(m.txn(e, PUB, &c), 0, integrity);
        assert_eq!(state(m, e, ACCT), before);
        // A removal with nothing counted: the release would underflow.
        ok(m.txn(e, OWNER, &[("s7_counts", vec![acct(), u(0), u(0)])]));
        let before = state(m, e, ACCT);
        let p = plan_apply(m, e, &effect(0x40, 23, 0xDF, None)).unwrap();
        refused(send(m, db, e, &p), 0, integrity);
        assert_eq!(state(m, e, ACCT), before);
        // The collected body's usage short of its length.
        ok(m.txn(
            e,
            OWNER,
            &[
                ("s7_counts", vec![acct(), u(1), u(2)]),
                ("s7_usage", vec![acct(), u(2), u(1)]),
            ],
        ));
        let before = state(m, e, ACCT);
        let p = plan_apply(m, e, &effect(0x40, 23, 0xDF, None)).unwrap();
        let remove = p
            .calls
            .iter()
            .position(|c| c.0 == "replica_email_remove")
            .unwrap();
        refused(send(m, db, e, &p), remove as u16, integrity);
        assert_eq!(state(m, e, ACCT), before);
        // ... and the collected body's receipt not counted.
        ok(m.txn(
            e,
            OWNER,
            &[
                ("s7_counts", vec![acct(), u(1), u(1)]),
                ("s7_usage", vec![acct(), u(3), u(1)]),
            ],
        ));
        let before = state(m, e, ACCT);
        refused(send(m, db, e, &p), remove as u16, integrity);
        assert_eq!(state(m, e, ACCT), before);
        // With both right, it commits; a lease keeps the body.
        ok(m.txn(e, OWNER, &[("s7_counts", vec![acct(), u(1), u(2)])]));
        ok(m.txn(e, OWNER, &[("s7_lease", vec![acct(), a(id(0x60))])]));
        ok(send(m, db, e, &p));
        let s = state(m, e, ACCT);
        assert_eq!(s["blobs"].len(), 1);
        assert_eq!(s["progress"][0][6..], [V::U(0), V::U(1)]);
        assert_eq!(s["usage"][0][..2], [V::U(3), V::U(1)]);
    });
}

#[test]
fn an_email_effect_s_quotas_are_postgres_s() {
    let limit = 1u64 << 20;
    let new_mail = |blob: u8, body: &[u8]| mail(blob, 0x50, &[M_INBOX], &[], body);
    // The email count: one short of its limit commits, at it refuses.
    for (emails, receipts, end) in [
        (limit - 1, 0, None),
        (limit, 0, Some(0)),
        // The receipt count, charged once in the head and once for the
        // body: two short commits, one short refuses at the body, at
        // the limit in the head.
        (0, limit - 2, None),
        (0, limit - 1, Some(2)),
        (0, limit, Some(0)),
    ] {
        with_replica(|m, db, e, _| {
            ok(m.txn(
                e,
                OWNER,
                &[("s7_counts", vec![acct(), u(emails), u(receipts)])],
            ));
            let before = state(m, e, ACCT);
            let end_ = apply(
                m,
                db,
                e,
                &effect(0x40, 21, 0xD1, Some(new_mail(0x60, b"one"))),
            );
            match end {
                None => {
                    ok(end_);
                    let p = state(m, e, ACCT)["progress"][0].clone();
                    assert_eq!(p[6..], [V::U(emails + 1), V::U(receipts + 2)]);
                }
                Some(call) => {
                    refused(end_, call, m.code("quota"));
                    assert_eq!(state(m, e, ACCT), before);
                }
            }
        });
    }
    // The body bytes and blob count against the replica's limits: usage
    // at the cap less the body commits, one byte more refuses; a 0-byte
    // body passes over a full cap; the blob count one short commits, at
    // its limit refuses.
    let body_limit = 1u64 << 30;
    for (body, blobs, bytes_, end) in [
        (body_limit - 3, 0, &b"one"[..], None),
        (body_limit - 2, 0, &b"one"[..], Some(2)),
        (body_limit + 5, 0, &b""[..], None),
        (0, limit - 1, &b"one"[..], None),
        (0, limit, &b"one"[..], Some(2)),
    ] {
        with_replica(|m, db, e, _| {
            ok(m.txn(e, OWNER, &[("s7_usage", vec![acct(), u(body), u(blobs)])]));
            let before = state(m, e, ACCT);
            let end_ = apply(
                m,
                db,
                e,
                &effect(0x40, 21, 0xD1, Some(new_mail(0x60, bytes_))),
            );
            match end {
                None => {
                    ok(end_);
                    let usage = state(m, e, ACCT)["usage"][0].clone();
                    assert_eq!(
                        usage[..2],
                        [V::U(body + bytes_.len() as u64), V::U(blobs + 1)]
                    );
                }
                Some(call) => {
                    refused(end_, call, m.code("quota"));
                    assert_eq!(state(m, e, ACCT), before);
                }
            }
        });
    }
    // The sequence: u64::MAX - 1 advances to u64::MAX; then td-mta's
    // checked_add refuses, and the head refuses a Txn sent anyway.
    with_replica(|m, db, e, _| {
        ok(m.txn(e, OWNER, &[("s7_sequence", vec![acct(), u(u64::MAX - 1)])]));
        ok(apply(
            m,
            db,
            e,
            &effect(0x40, 21, 0xD1, Some(new_mail(0x60, b"one"))),
        ));
        assert_eq!(state(m, e, ACCT)["accounts"][0][0], V::U(u64::MAX));
        assert_eq!(
            plan_apply(m, e, &effect(0x40, 22, 0xD2, None)).err(),
            Some("capacity")
        );
        let before = state(m, e, ACCT);
        let mut p = plan_apply(m, e, &effect(0x41, 22, 0xD3, None)).unwrap();
        p.calls[0].1[2] = bool_(true);
        refused(send(m, db, e, &p), 0, m.code("capacity"));
        assert_eq!(state(m, e, ACCT), before);
    });
}

#[test]
fn an_email_effect_s_mailboxes_and_bodies_are_held() {
    with_replica(|m, db, e, _| {
        let (missing, conflict, integrity, stale) = (
            m.code("missing_mailbox"),
            m.code("conflict"),
            m.code("integrity"),
            m.code("stale"),
        );
        let into = |boxes: &[u8]| mail(0x60, 0x50, boxes, &[], b"one");
        // A mailbox the source removed since the snapshot (a graph
        // marked it absent without a change), one changed after the
        // snapshot's sequence, one there is none of: MissingMailbox at
        // commit, nothing applied.
        let p = plan_apply(
            m,
            e,
            &effect(0x40, 21, 0xD1, Some(into(&[M_INBOX, M_CHILD]))),
        )
        .unwrap();
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s7_mailbox_receipts",
                vec![acct(), u(30), bool_(false), ids(&[M_CHILD])],
            )],
        ));
        let before = state(m, e, ACCT);
        refused(send(m, db, e, &p), 1, missing);
        assert_eq!(state(m, e, ACCT), before);
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s7_mailbox_receipts",
                vec![acct(), u(30), bool_(true), ids(&[M_CHILD])],
            )],
        ));
        let p = plan_apply(m, e, &effect(0x40, 21, 0xD1, Some(into(&[M_TRASH])))).unwrap();
        let before = state(m, e, ACCT);
        refused(send(m, db, e, &p), 1, missing);
        assert_eq!(state(m, e, ACCT), before);
        ok(m.txn(
            e,
            OWNER,
            &[("s7_mailboxes", vec![acct(), u(2), ids(&[M_TRASH])])],
        ));
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s7_mailbox_receipts",
                vec![acct(), u(30), bool_(true), ids(&[M_TRASH])],
            )],
        ));
        let before = state(m, e, ACCT);
        refused(send(m, db, e, &p), 1, missing);
        assert_eq!(state(m, e, ACCT), before);
        // At the snapshot's sequence it is held.
        ok(m.txn(e, OWNER, &[("s7_sequence", vec![acct(), u(2)])]));
        ok(apply(
            m,
            db,
            e,
            &effect(0x40, 21, 0xD1, Some(into(&[M_TRASH]))),
        ));
        // A body id reserved without an identity: Conflict.
        ok(m.txn(e, OWNER, &[("s7_blob_ids", vec![acct(), ids(&[0x61])])]));
        let before = state(m, e, ACCT);
        let other = mail(0x61, 0x51, &[M_INBOX], &[], b"two");
        let p = plan_apply(m, e, &effect(0x41, 22, 0xD2, Some(other))).unwrap();
        refused(send(m, db, e, &p), 2, conflict);
        assert_eq!(state(m, e, ACCT), before);
        // A reused identity of another length or digest: td-mta's
        // Integrity, and the head's for a Txn sent anyway; a fresh write
        // over an identity: Conflict.
        ok(apply(m, db, e, &effect(0x40, 23, 0xD3, None)));
        let before = state(m, e, ACCT);
        assert!(before["blobs"].is_empty() && before["identities"].len() == 1);
        let mut wrong = mail(0x60, 0x50, &[M_INBOX], &[], b"one");
        wrong.length = 4;
        assert_eq!(
            plan_apply(m, e, &effect(0x42, 24, 0xD4, Some(wrong))).err(),
            Some("integrity")
        );
        let right = mail(0x60, 0x50, &[M_INBOX], &[], b"one");
        let p = plan_apply(m, e, &effect(0x42, 24, 0xD4, Some(right))).unwrap();
        assert_eq!(p.calls[2].0, "replica_blob_add");
        for (arg, value, code) in [
            (4, u(4), integrity),
            (5, a(bytes(9, 32)), integrity),
            (6, bool_(false), conflict),
        ] {
            let mut c = p.calls.clone();
            c[2].1[arg] = value;
            let bad = Apply {
                calls: c,
                bodies: p.bodies.clone(),
                next: p.next,
            };
            refused(send(m, db, e, &bad), 2, code);
            assert_eq!(state(m, e, ACCT), before);
        }
        ok(send(m, db, e, &p));
        // An existing email named with another body: Integrity in
        // replica_email_put; keywords for an email not this Txn's, and
        // without the head.
        let before = state(m, e, ACCT);
        let moved = Mail {
            mailboxes: vec![M_ARCHIVE],
            body: None,
            ..mail(0x60, 0x50, &[M_INBOX], &[], b"one")
        };
        let p = plan_apply(m, e, &effect(0x42, 25, 0xD5, Some(moved))).unwrap();
        let put = p
            .calls
            .iter()
            .position(|c| c.0 == "replica_email_put")
            .unwrap();
        let mut c = p.calls.clone();
        c[put].1[3] = a(id(0x61));
        refused(m.txn(e, PUB, &c), put as u16, integrity);
        let mut c = p.calls.clone();
        c.insert(
            put + 1,
            (
                "replica_keywords",
                vec![acct(), u(p.next), a(id(0x43)), arr(vec![txt("k")])],
            ),
        );
        refused(m.txn(e, PUB, &c), put as u16 + 1, integrity);
        let seq = before["accounts"][0][0].u();
        refused(
            m.txn(
                e,
                PUB,
                &[(
                    "replica_keywords",
                    vec![acct(), u(seq + 1), a(id(0x42)), arr(vec![txt("k")])],
                )],
            ),
            0,
            stale,
        );
        assert_eq!(state(m, e, ACCT), before);
    });
}

/// The 255-byte keywords the largest change's Txn frame holds.
const WIDE_KEYWORDS: usize = 946;

/// 256 mailbox ids tagged `tag`.
fn boxes(tag: u8) -> Vec<V> {
    (0..256u16)
        .map(|n| {
            let mut v = vec![tag; 16];
            v[14..].copy_from_slice(&n.to_be_bytes());
            V::By(v)
        })
        .collect()
}

/// Replace 256 memberships and 1,024 keywords including both flags
/// with 256 new memberships and 1,022 keywords in one transaction.
/// Each excess stored membership or keyword blocks replacement.
#[test]
fn the_largest_effect_is_one_txn() {
    with_replica(|m, db, e, _| {
        let (old_boxes, new_boxes) = (boxes(0xB0), boxes(0xC0));
        let words =
            |tag: &str| -> Vec<String> { (0..1022).map(|n| format!("{tag}{n:04}")).collect() };
        ok(m.txn(
            e,
            OWNER,
            &[
                ("s7_mailboxes", vec![acct(), u(1), arr(old_boxes.clone())]),
                ("s7_mailboxes", vec![acct(), u(1), arr(new_boxes.clone())]),
                (
                    "s7_mailbox_receipts",
                    vec![acct(), u(30), bool_(true), arr(old_boxes.clone())],
                ),
                (
                    "s7_mailbox_receipts",
                    vec![acct(), u(30), bool_(true), arr(new_boxes.clone())],
                ),
            ],
        ));
        // Copied with the old set, then changed to the new.
        let first = mail(0x60, 0x50, &[M_INBOX], &[], b"one");
        let mut plan = plan_apply(m, e, &effect(0x40, 21, 0xD1, Some(first))).unwrap();
        // Mailboxes are one repeated byte in Mail; these are 16-byte ids
        // of their own, so the arrays are set here.
        let put = plan
            .calls
            .iter()
            .position(|c| c.0 == "replica_email_put")
            .unwrap();
        plan.calls[1].1[2] = arr(old_boxes.clone());
        plan.calls[put].1[8] = arr(old_boxes.clone());
        let touch_at = plan
            .calls
            .iter()
            .position(|c| c.0 == "mailboxes_touch")
            .unwrap();
        plan.calls.truncate(touch_at);
        plan.calls.push((
            "replica_keywords",
            vec![
                acct(),
                u(2),
                a(id(0x40)),
                arr(words("a").iter().map(|k| txt(k)).collect()),
            ],
        ));
        plan.calls.push((
            "mailboxes_touch",
            vec![acct(), u(2), u(2), arr(old_boxes.clone())],
        ));
        ok(send(m, db, e, &plan));
        // Fill both flag slots before replacing the email.
        ok(m.txn(
            e,
            "frontend",
            &[
                (
                    "keywords_add",
                    vec![acct(), u(2), a(txt("$seen")), ids(&[0x40])],
                ),
                (
                    "keywords_add",
                    vec![acct(), u(2), a(txt("$flagged")), ids(&[0x40])],
                ),
            ],
        ));
        let s1 = state(m, e, ACCT);
        super::counters::assert_counted(m, e, &id(ACCT), "256 memberships");
        assert_eq!(s1["memberships"].len(), 256);
        assert_eq!(s1["keywords"].len(), 1024);
        // The change: the same calls apply() would send.
        let changed = Mail {
            body: None,
            ..mail(0x60, 0x50, &[M_INBOX], &[], b"one")
        };
        let mut plan = plan_apply(m, e, &effect(0x40, 22, 0xD2, Some(changed))).unwrap();
        let put = plan
            .calls
            .iter()
            .position(|c| c.0 == "replica_email_put")
            .unwrap();
        plan.calls[1].1[2] = arr(new_boxes.clone());
        plan.calls[put].1[8] = arr(new_boxes.clone());
        plan.calls.truncate(put + 1);
        plan.calls.push((
            "replica_keywords",
            vec![
                acct(),
                u(3),
                a(id(0x40)),
                arr(words("b").iter().map(|k| txt(k)).collect()),
            ],
        ));
        let mut affected: Vec<V> = old_boxes.iter().chain(&new_boxes).cloned().collect();
        affected.sort();
        for (k, chunk) in affected.chunks(256).enumerate() {
            plan.calls.push((
                "mailboxes_touch",
                vec![acct(), u(3), u(2 + 256 * k as u64), arr(chunk.to_vec())],
            ));
        }
        ok(send(m, db, e, &plan));
        let s2 = state(m, e, ACCT);
        super::counters::assert_counted(m, e, &id(ACCT), "256 others");
        assert_eq!(
            s2["memberships"],
            new_boxes
                .iter()
                .map(|b| vec![id(0x40), b.clone(), V::U(3)])
                .collect::<Vec<_>>()
        );
        assert_eq!(s2["keywords"].len(), 1022);
        assert!(s2["keywords"]
            .iter()
            .all(|k| matches!(&k[1], V::S(w) if w.starts_with('b'))));
        assert_eq!(
            s2["changes"].iter().filter(|c| c[0] == V::U(3)).count(),
            514
        );
        // The Txn's 256 KiB frame bounds keywords of 255 bytes short of
        // 1,022 (gap 30): beside the change's other calls it holds
        // WIDE_KEYWORDS of them, and not one more.
        let wide = |n: usize| -> Vec<Call> {
            let mut calls = plan.calls.clone();
            let k = calls
                .iter()
                .position(|c| c.0 == "replica_keywords")
                .unwrap();
            calls[k].1[3] = arr((0..n).map(|i| txt(&format!("{i:0>255}"))).collect());
            calls
        };
        // Sent, the sent change's head is stale; one more is not sent.
        let stale = m.code("stale");
        refused(m.txn(e, PUB, &wide(WIDE_KEYWORDS)), 0, stale);
        match m.txn(e, PUB, &wide(WIDE_KEYWORDS + 1)) {
            End::Other(why) => assert!(why.starts_with("NotSent"), "{why}"),
            end => panic!("{end:?}"),
        }
        assert_eq!(state(m, e, ACCT), s2);
        assert!(m
            .encodes(
                "replica_keywords",
                &[
                    acct(),
                    u(1),
                    a(id(1)),
                    arr((0..1023).map(|n| txt(&format!("{n}"))).collect())
                ]
            )
            .is_err());
    });
    // One keyword more than an update deletes, and one membership
    // more: Capacity, nothing applied.
    for extra in ["keyword", "membership"] {
        with_replica(|m, db, e, _| {
            let first = mail(0x60, 0x50, &[M_INBOX], &[], b"one");
            ok(apply(m, db, e, &effect(0x40, 21, 0xD1, Some(first))));
            if extra == "keyword" {
                let mut w: Vec<V> = (0..1025).map(|n| txt(&format!("w{n:04}"))).collect();
                let last = w.split_off(1024);
                ok(m.txn(
                    e,
                    OWNER,
                    &[
                        ("s7_keywords", vec![acct(), a(id(0x40)), u(2), arr(w)]),
                        ("s7_keywords", vec![acct(), a(id(0x40)), u(2), arr(last)]),
                    ],
                ));
            } else {
                let many: Vec<V> = boxes(0xB0)
                    .into_iter()
                    .chain(boxes(0xC0).into_iter().take(1))
                    .collect();
                assert_eq!(many.len(), 257);
                ok(m.txn(
                    e,
                    OWNER,
                    &[
                        ("s7_mailboxes", vec![acct(), u(1), arr(many.clone())]),
                        (
                            "s7_memberships",
                            vec![acct(), a(id(0x40)), u(2), arr(many[..256].to_vec())],
                        ),
                        (
                            "s7_memberships",
                            vec![acct(), a(id(0x40)), u(2), arr(many[256..].to_vec())],
                        ),
                    ],
                ));
            }
            let before = state(m, e, ACCT);
            let moved = Mail {
                body: None,
                mailboxes: vec![M_ARCHIVE],
                ..mail(0x60, 0x50, &[M_INBOX], &[], b"one")
            };
            // td-mta reads more than 256 memberships as Capacity
            // first; the statement refuses one sent anyway.
            let eff = effect(0x40, 22, 0xD2, Some(moved));
            let mut plan = match plan_apply(m, e, &eff) {
                Ok(p) => p,
                Err(why) => {
                    assert_eq!((extra, why), ("membership", "capacity"));
                    plan_apply_with(m, e, &eff, false).unwrap()
                }
            };
            let put = plan
                .calls
                .iter()
                .position(|c| c.0 == "replica_email_put")
                .unwrap();
            plan.calls.truncate(put + 1);
            refused(send(m, db, e, &plan), put as u16, m.code("capacity"));
            assert_eq!(state(m, e, ACCT), before);
        });
    }
}

// ---- the local work read ----------------------------------------------------------

/// A 16-byte id from a number, in order.
fn nid(tag: u8, n: u32) -> V {
    let mut v = vec![0u8; 16];
    v[0] = tag;
    v[1..5].copy_from_slice(&n.to_be_bytes());
    V::By(v)
}

/// Emails `ns` (as `nid(tag, n)`) at `changed`, in Txns of 1,000.
fn seed_many(m: &mut Mta<'_>, e: &mut Eng<'_>, account: u8, tag: u8, ns: &[u32], changed: u64) {
    for chunk in ns.chunks(1000) {
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s7_emails",
                vec![
                    a(id(account)),
                    a(id(0x5F)),
                    a(id(0x6F)),
                    u(changed),
                    arr(chunk.iter().map(|n| nid(tag, *n)).collect()),
                ],
            )],
        ));
    }
}

fn seed_body(m: &mut Mta<'_>, db: &SDb<'_>, e: &mut Eng<'_>, account: u8) {
    let tk = upload(db, b"body");
    let up = [Upload {
        add: tk.add(),
        trigrams: None,
    }];
    ok(m.txn_op(
        e,
        OWNER,
        [0; 16],
        &[(
            "s7_thread_blob",
            vec![
                a(id(account)),
                a(id(0x5F)),
                a(id(0x6F)),
                a(V::Blob(td_db::checksum::sha256(b"body"))),
            ],
        )],
        &up,
    ));
}

/// select_local_work's query, by hand: the page's ids whose bit is
/// clear and whose email exists, in id order, 16 at most.
fn pg_local_work(page: &[V], done: &[u8], emails: &[V]) -> Vec<V> {
    let mut out: Vec<V> = page
        .iter()
        .enumerate()
        .filter(|(i, v)| done[i / 8] & (1 << (i % 8)) == 0 && emails.contains(v))
        .map(|(_, v)| v.clone())
        .collect();
    out.sort();
    out.truncate(16);
    out
}

/// The port: the page decoded from replica_pending, its unfinished ids
/// passed to replica_local_emails (none: no query).
fn local_work(m: &mut Mta<'_>, e: &Eng<'_>) -> Vec<V> {
    let q = m.query(e, PUB, "replica_pending", &[acct()]);
    let page: Vec<V> = q[0][4].by().chunks(16).map(|c| V::By(c.to_vec())).collect();
    let done = q[0][5].by().to_vec();
    let unfinished: Vec<V> = page
        .iter()
        .enumerate()
        .filter(|(i, _)| done[i / 8] & (1 << (i % 8)) == 0)
        .map(|(_, v)| v.clone())
        .collect();
    if unfinished.is_empty() {
        return vec![];
    }
    m.query(e, PUB, "replica_local_emails", &[acct(), arr(unfinished)])
        .into_iter()
        .map(|r| r[0].clone())
        .collect()
}

#[test]
fn local_work_is_select_local_work() {
    with_replica(|m, db, e, _| {
        seed_body(m, db, e, ACCT);
        // A changes page of 1,024 ids; every second email present, every
        // third done.
        let page: Vec<V> = (0..1024u32).map(|n| nid(0x40, n)).collect();
        let present: Vec<u32> = (0..1024u32).filter(|n| n % 2 == 0).collect();
        seed_many(m, e, ACCT, 0x40, &present, 1);
        let emails: Vec<V> = present.iter().map(|n| nid(0x40, *n)).collect();
        let raw: Vec<u8> = page.iter().flat_map(|v| v.by().to_vec()).collect();
        for done_bits in [
            (0..1024).filter(|n| n % 3 == 0).collect::<Vec<usize>>(),
            vec![],
            (0..1014).collect(),
            (0..1024).collect(),
        ] {
            let done = bitmap(&done_bits);
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "s7_page",
                    vec![acct(), a(V::By(raw.clone())), a(done.clone())],
                )],
            ));
            let want = pg_local_work(&page, done.by(), &emails);
            assert_eq!(local_work(m, e), want);
        }
        // Only the last ids unfinished and present: the probes run to
        // the page's end.
        let done = bitmap(&(0..1020).collect::<Vec<_>>());
        ok(m.txn(
            e,
            OWNER,
            &[("s7_page", vec![acct(), a(V::By(raw)), a(done.clone())])],
        ));
        assert_eq!(local_work(m, e), vec![nid(0x40, 1020), nid(0x40, 1022)]);
    });
}

// ---- the source's inventory -------------------------------------------------------

const SRC: u8 = 7;

/// replica_inventory's query, by hand: ids at most `upper`, past
/// `after`, changed at most `base` or after `current`, in id order,
/// `maximum` + 1 at most.
fn pg_inventory(
    emails: &[(V, u64)],
    upper: &V,
    after: Option<&V>,
    base: u64,
    current: u64,
    maximum: usize,
) -> Vec<(V, u64)> {
    let mut rows: Vec<(V, u64)> = emails
        .iter()
        .filter(|(i, c)| i <= upper && after.is_none_or(|a| i > a) && (*c <= base || *c > current))
        .cloned()
        .collect();
    rows.sort();
    rows.truncate(maximum + 1);
    rows
}

/// A cursor: the base, upper and last id.
type Cursor = (u64, V, V);

/// The port of replica_inventory: (ids, next cursor).
fn port_page(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    role: &str,
    cursor: Option<&Cursor>,
    current: u64,
    maximum: usize,
) -> (Vec<(V, u64)>, Option<Cursor>) {
    let src = a(id(SRC));
    let (base, upper, start) = match cursor {
        Some((base, upper, after)) => match successor(after.by()) {
            Some(next) => (*base, upper.clone(), V::By(next)),
            None => return (vec![], None),
        },
        None => match m
            .query(
                e,
                role,
                "replica_inventory_upper",
                std::slice::from_ref(&src),
            )
            .first()
        {
            Some(r) => (current, r[0].clone(), V::By(vec![0; 16])),
            None => return (vec![], None),
        },
    };
    let mut rows = vec![];
    let mut cont: Option<Vec<u8>> = None;
    loop {
        let (d, page, next) = m
            .page(
                e,
                role,
                "replica_inventory_page",
                &[
                    src.clone(),
                    a(upper.clone()),
                    a(start.clone()),
                    u(base),
                    u(current),
                ],
                cont.as_deref(),
            )
            .unwrap();
        rows.extend(page.into_iter().map(|r| (r[0].clone(), r[1].u())));
        if !d.partial || rows.len() > maximum {
            break;
        }
        cont = Some(next);
    }
    rows.truncate(maximum + 1);
    let more = rows.len() > maximum;
    rows.truncate(maximum);
    let next = more.then(|| (base, upper, rows.last().unwrap().0.clone()));
    (rows, next)
}

/// The same walk over the model.
fn pg_walk(emails: &[(V, u64)], current: u64, maximum: usize) -> Vec<Vec<(V, u64)>> {
    let Some(upper) = emails.iter().map(|(i, _)| i.clone()).max() else {
        return vec![vec![]];
    };
    let base = current;
    let mut pages = vec![];
    let mut after: Option<V> = None;
    loop {
        let mut rows = pg_inventory(emails, &upper, after.as_ref(), base, current, maximum);
        let more = rows.len() > maximum;
        rows.truncate(maximum);
        after = rows.last().map(|r| r.0.clone());
        pages.push(rows);
        if !more {
            return pages;
        }
    }
}

fn port_walk(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    role: &str,
    current: u64,
    maximum: usize,
) -> Vec<Vec<(V, u64)>> {
    let mut pages = vec![];
    let mut cursor: Option<Cursor> = None;
    loop {
        let (rows, next) = port_page(m, e, role, cursor.as_ref(), current, maximum);
        pages.push(rows);
        match next {
            Some(c) => cursor = Some(c),
            None => return pages,
        }
        assert!(pages.len() < 10_000, "a walk that does not end");
    }
}

#[test]
fn the_inventory_pages_are_postgres_s() {
    with_bound(|m, db, e, _| {
        ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(SRC)), u(30)])]));
        // An empty account: no upper bound, one empty page.
        assert_eq!(port_walk(m, e, "frontend", 30, 3), pg_walk(&[], 30, 3));
        seed_body(m, db, e, SRC);
        // Changed at the base, inside (base, current], at current, past
        // it; the all-zero and all-ones ids.
        let mut emails: Vec<(V, u64)> = vec![];
        for (n, changed) in [
            (1u32, 5u64),
            (2, 10),
            (3, 11),
            (4, 20),
            (5, 21),
            (6, 10),
            (7, 15),
            (8, 3),
            (9, 25),
            (10, 1),
        ] {
            seed_many(m, e, SRC, 0x40, &[n], changed);
            emails.push((nid(0x40, n), changed));
        }
        ok(m.txn(
            e,
            OWNER,
            &[
                (
                    "s7_emails",
                    vec![a(id(SRC)), a(id(0x5F)), a(id(0x6F)), u(2), ids(&[0x00])],
                ),
                (
                    "s7_emails",
                    vec![a(id(SRC)), a(id(0x5F)), a(id(0x6F)), u(2), ids(&[0xFF])],
                ),
            ],
        ));
        emails.push((id(0x00), 2));
        emails.push((id(0xFF), 2));
        // The inventory's base is its first page's observed state; a
        // later page names it and a newer current state: rows changed
        // between are left to change catch-up.
        for maximum in [1, 2, 3, 256] {
            for role in ["frontend", READER] {
                assert_eq!(
                    port_walk(m, e, role, 10, maximum),
                    pg_walk(&emails, 10, maximum),
                    "maximum {maximum}"
                );
            }
        }
        // A continued walk with a newer current state.
        let upper = id(0xFF);
        for (base, current) in [(10u64, 20u64), (10, 21), (9, 30), (0, 0)] {
            let mut after = id(0x00);
            let mut cursor: Cursor = (base, upper.clone(), after.clone());
            loop {
                let (rows, next) = port_page(m, e, "frontend", Some(&cursor), current, 2);
                let mut want = pg_inventory(&emails, &upper, Some(&after), base, current, 2);
                let more = want.len() > 2;
                want.truncate(2);
                assert_eq!(rows, want, "base {base} current {current}");
                assert_eq!(next.is_some(), more);
                match next {
                    Some(c) => {
                        after = c.2.clone();
                        cursor = c;
                    }
                    None => break,
                }
            }
        }
        // A cursor at the upper bound and one at all ones: no rows.
        assert_eq!(
            port_page(
                m,
                e,
                "frontend",
                Some(&(10, nid(0x40, 5), nid(0x40, 5))),
                10,
                3
            ),
            (vec![], None)
        );
        assert_eq!(
            port_page(m, e, "frontend", Some(&(10, id(0xFF), id(0xFF))), 10, 3),
            (vec![], None)
        );
    });
    // 4,200 rows changed since the base ahead of five that are not: the
    // page is cut by its scan and resumed by token.
    with_bound(|m, db, e, _| {
        ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(SRC)), u(30)])]));
        seed_body(m, db, e, SRC);
        let ahead: Vec<u32> = (0..4200).collect();
        seed_many(m, e, SRC, 0x40, &ahead, 15);
        seed_many(m, e, SRC, 0x41, &[0, 1, 2, 3, 4], 5);
        let mut emails: Vec<(V, u64)> = ahead.iter().map(|n| (nid(0x40, *n), 15)).collect();
        emails.extend((0..5).map(|n| (nid(0x41, n), 5)));
        let (d, rows, _) = m
            .page(
                e,
                "frontend",
                "replica_inventory_page",
                &[a(id(SRC)), a(id(0xFF)), a(id(0x00)), u(10), u(20)],
                None,
            )
            .unwrap();
        assert!(d.partial && rows.is_empty(), "the first page is cut");
        let upper = nid(0x41, 4);
        let cursor: Cursor = (10, upper.clone(), id(0x00));
        let (rows, next) = port_page(m, e, "frontend", Some(&cursor), 20, 256);
        let mut want = pg_inventory(&emails, &upper, Some(&id(0x00)), 10, 20, 256);
        want.truncate(256);
        assert_eq!(rows, want);
        assert_eq!(rows.len(), 5);
        assert!(next.is_none());
        // Its first page from no cursor: the base is the current state,
        // so every row is in.
        let (rows, next) = port_page(m, e, "frontend", None, 20, 256);
        assert_eq!(rows.len(), 256);
        assert!(next.is_some());
    });
}

// ---- the read-only service -------------------------------------------------

/// `serve --read-only` (Mode::ReplicaRead) as replica_reader alone, the
/// role a replica store binds for it: startup (lock_and_inspect, the
/// qualification's barrier and binding, postgres_acme::generations and
/// postgres_runtime_profile::load's unscoped selection, configuration
/// and material), a device's authentication, a snapshot, an Email/query
/// and Email/get page, the body's download, and the log's append.
#[test]
fn a_read_only_session_runs_as_replica_reader() {
    with_replica(|m, db, e, _| {
        // The owner selects a configuration and stores a material on the
        // bound store; a device is created; the publisher copies one
        // email.
        let config = b"configuration";
        let material = b"certificate";
        let tickets = [upload(db, config), upload(db, material)];
        let up: Vec<Upload<'_>> = tickets
            .iter()
            .map(|t| Upload {
                add: t.add(),
                trigrams: None,
            })
            .collect();
        ok(m.txn_op(
            e,
            OWNER,
            [0; 16],
            &[
                (
                    "s7_version",
                    vec![a(id(0x70)), a(V::Blob(td_db::checksum::sha256(config)))],
                ),
                (
                    "material_add",
                    vec![
                        a(id(0x71)),
                        u(4),
                        u(material.len() as u64),
                        a(sha(material)),
                        a(V::Blob(td_db::checksum::sha256(material))),
                    ],
                ),
                (
                    "device_create",
                    vec![
                        acct(),
                        a(id(0x72)),
                        a(bytes(0x73, 32)),
                        a(bytes(0x74, 32)),
                        s("phone"),
                        t(NOW),
                        a(bytes(0x75, 32)),
                    ],
                ),
            ],
            &up,
        ));
        let copied = mail(0x60, 0x50, &[M_INBOX], &["$seen"], b"hello");
        ok(apply(
            m,
            db,
            e,
            &effect(0x40, 21, 0xD1, Some(copied.clone())),
        ));
        // Startup and each worker's qualification.
        assert_eq!(
            m.query(e, READER, "store_epoch", &[]),
            vec![vec![id(LOCAL_EPOCH)]]
        );
        assert_eq!(
            m.query(e, READER, "runtime_admission", &[]),
            vec![vec![id(LOCAL_EPOCH), V::B(false)]]
        );
        assert_eq!(m.query(e, READER, "replica_source", &[]).len(), 1);
        assert!(m.query(e, READER, "acme_generations", &[]).is_empty());
        let selection = m.query(e, READER, "selection_state", &[]);
        assert_eq!(selection, vec![vec![V::U(1), id(0x70)]]);
        let version = m.query(e, READER, "config_version", &[a(id(0x70))]);
        assert_eq!(version[0][0], V::U(1));
        let read = m.query(e, READER, "material", &[a(id(0x71))]);
        assert_eq!(read[0][..2], [V::U(4), V::U(material.len() as u64)]);
        // A managed certificate's active generation (none on a replica:
        // postgres_profile_materials' ManagedCertificate), and each
        // profile account's bootstrap (postgres_accounts::inspect, which
        // load requires).
        assert!(m
            .query(e, READER, "acme_active", &[s("default")])
            .is_empty());
        assert_eq!(
            m.query(e, READER, "account_bootstrap", &[acct()]),
            vec![vec![id(M_INBOX)]]
        );
        // The publisher's qualification reads the barrier too.
        assert_eq!(m.query(e, PUB, "runtime_admission", &[]).len(), 1);
        // A device's authentication and the snapshot.
        let credential = m.query(e, READER, "device_credential", &[acct(), a(id(0x72))]);
        assert_eq!(
            credential,
            vec![vec![bytes(0x73, 32), bytes(0x74, 32), V::N]]
        );
        assert_eq!(
            m.query(e, READER, "account_state", &[acct()]),
            vec![vec![V::U(2), V::U(0)]]
        );
        // Email/query's page, Email/get's metadata and values, Thread/get,
        // the change log.
        let page = m.query(e, READER, "email_page_desc", &[acct(), t(i64::MAX), t(0)]);
        assert_eq!(page, vec![vec![id(0x40), V::T(copied.received), V::U(2)]]);
        let meta = m.query(e, READER, "email_metadata", &[acct(), ids(&[0x40])]);
        assert_eq!(meta[0][..3], [id(0x40), id(0x60), id(0x50)]);
        assert_eq!(
            m.query(e, READER, "email_keyword_prefixes", &[acct(), ids(&[0x40])])
                .len(),
            1
        );
        assert_eq!(
            m.query(e, READER, "thread_state", &[acct(), a(id(0x50))]),
            vec![vec![V::U(2)]]
        );
        assert!(!m
            .all(e, READER, "change_page", &[acct(), u(3), u(0), u(0)])
            .is_empty());
        // The body's download: the blob, its lease, and its bytes.
        let blob = m.query(e, READER, "blob_read", &[acct(), a(id(0x60))]);
        assert_eq!(blob[0][..2], [V::U(5), sha(b"hello")]);
        assert_eq!(blob[0][4], V::Blob(td_db::checksum::sha256(b"hello")));
        assert!(m
            .query(e, READER, "blob_lease", &[acct(), a(id(0x60))])
            .is_empty());
        // The log's append (application_log's for_replica_reader).
        let st = m.query(e, READER, "log_state", &[]);
        let next = st[0][0].u();
        let stored = ok(m.txn(
            e,
            READER,
            &[
                ("log_sweep", vec![]),
                (
                    "log_record",
                    vec![u(next), u(next % 65536), s("replica"), s("started")],
                ),
            ],
        ));
        assert_eq!(stored.last(), Some(&vec![V::B(true)]));
    });
}

/// The 1,024-byte-named mailboxes an initialization's frame holds.
const WIDE_MAILBOXES: usize = 238;

/// A seed of `n` mailboxes whose names are MAX_MAILBOX_NAME 1,024 bytes,
/// the Inbox among them.
fn wide_seed(n: usize) -> Seed {
    let graph = (0..n)
        .map(|i| {
            let id = i as u8;
            Mb {
                role: (id == M_INBOX).then_some("inbox"),
                ..mb(id, &format!("{i:0>1024}"), None, None)
            }
        })
        .collect();
    Seed { graph, ..seed() }
}

/// The Txn's 256 KiB frame holds WIDE_MAILBOXES mailboxes of 1,024-byte
/// names in an initialization (gap 32), short of the 256 a graph may
/// hold: the next one is not sent, and a 256-mailbox graph of such
/// names is not sent as a publication either.
#[test]
fn a_graph_of_wide_names_is_bounded_by_the_frame() {
    with_bound(|m, _, e, _| {
        let fits = init_calls(ACCT, &wide_seed(WIDE_MAILBOXES));
        let over = init_calls(ACCT, &wide_seed(WIDE_MAILBOXES + 1));
        match m.txn(e, OWNER, &over) {
            End::Other(why) => assert!(why.starts_with("NotSent"), "{why}"),
            end => panic!("{end:?}"),
        }
        assert!(m.query(e, OWNER, "d7_accounts", &[acct()]).is_empty());
        ok(m.txn(e, OWNER, &fits));
        assert_eq!(
            m.query(e, OWNER, "d7_mailboxes", &[acct()]).len(),
            WIDE_MAILBOXES
        );
        // A publication renaming 256 wide mailboxes: graph_begin, 256
        // puts and the receipts, not sent.
        let mut calls = vec![(
            "replica_graph_begin",
            vec![acct(), u(1), bool_(true), u(1), u(30), u(30), u(40)],
        )];
        for i in 0..256usize {
            let b = Mb {
                name: format!("{i:x>1024}"),
                ..mb(i as u8, "", None, None)
            };
            calls.push(put(2, i as u64 + 1, 1, &b));
        }
        calls.push((
            "replica_mailbox_receipts_present",
            vec![acct(), u(2), u(40), arr((0..=255u8).map(id).collect())],
        ));
        match m.txn(e, PUB, &calls) {
            End::Other(why) => assert!(why.starts_with("NotSent"), "{why}"),
            end => panic!("{end:?}"),
        }
    });
}

/// A replica publication accepts at most 1,022 keywords. A second
/// call for that email cannot consume the space reserved for flags.
#[test]
fn an_email_s_keywords_stop_at_1022() {
    with_replica(|m, db, e, _| {
        let words: Vec<String> = (0..1023).map(|n| format!("k{n:04}")).collect();
        let refs: Vec<&str> = words.iter().map(String::as_str).collect();
        let many = mail(0x60, 0x50, &[M_INBOX], &refs, b"one");
        assert_eq!(
            plan_apply(m, e, &effect(0x40, 21, 0xD1, Some(many))).err(),
            Some("capacity")
        );
        let most = mail(0x60, 0x50, &[M_INBOX], &refs[..1022], b"one");
        let mut plan = plan_apply(m, e, &effect(0x40, 21, 0xD1, Some(most))).unwrap();
        let k = plan
            .calls
            .iter()
            .position(|c| c.0 == "replica_keywords")
            .unwrap();
        let mut extra = plan.calls[k].clone();
        extra.1[3] = arr(vec![txt(&words[1022])]);
        plan.calls.insert(k + 1, extra);
        let before = state(m, e, ACCT);
        refused(send(m, db, e, &plan), k as u16 + 1, m.code("capacity"));
        assert_eq!(state(m, e, ACCT), before);
        plan.calls.remove(k + 1);
        ok(send(m, db, e, &plan));
        assert_eq!(state(m, e, ACCT)["keywords"].len(), 1022);
    });
}
