//! Schema scale (DESIGN.md §18): td-mta's 63 tables and a generated
//! workload in td-mta's statement shapes, at td-mta's size (about 700
//! statements) and at 1.5 times it, held to the compiler's and the
//! planner's limits; the largest prefixes of the workload that plan
//! and that compile are found and reported.
//!
//! The workload errs heavy. Its statements are held to the hand-written
//! td-mta fixture's size, and its hard shapes are repeated, so it has
//! about twice the expressions of td-mta's own SQL (605 statements,
//! about 15 expressions and 166 bytes each, against 26.5 and 613 here).
//! "Fits at 1x" therefore holds for td-mta; how far past 1x it fits is
//! a lower bound, not td-mta's. As statements land in
//! `td-mta-schema/mail.tdb`, that crate's own `schema_parses_and_plans`
//! becomes the real measure.

use super::*;
use std::fmt::Write as _;
use td_db_client::schema::{IndexKind, NODES, SOURCE_MAX, STATEMENTS};

/// td-mta's tables: a frozen snapshot of `td-mta-schema/mail.tdb`, so
/// that td-db's tests do not read a consumer's crate.
const TABLES: &str = include_str!("mta-tables.tdb");

/// td-mta's statements as td-db statements: its 667 SQL strings outside
/// the deploy controller, 760 by its owner's count, less the
/// transaction framing that a command absorbs. (A review's extraction
/// of only the statements, without DDL or framing, counted 605.)
const MTA_STATEMENTS: usize = 700;

const HEADER: &str = "
role frontend; role relay; role maintenance; role replica;
channel changes; channel relay_wake;
abort stale = 1; abort missing = 2; abort already = 3; abort duplicate = 4;
";

struct Col {
    name: String,
    ty: Type,
    nullable: bool,
}

struct Ix {
    name: String,
    cols: Vec<usize>,
    /// A partial index's predicate, as its source spells it.
    filter: Option<String>,
}

struct Tab {
    name: String,
    cols: Vec<Col>,
    pk: Vec<usize>,
    ixs: Vec<Ix>,
    /// Keyed by account first, so a write bumps the account's sequence.
    account: bool,
    /// A foreign key references it: a ranged delete would multiply its
    /// child checks or cascades past a command's visits.
    referenced: bool,
    /// Its worst-case row value, which sizes a batch.
    row_max: u32,
    /// The receipt table its writes are made idempotent by.
    receipt: &'static str,
}

/// td-mta's per-operation receipt tables, keyed (account, operation).
const RECEIPTS: &[&str] = &[
    "flag_receipts",
    "upload_receipts",
    "draft_receipts",
    "mailbox_create_receipts",
    "submission_receipts",
    "route_owner_receipts",
    "attempt_recovery_receipts",
    "submission_expiry_receipts",
    "route_health_receipts",
    "submission_cancel_receipts",
];

fn tables() -> Vec<Tab> {
    let s = schema(TABLES);
    let src = s.source();
    let text = |n: td_db_client::schema::Name| s.text(n).to_string();
    let mut out = Vec::new();
    for (ti, t) in s.tables().iter().enumerate() {
        let first = t.columns.start as usize;
        let cols: Vec<Col> = s.columns()[t.columns.range()]
            .iter()
            .map(|c| Col {
                name: text(c.name),
                ty: c.ty,
                nullable: c.nullable,
            })
            .collect();
        let local = |r: Run| -> Vec<usize> {
            s.parts()[r.range()]
                .iter()
                .map(|p| p.column as usize - first)
                .collect()
        };
        let ixs = s.indexes()[t.indexes.range()]
            .iter()
            .filter(|i| i.kind != IndexKind::Trigram)
            .map(|i| {
                let decl = std::str::from_utf8(&src[i.at as usize..]).unwrap();
                let decl = &decl[..decl.find(",\n").unwrap()];
                Ix {
                    name: text(i.name),
                    cols: local(i.parts),
                    filter: decl
                        .split_once(" where ")
                        .map(|(_, f)| f.split_whitespace().collect::<Vec<_>>().join(" ")),
                }
            })
            .collect();
        let pk = local(t.primary);
        let account = cols[pk[0]].name == "account";
        let referenced = s.foreign_keys().iter().any(|f| f.table as usize == ti);
        out.push(Tab {
            name: text(t.name),
            cols,
            pk,
            ixs,
            account,
            referenced,
            row_max: t.row_max,
            receipt: RECEIPTS[ti % RECEIPTS.len()],
        });
    }
    out
}

fn ty(t: Type) -> String {
    match t {
        Type::Bool => "bool".into(),
        Type::U8 => "u8".into(),
        Type::U16 => "u16".into(),
        Type::U32 => "u32".into(),
        Type::U64 => "u64".into(),
        Type::I64 => "i64".into(),
        Type::Time => "time".into(),
        Type::Bytes(n) => format!("bytes({n})"),
        Type::VarBytes(n) => format!("bytes(..{n})"),
        Type::Text(n) => format!("text({n})"),
        Type::Blob => "blob".into(),
    }
}

impl Tab {
    fn col(&self, i: usize) -> &str {
        &self.cols[i].name
    }
    /// `a ty, b ty?`: each column a parameter of its own name and type.
    fn params(&self, cols: &[usize]) -> String {
        let p = |&i: &usize| {
            let c = &self.cols[i];
            format!(
                "{} {}{}",
                c.name,
                ty(c.ty),
                if c.nullable { "?" } else { "" }
            )
        };
        cols.iter().map(p).collect::<Vec<_>>().join(", ")
    }
    fn names(&self, cols: &[usize]) -> String {
        let n: Vec<&str> = cols.iter().map(|&i| self.col(i)).collect();
        n.join(", ")
    }
    fn eqs(&self, cols: &[usize]) -> String {
        let e: Vec<String> = cols
            .iter()
            .map(|&i| format!("{0} = ${0}", self.col(i)))
            .collect();
        e.join(" and ")
    }
    fn all(&self) -> Vec<usize> {
        (0..self.cols.len()).collect()
    }
    /// The first column outside the primary key that a statement can
    /// compare, set and return: not a blob, nor past 4 KiB, nor the
    /// change counter.
    fn payload(&self) -> Option<usize> {
        (0..self.cols.len()).find(|i| {
            let c = &self.cols[*i];
            let small = !matches!(
                c.ty,
                Type::Blob | Type::Text(4097..) | Type::VarBytes(4097..)
            );
            !self.pk.contains(i) && small && c.name != "changed"
        })
    }
    fn changed(&self) -> bool {
        self.cols
            .iter()
            .any(|c| c.name == "changed" && c.ty == Type::U64)
    }
    /// What a command keyed by account runs first: its receipt looked
    /// up, the account's state held to the caller's, and its sequence
    /// bumped as `bump`.
    fn bump(&self) -> String {
        format!(
            "    require none {} where account = $account and operation = $op_id
        else duplicate;
    require one accounts where id = $account and sequence = $expect_seq else stale;
    let bump = update accounts set sequence = sequence + 1
        where id = $account returning sequence;\n",
            self.receipt
        )
    }
}

/// The receipt a command keyed by account writes last: its parameters
/// and its insert. The receipt's own columns take parameters `r_..`.
fn receipt(t: &Tab, all: &[Tab]) -> (String, String) {
    let Some(r) = all.iter().find(|r| r.name == t.receipt) else {
        return (String::new(), String::new());
    };
    let (mut params, mut values) = (String::new(), Vec::new());
    for (i, c) in r.cols.iter().enumerate() {
        values.push(match c.name.as_str() {
            "account" => "$account".to_string(),
            "operation" => "$op_id".into(),
            "old_sequence" => "$expect_seq".into(),
            "new_sequence" => "bump".into(),
            "created_at" => "now()".into(),
            name => {
                write!(params, ", r_{}", r.params(&[i])).unwrap();
                format!("$r_{name}")
            }
        });
    }
    let insert = format!(
        "    insert {} ({})\n        values ({});\n",
        r.name,
        r.names(&r.all()),
        values.join(", ")
    );
    (params, insert)
}

const CHANGE: &str = "insert changes (account, sequence, operation, kind, action, object)
        values ($account, bump, 0, 1, 2, $change_object)";

/// One statement of `family` over `t`, or none where the shape does not
/// apply to its keys.
fn generic(family: usize, t: &Tab, all: &[Tab], v: usize) -> Option<String> {
    let (rp, ri) = receipt(t, all);
    let n = &t.name;
    let pk = &t.pk;
    let (head, last) = pk.split_at(pk.len() - 1);
    let last = last[0];
    let role = if t.account { "frontend" } else { "maintenance" };
    let mut q = String::new();
    match family {
        // A point read of a whole row.
        0 => write!(
            q,
            "query get_{n}_{v}({}) for {role}, replica {{
    select {} from {n}
    where {}
}}\n",
            t.params(pk),
            t.names(&t.all()),
            t.eqs(pk)
        ),
        // Keyset pages both ways, the first with td-mta's optional
        // filter as a residual.
        1 | 2 => {
            let desc = family == 2;
            let (fixed, rest) = pk.split_at(usize::from(pk.len() > 1));
            let cmp = if desc { "<" } else { ">" };
            let range = if rest.len() == 1 {
                format!("{0} {cmp} ${0}", t.col(rest[0]))
            } else {
                format!("({}) {cmp} ({})", t.names(rest), {
                    let p: Vec<String> = rest.iter().map(|&i| format!("${}", t.col(i))).collect();
                    p.join(", ")
                })
            };
            let fixed_eq = if fixed.is_empty() {
                String::new()
            } else {
                format!("{} and ", t.eqs(fixed))
            };
            let (filter, filter_param, scan) = match t.payload() {
                Some(c) if !desc => (
                    format!(
                        "\n        and ($want_{0} is null or {0} = $want_{0})",
                        t.col(c)
                    ),
                    format!(", want_{} {}?", t.col(c), ty(t.cols[c].ty)),
                    " scan 4096",
                ),
                _ => (String::new(), String::new(), ""),
            };
            write!(
                q,
                "query page_{}{n}_{v}({}{filter_param}) for {role}, replica {{
    select {} from {n}
    where {fixed_eq}{range}{filter}
    order by key{} limit 128{scan}
}}\n",
                if desc { "desc_" } else { "" },
                t.params(pk),
                t.names(&t.all()),
                if desc { " desc" } else { "" },
            )
        }
        // A page along one secondary index, the variant choosing which,
        // else a residual page.
        3 => match t.ixs.get(v % t.ixs.len().max(1)) {
            Some(ix) => {
                let (c0, rest) = ix.cols.split_first()?;
                let (params, cond) = match rest.first() {
                    Some(&c1) => (
                        t.params(&[*c0, c1]),
                        format!("{} and {1} > ${1}", t.eqs(&[*c0]), t.col(c1)),
                    ),
                    None => (t.params(&[*c0]), format!("{0} > ${0}", t.col(*c0))),
                };
                let pred = ix
                    .filter
                    .as_ref()
                    .map_or(String::new(), |f| format!(" and {f}"));
                write!(
                    q,
                    "query by_{}_{v}({params}) for {role}, replica {{
    select {} from {n} using {}
    where {cond}{pred}
    order by key limit 64
}}\n",
                    ix.name,
                    t.names(pk),
                    ix.name
                )
            }
            None => {
                let c = t.payload()?;
                write!(
                    q,
                    "query find_{n}_{v}({}, {}) for {role} {{
    select {} from {n}
    where {} and {} = ${}
    order by key limit 64 scan 4096
}}\n",
                    t.params(&pk[..1]),
                    t.params(&[c]),
                    t.names(pk),
                    t.eqs(&pk[..1]),
                    t.col(c),
                    t.col(c)
                )
            }
        },
        4 => {
            let (params, cond) = if pk.len() > 1 {
                (t.params(&pk[..1]), format!(" where {}", t.eqs(&pk[..1])))
            } else {
                (String::new(), String::new())
            };
            write!(
                q,
                "query count_{n}_{v}({params}) for {role} {{
    select count(*) from {n}{cond} limit 4096
}}\n"
            )
        }
        // A guarded insert.
        5 => {
            let values: Vec<String> = t
                .all()
                .iter()
                .map(|&i| match t.col(i) {
                    "changed" if t.account => "bump".into(),
                    c => format!("${c}"),
                })
                .collect();
            let cols: Vec<usize> = t
                .all()
                .into_iter()
                .filter(|&i| !(t.account && t.col(i) == "changed"))
                .collect();
            if t.account {
                write!(
                    q,
                    "command put_{n}_{v}({}, expect_seq u64, op_id bytes(16),
        change_object bytes(16){rp}) for frontend notify changes {{
{}    require none {n} where {} else already;
    insert {n} ({}) values ({});
    {CHANGE};
{ri}    return bump;
}}\n",
                    t.params(&cols),
                    t.bump(),
                    t.eqs(pk),
                    t.names(&t.all()),
                    values.join(", ")
                )
            } else {
                write!(
                    q,
                    "command put_{n}_{v}({}) for maintenance {{
    require none {n} where {} else already;
    insert {n} ({}) values ({});
}}\n",
                    t.params(&cols),
                    t.eqs(pk),
                    t.names(&cols),
                    values.join(", ")
                )
            }
        }
        // A read, then an update by key, returning both.
        6 => {
            let c = t.payload()?;
            let changed = if t.account && t.changed() {
                ", changed = bump"
            } else {
                ""
            };
            let set = format!("{0} = ${0}{changed}", t.col(c));
            if t.account {
                write!(
                    q,
                    "command set_{n}_{v}({}, {}, expect_seq u64, op_id bytes(16),
        change_object bytes(16){rp}) for frontend notify changes {{
{}    let prior = select {} from {n} where {};
    update {n} set {set} where {};
    {CHANGE};
{ri}    return bump, prior.{};
}}\n",
                    t.params(pk),
                    t.params(&[c]),
                    t.bump(),
                    t.col(c),
                    t.eqs(pk),
                    t.eqs(pk),
                    t.col(c)
                )
            } else {
                write!(
                    q,
                    "command set_{n}_{v}({}, {}) for maintenance {{
    let prior = select {} from {n} where {};
    update {n} set {set} where {};
    return prior.{};
}}\n",
                    t.params(pk),
                    t.params(&[c]),
                    t.col(c),
                    t.eqs(pk),
                    t.eqs(pk),
                    t.col(c)
                )
            }
        }
        // A batch over an array of the key's last column.
        7 if t.account && pk.len() > 1 => {
            let c = t.payload()?;
            let changed = if t.changed() { ", changed = bump" } else { "" };
            write!(
                q,
                "command batch_{n}_{v}({head}, items [{item}; {len}], {cp}, expect_seq u64,
        op_id bytes(16), change_object bytes(16){rp}) for frontend notify changes {{
{bump}    for item, nth in $items {{
        require one {n} where {fixed} and {last} = item else missing;
        update {n} set {c} = ${c}{changed} where {fixed} and {last} = item;
        {CHANGE} on conflict ignore;
    }}
{ri}    return bump;
}}\n",
                head = t.params(head),
                item = ty(t.cols[last].ty),
                // td-mta's 256, or fewer where the rows' log passes 4 MiB.
                len = ((2 << 20) / t.row_max.max(1)).clamp(1, 256),
                cp = t.params(&[c]),
                bump = t.bump(),
                fixed = t.eqs(head),
                last = t.col(last),
                c = t.col(c),
            )
        }
        // A claim: a ranged update returning what it took.
        8 if pk.len() > 1 => {
            let c = t.payload()?;
            let role = if t.account { "relay" } else { "maintenance" };
            write!(
                q,
                "command claim_{n}_{v}({head}, {lp}, {cp}) for {role} {{
    let taken = update {n} set {c} = ${c}
        where {fixed} and {last} > ${last} and {c} != ${c}
        order by key limit 16 scan 256
        returning {keys};
    return taken;
}}\n",
                head = t.params(head),
                lp = t.params(&[last]),
                cp = t.params(&[c]),
                c = t.col(c),
                last = t.col(last),
                fixed = t.eqs(head),
                keys = t.names(pk),
            )
        }
        // A delete by key, returning what it removed.
        9 => {
            let c = t.payload().unwrap_or(last);
            if t.account {
                write!(
                    q,
                    "command drop_{n}_{v}({}, expect_seq u64, op_id bytes(16),
        change_object bytes(16){rp}) for frontend notify changes {{
{}    let gone = delete from {n} where {} returning {};
    {CHANGE};
{ri}    return gone;
}}\n",
                    t.params(pk),
                    t.bump(),
                    t.eqs(pk),
                    t.col(c)
                )
            } else {
                write!(
                    q,
                    "command drop_{n}_{v}({}) for maintenance {{
    let gone = delete from {n} where {} returning {};
    return gone;
}}\n",
                    t.params(pk),
                    t.eqs(pk),
                    t.col(c)
                )
            }
        }
        // A prune: the oldest rows under one account.
        10 if t.account && pk.len() > 1 && !t.referenced => write!(
            q,
            "command prune_{n}_{v}({first}, {second}) for maintenance {{
    delete from {n} where {fixed} and {col} < ${col}
        order by key limit {limit};
}}\n",
            // A row unlinking a blob is a blob change: 32 a prune, well
            // within a command's 1,024.
            limit = if t.cols.iter().any(|c| c.ty == Type::Blob) {
                32
            } else {
                256
            },
            first = t.params(&pk[..1]),
            second = t.params(&pk[1..2]),
            fixed = t.eqs(&pk[..1]),
            col = t.col(pk[1]),
        ),
        _ => return None,
    }
    .unwrap();
    Some(q)
}

const FAMILIES: usize = 11;

/// td-mta's hard shapes, written out: pages
/// with joins, search candidates, the receive publication, a flag
/// batch with its receipt, a relay claim, a heartbeat, a destroy that
/// clears an email's children, a change log page and prune, a mailbox
/// count, and a replica page on a partial index. `{v}` is the variant.
const HARD: &[&str] = &[
    "query mailbox_page_{v}(account bytes(16), mailbox bytes(16), after bytes(16),
        since time?, origin u8?) for frontend {
    select m.email_id, e.received_at, e.thread_id, e.blob_id, e.origin
    from memberships as m using memberships_mailbox
        join emails as e on e.account = m.account and e.id = m.email_id
            and ($since is null or e.received_at >= $since)
            and ($origin is null or e.origin = $origin)
    where m.account = $account and m.mailbox_id = $mailbox
        and m.email_id > $after
    order by key limit 256 scan 4096
}
",
    "query received_page_{v}(account bytes(16), before time) for frontend {
    select id, received_at, thread_id, blob_id, origin, changed
    from emails using emails_received_order
    where account = $account and received_at < $before
    order by key limit 256
}
",
    "query search_candidates_{v}(account bytes(16), term text(256), version u32)
        for frontend {
    select b.blob_id, b.body_digest, e.id, e.received_at
    from blob_search as b
        join emails as e using emails_blob limit 4
            on e.account = b.account and e.blob_id = b.blob_id
    where b.account = $account and b.candidate_text contains $term
        and b.version = $version
    limit 100 scan 4096
}
",
    "command flag_batch_{v}(account bytes(16), operation bytes(16),
        digest bytes(32), expect_seq u64, emails [bytes(16); 256],
        keyword text(255), results bytes(..256), at time)
        for frontend notify changes {
    require none flag_receipts where account = $account and operation = $operation
        else duplicate;
    require one accounts where id = $account and sequence = $expect_seq else stale;
    let bump = update accounts set sequence = sequence + 1
        where id = $account returning sequence;
    for email, nth in $emails {
        require one emails where account = $account and id = email else missing;
        insert keywords (account, email_id, keyword, changed)
            values ($account, email, $keyword, bump)
            on conflict update set changed = bump;
        insert changes (account, sequence, operation, kind, action, object)
            values ($account, bump, 0, 1, 2, email) on conflict ignore;
    }
    insert flag_receipts (account, operation, request_digest, old_sequence,
            new_sequence, results, created_at)
        values ($account, $operation, $digest, $expect_seq, bump, $results, $at);
    return bump;
}
",
    "command receive_{v}(account bytes(16), id bytes(16), blob bytes(16),
        body blob, length u32, digest bytes(32), thread bytes(16),
        received time, mailboxes [bytes(16); 64], anchors [text(1004); 64],
        reverse_path text(254), ehlo text(255), family u8,
        peer bytes(..16), tls u8, count u16, spf text(9), dmarc text(9),
        candidate blob, fields blob, fields_digest bytes(32))
        for relay notify changes, relay_wake {
    let bump = update accounts set sequence = sequence + 1
        where id = $account returning sequence;
    insert blob_ids (account, id) values ($account, $blob) on conflict ignore;
    insert blobs (account, id, length, digest, created_at, changed, body)
        values ($account, $blob, $length, $digest, now(), bump, $body)
        on conflict ignore;
    insert threads (account, id, changed) values ($account, $thread, bump)
        on conflict ignore;
    insert emails (account, id, blob_id, thread_id, received_at, origin,
            peer_family, peer_octets, tls, ehlo, reverse_path, receipt_count,
            changed)
        values ($account, $id, $blob, $thread, $received, 1, $family, $peer,
            $tls, $ehlo, $reverse_path, $count, bump);
    for mailbox in $mailboxes {
        require one mailboxes where account = $account and id = mailbox
            else missing;
        insert memberships (account, email_id, mailbox_id, changed)
            values ($account, $id, mailbox, bump);
    }
    for anchor in $anchors {
        insert thread_anchors (account, message_id, email_id, changed)
            values ($account, anchor, $id, bump) on conflict ignore;
    }
    insert email_authentication (account, email_id, spf_result, spf_helo,
            dkim_complete, dmarc_result)
        values ($account, $id, $spf, false, true, $dmarc);
    insert blob_search (account, blob_id, version, body_length, body_digest,
            fields, fields_digest, candidate_text)
        values ($account, $blob, 1, $length, $digest, $fields, $fields_digest,
            $candidate)
        on conflict ignore;
    update account_usage set body_bytes = body_bytes + 1,
            blob_count = blob_count + 1
        where account = $account;
    insert changes (account, sequence, operation, kind, action, object)
        values ($account, bump, 0, 1, 1, $id);
    insert changes (account, sequence, operation, kind, action, object)
        values ($account, bump, 1, 3, 1, $thread);
    return bump;
}
",
    "command relay_claim_{v}(account bytes(16), submission bytes(16),
        attempt bytes(16), digest bytes(32), route text(64),
        destination bytes(32), boot bytes(16), owner_op bytes(16),
        generation u64, ordinals bytes(..400), expect_seq u64)
        for relay notify relay_wake {
    require one route_owners where account = $account and route_name = $route
        and generation = $generation and owner_boot = $boot else stale;
    require none submission_attempts using active_route_attempt
        where account = $account and route_name = $route and active
        else already;
    let bump = update accounts set sequence = sequence + 1
        where id = $account and sequence = $expect_seq returning sequence;
    let claimed = update recipients set state = 2, attempt_id = $attempt,
            attempt_count = attempt_count + 1, last_attempt_at = now(),
            phase = 1, changed = bump
        where account = $account and submission_id = $submission
            and state = 1 and (next_attempt_at is null or next_attempt_at <= now())
        limit 32 scan 1000
        returning ordinal, address;
    insert submission_attempts (account, attempt_id, request_digest,
            submission_id, route_name, destination, owner_boot,
            owner_operation, generation, prepared_at, ordinals,
            old_sequence, new_sequence, active)
        values ($account, $attempt, $digest, $submission, $route,
            $destination, $boot, $owner_op, $generation, now(), $ordinals,
            $expect_seq, bump, true);
    return claimed;
}
",
    "command heartbeat_{v}(account bytes(16), route text(64), boot bytes(16),
        generation u64, until time) for relay {
    let renewed = update route_owners set expires_at = $until,
            last_clock = now()
        where account = $account and route_name = $route
            and owner_boot = $boot and generation = $generation
            and (expires_at is null or expires_at > now())
        returning generation, expires_at;
    return renewed;
}
",
    "command destroy_email_{v}(account bytes(16), id bytes(16), blob bytes(16),
        expect_seq u64, length u64) for frontend notify changes {
    require one accounts where id = $account and sequence = $expect_seq
        else stale;
    require none leases where account = $account and blob_id = $blob
        and expires_at > now() else already;
    let bump = update accounts set sequence = sequence + 1
        where id = $account returning sequence;
    delete from memberships where account = $account and email_id = $id
        limit 1024;
    delete from keywords where account = $account and email_id = $id
        limit 256;
    delete from thread_anchors using anchors_email
        where account = $account and email_id = $id limit 64;
    delete from emails where account = $account and id = $id;
    update account_usage set body_bytes = body_bytes - $length,
            blob_count = blob_count - 1
        where account = $account and body_bytes >= $length;
    insert changes (account, sequence, operation, kind, action, object)
        values ($account, bump, 0, 1, 3, $id);
    return bump;
}
",
    "query changes_kind_{v}(account bytes(16), kind u8, seq u64, op u16)
        for frontend, replica {
    select sequence, operation, action, object from changes using changes_kind
    where account = $account and kind = $kind
        and (sequence, operation) > ($seq, $op)
    order by key limit 512
}
",
    "command changes_prune_{v}(account bytes(16), floor u64) for maintenance {
    require one accounts where id = $account and floor <= $floor else stale;
    delete from changes where account = $account and sequence < $floor
        order by key limit 1024;
    update accounts set floor = $floor where id = $account;
}
",
    "query mailbox_count_{v}(account bytes(16), mailbox bytes(16), after bytes(16))
        for frontend {
    select count(*) from memberships using memberships_mailbox
    where account = $account and mailbox_id = $mailbox and email_id > $after
    limit 4096
}
",
    "query replica_absent_{v}(account bytes(16), observed u64, after bytes(16))
        for replica {
    select id, generation, digest, identity from replica_email_receipts
        using replica_absent_by_observation
    where account = $account and not present and observed = $observed
        and id > $after
    order by key limit 256
}
",
];

/// The tables and the first `n` statements of the workload: the
/// families in turn over each table, every 4 tables the hard shapes,
/// then again with the next variant. Any prefix has the same mix.
fn workload(n: usize) -> String {
    let tabs = tables();
    let mut src = String::from(TABLES);
    src.push_str(HEADER);
    let mut made = 0;
    for v in 0.. {
        for (k, t) in tabs.iter().enumerate() {
            let hard = HARD.iter().map(|h| h.replace("{v}", &format!("{v}_{k}")));
            let shapes = (0..FAMILIES)
                .filter_map(|f| generic(f, t, &tabs, v))
                .chain(hard.filter(|_| k % 4 == 0));
            for q in shapes {
                if made == n {
                    return src;
                }
                src.push('\n');
                src.push_str(&q);
                made += 1;
            }
        }
    }
    src
}

/// What one schema takes of each limit, and whether it plans.
struct Usage {
    statements: usize,
    source: usize,
    /// The fullest tree arena, by kind.
    nodes: (&'static str, usize),
    exprs: usize,
    /// What [`Plans::allocate`] would reserve, refused past
    /// [`PLAN_BYTES`].
    plan_bytes: usize,
    planned: Result<(), String>,
    /// The tree's and the plans' bytes, which the server holds within
    /// 32 MiB a schema (`SCHEMA_BYTES`, td-db-server's serve.rs).
    memory: usize,
    /// Parsing and planning alone, which the server repeats at every
    /// open; approximate, as it is wall time on a shared host.
    open: std::time::Duration,
}

fn usage(src: &str) -> Usage {
    let b = budget();
    let started = std::time::Instant::now();
    let s = schema_in(src, &b);
    let parse = started.elapsed();
    let kinds = [
        ("tables", s.tables().len()),
        ("columns", s.columns().len()),
        ("parts", s.parts().len()),
        ("indexes", s.indexes().len()),
        ("foreign keys", s.foreign_keys().len()),
        ("checks", s.checks().len()),
        ("statements", s.statements().len()),
        ("params", s.params().len()),
        ("names", s.names().len()),
        ("steps", s.steps().len()),
        ("selects", s.selects().len()),
        ("sources", s.sources().len()),
        ("items", s.items().len()),
        ("assigns", s.assigns().len()),
        ("exprs", s.exprs().len()),
        ("lists", s.lists().len()),
    ];
    let started = std::time::Instant::now();
    let planned = Plans::new(&s, &b);
    let open = parse + started.elapsed();
    let memory = b.used() - Budget::metadata_bytes();
    Usage {
        statements: s.statements().len(),
        source: src.len(),
        nodes: kinds.into_iter().max_by_key(|k| k.1).unwrap(),
        exprs: s.exprs().len(),
        plan_bytes: Plans::size(&s),
        planned: planned
            .map(drop)
            .map_err(|e| format!("{:?}: {}", e.kind, e.message)),
        memory,
        open,
    }
}

/// A source the compiler must accept, whatever its plans do.
fn schema_in<'s>(src: &'s str, b: &Budget) -> Schema<'s> {
    match Schema::parse(src.as_bytes(), b) {
        Ok(s) => s,
        Err(e) => panic!("{e} ({:?}): {:?}", e.kind, &src[e.offset as usize..][..60]),
    }
}

fn report(label: &str, u: &Usage) {
    let plans = match u.plan_bytes.checked_sub(PLAN_BYTES) {
        Some(over) => format!("{over} B over, {} expressions", over.div_ceil(EXPR_BYTES)),
        None => {
            let left = PLAN_BYTES - u.plan_bytes;
            format!("{left} B left, {} expressions", left / EXPR_BYTES)
        }
    };
    println!(
        "{label}: statements {} ({} left); source {} B ({} left); \
         fullest arena {} {} ({} left); plans {} B ({plans}); \
         tree and plans {} B; parse and plan {:?}; {:?}",
        u.statements,
        STATEMENTS - u.statements,
        u.source,
        SOURCE_MAX - u.source,
        u.nodes.1,
        u.nodes.0,
        NODES - u.nodes.1,
        u.plan_bytes,
        u.memory,
        u.open,
        u.planned,
    );
}

/// Expressions and source bytes a statement, past the declarations
/// before the first.
fn per_statement(src: &str) -> (f64, f64) {
    let s = schema(src);
    let first = s.statements()[0].at as usize;
    let decls = schema(&src[..first]);
    let n = s.statements().len() as f64;
    (
        (s.exprs().len() - decls.exprs().len()) as f64 / n,
        (src.len() - first) as f64 / n,
    )
}

#[test]
fn td_mta_s_shapes_are_no_lighter_than_its_fixture() {
    // The workload is held to at least the hand-written td-mta
    // fixture's expressions and source bytes a statement. The fixture
    // holds td-mta's hard shapes, so this errs heavy on purpose: a
    // scale reached with smaller statements would not stand for
    // td-mta's.
    let (fx, fb) = per_statement(MTA);
    let (wx, wb) = per_statement(&workload(MTA_STATEMENTS));
    println!("a statement: fixture {fx:.1} exprs, {fb:.0} B; workload {wx:.1}, {wb:.0}");
    assert!(wx >= fx && wb >= fb, "{wx} < {fx} or {wb} < {fb}");
}

/// The workload's first `n` statements, measured, with the plans'
/// outcome held to their size: refused exactly when past the arena.
fn measured(n: usize) -> Usage {
    let u = usage(&workload(n));
    assert_eq!(
        u.planned.is_ok(),
        u.plan_bytes <= PLAN_BYTES,
        "{n}: {:?}",
        u.planned
    );
    u
}

/// The largest `n` in `lo..hi` for which `fits` holds, given that it
/// holds at `lo` and that what fits is a prefix.
fn largest(mut lo: usize, mut hi: usize, fits: impl Fn(usize) -> bool) -> usize {
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    lo
}

// The exact pins below are an intended ratchet on the generator and the
// compiler, not on the planner's sizes or limits; run with --nocapture
// to print every measured value.

#[test]
fn td_mta_s_scale_and_the_headroom_left() {
    // At td-mta's size every limit holds, the plans with at least a
    // quarter of their arena left.
    let one = measured(MTA_STATEMENTS);
    report("1x", &one);
    assert_eq!(one.planned, Ok(()));
    assert_eq!(
        (one.statements, one.source, one.nodes, one.exprs),
        (700, 459_164, ("exprs", 19_556), 19_556)
    );
    assert!(one.plan_bytes <= PLAN_BYTES * 3 / 4, "{}", one.plan_bytes);
    // The tree's arenas are sized by tokens up to 65,536 entries each,
    // so the schema's memory is near its most already.
    assert!(one.memory + one.source <= 32 << 20);
    // At 1.5 times the compiler's limits hold, and the plans fit or are
    // refused as their size says.
    let more = measured(MTA_STATEMENTS * 3 / 2);
    report("1.5x", &more);
    assert!(more.source <= SOURCE_MAX && more.statements <= STATEMENTS);
    assert!(more.nodes.1 <= NODES);
}

#[test]
fn the_largest_workloads_that_compile_and_that_plan() {
    let compiles = |n: usize| {
        let src = workload(n);
        Schema::parse(src.as_bytes(), &budget()).map(drop)
    };
    // What a larger plan arena would meet next: the largest prefix the
    // compiler accepts, and what refuses the next statement.
    let top = largest(MTA_STATEMENTS, STATEMENTS + 1, |n| compiles(n).is_ok());
    let ceiling = measured(top);
    report("compiler's ceiling", &ceiling);
    let e = compiles(top + 1).unwrap_err();
    println!("{}: {e} ({:?})", top + 1, e.kind);
    assert_eq!((top, ceiling.source), (1668, 1_047_733));
    assert_eq!(
        (e.kind, e.message),
        (SchemaError::Limit, "a schema is at most 1 MiB")
    );
    // The largest prefix that plans, which past it the arena refuses;
    // the search assumes the 1x prefix plans.
    assert!(measured(MTA_STATEMENTS).planned.is_ok());
    let plans = largest(MTA_STATEMENTS, top + 1, |n| measured(n).planned.is_ok());
    report("plans' ceiling", &measured(plans));
    if plans < top {
        assert!(measured(plans + 1).plan_bytes > PLAN_BYTES);
    }
}
