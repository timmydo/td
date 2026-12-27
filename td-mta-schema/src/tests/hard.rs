//! The second part of landing 4a's shapes, run in td-db's executor:
//! search candidates, the receive publication with fanout, the relay's
//! due scan and claim, destroy with its dependents, and the change log.
//! Each test holds the statements to a model of the PostgreSQL they
//! replace, written from reading that SQL, over boundary inputs.

use super::exec::*;
use super::statements::{
    a, bytes, fixture, null, ok, s, successor, t, u, ACCOUNT, ARCHIVE, DEVICE, DRAFTS, EMPTY,
    FRONTEND, INBOX, OWNER, RELAY, SEED, VERSION,
};
use std::collections::{BTreeMap, BTreeSet};
use td_db_server::exec::Upload;

/// Seeding and inspection statements of these tests, beside `SEED`.
pub(super) const SEED2: &str = "
command s2_blob(account bytes(16), id bytes(16), length u64, body blob,
                changed u64) for owner {
    insert blob_ids (account, id) values ($account, $id);
    insert blobs (account, id, length, digest, created_at, changed, body)
        values ($account, $id, $length,
            x'5555555555555555555555555555555555555555555555555555555555555555',
            0, $changed, $body);
}
command s2_emails(account bytes(16), blob bytes(16), thread bytes(16),
                  received time, changed u64, ids [bytes(16); 1024])
        for owner {
    insert threads (account, id, changed) values ($account, $thread, $changed)
        on conflict ignore;
    for x in $ids {
        insert emails (account, id, blob_id, thread_id, received_at, origin,
                changed)
            values ($account, x, $blob, $thread, $received, 2, $changed);
    }
}
-- The membership and keyword seeds keep the mailbox counts as
-- statements.tdb's statements do.
command s2_members(account bytes(16), mailbox bytes(16), changed u64,
                   ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert memberships (account, email_id, mailbox_id, changed)
            values ($account, x, $mailbox, $changed);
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
            values ($account, $mailbox, 1,
                case when mail.unread then 1 else 0 end,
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
command s2_search(account bytes(16), blob bytes(16), version u32,
                  length u64, digest bytes(32), fields blob, text blob?,
                  incomplete bool) for owner {
    insert blob_search (account, blob_id, version, body_length, body_digest,
            fields, fields_digest, candidate_text, incomplete)
        values ($account, $blob, $version, $length, $digest, $fields,
            x'6666666666666666666666666666666666666666666666666666666666666666',
            $text, $incomplete);
}
command s2_change(account bytes(16), sequence u64, operation u32, kind u8,
                  action u8, object bytes(16)) for owner {
    insert changes (account, sequence, operation, kind, action, object)
        values ($account, $sequence, $operation, $kind, $action, $object);
}
command s2_submissions(account bytes(16), blob bytes(16), send time,
                       expires time, completed time?, route text(64),
                       destination bytes(32), ids [bytes(16); 1024])
        for owner {
    for x in $ids {
        insert submissions (account, id, email_id, thread_id, identity_id,
                transmitted_blob_id, reverse_path, send_at, expires_at,
                recipient_count, completed_at, notification, changed)
            values ($account, x, x, x, x, $blob, 'me@example.org', $send,
                $expires, 1, $completed, 0, 5);
        insert submission_routes (account, submission_id, submitting_profile,
                route_name, destination)
            values ($account, x, 'default', $route, $destination);
    }
}
command s2_recipient(account bytes(16), submission bytes(16), ordinal u32,
                     state u8, uncertain bool, attempts u32, next time?)
        for owner {
    insert recipients (account, submission_id, ordinal, address, state,
            uncertain, attempt_id, attempt_count, last_attempt_at, phase,
            next_attempt_at, reason, diagnostic, changed)
        values ($account, $submission, $ordinal, 'r@example.org', $state,
            $uncertain,
            case when $attempts > 0 then x'a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0'
                else null end,
            $attempts, case when $attempts > 0 then 1 else null end,
            case when $attempts > 0 then 4 else 0 end, $next,
            case when $attempts > 0 then 3 else 0 end, '', 5);
}
command s2_fresh(account bytes(16), next time, ids [bytes(16); 256])
        for owner {
    for x in $ids {
        insert recipients (account, submission_id, ordinal, address, state,
                uncertain, attempt_count, phase, next_attempt_at, reason,
                diagnostic, changed)
            values ($account, x, 0, 'r@example.org', 1, false, 0, 0, $next,
                0, '', 5);
    }
}
command s2_ordinals(account bytes(16), submission bytes(16), state u8,
                    next time?, ordinals [u32; 256]) for owner {
    for o in $ordinals {
        insert recipients (account, submission_id, ordinal, address, state,
                uncertain, attempt_count, phase, next_attempt_at, reason,
                diagnostic, changed)
            values ($account, $submission, o, 'r@example.org', $state, false,
                0, 0, $next, 0, '', 5);
    }
}
command s2_attempts(account bytes(16), submission bytes(16), route text(64),
                    active bool, ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert submission_attempts (account, attempt_id, request_digest,
                submission_id, route_name, destination, owner_boot,
                owner_operation, generation, prepared_at, ordinals,
                old_sequence, new_sequence, active)
            values ($account, x,
                x'9999999999999999999999999999999999999999999999999999999999999999',
                $submission, $route,
                x'd0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0',
                x'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1',
                x'a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2', 1, 0, x'00000000', 1, 2,
                $active);
    }
}
command s2_smtp(account bytes(16), email bytes(16), addresses [text(254); 1000])
        for owner {
    for x, n in $addresses {
        insert smtp_receipt_recipients (account, email_id, ordinal, address)
            values ($account, $email, n, x);
    }
}
command s2_auth(account bytes(16), email bytes(16)) for owner {
    insert email_authentication (account, email_id, spf_result, spf_helo,
            dkim_complete, dmarc_result)
        values ($account, $email, 'pass', false, true, 'none');
    insert email_dkim_signatures (account, email_id, ordinal, result)
        values ($account, $email, 0, 'pass');
    insert email_dkim_signatures (account, email_id, ordinal, result)
        values ($account, $email, 1, 'fail');
}
command s2_anchor(account bytes(16), message_id text(1004), email bytes(16))
        for owner {
    insert thread_anchors (account, message_id, email_id, changed)
        values ($account, $message_id, $email, 5);
}
command s2_derived(account bytes(16), blob bytes(16), part blob) for owner {
    insert blob_summaries (account, blob_id, version, body_length,
            body_digest)
        values ($account, $blob, 1, 4,
            x'5555555555555555555555555555555555555555555555555555555555555555');
    insert blob_summary_fields (account, blob_id, ordinal, field)
        values ($account, $blob, 0, x'01');
    insert blob_summary_fields (account, blob_id, ordinal, field)
        values ($account, $blob, 1, x'02');
    insert blob_summary_fields (account, blob_id, ordinal, field)
        values ($account, $blob, 2, x'03');
    insert blob_summary_fields (account, blob_id, ordinal, field)
        values ($account, $blob, 3, x'04');
    insert blob_interpretations (account, blob_id, version, body_length,
            body_digest, header_bytes, part_table, chunk_hashes,
            manifest_digest)
        values ($account, $blob, 1, 4,
            x'5555555555555555555555555555555555555555555555555555555555555555',
            2, $part, x'',
            x'7777777777777777777777777777777777777777777777777777777777777777');
}
command s2_lease(account bytes(16), blob bytes(16), device bytes(16))
        for owner {
    insert leases (account, blob_id, device_id, expires_at, uses, changed)
        values ($account, $blob, $device, 99999999, 1, 5);
}
command s2_keywords(account bytes(16), email bytes(16),
                    keywords [text(255); 300]) for owner {
    let mail = select thread_id,
            not exists(select keyword from keywords as s
                where s.account = $account and s.email_id = $email
                    and s.keyword = '$seen')
            and not exists(select keyword from keywords as d
                where d.account = $account and d.email_id = $email
                    and d.keyword = '$draft') as unread
        from emails where account = $account and id = $email;
    for k in $keywords {
        insert keywords (account, email_id, keyword, changed)
            values ($account, $email, k, 5);
    }
    -- Unread before, read now.
    let turned = select mailbox_id from memberships
        where account = $account and email_id = $email and mail.unread
            and exists(select keyword from keywords as k
                where k.account = $account and k.email_id = $email
                    and k.keyword in ('$seen', '$draft'))
        limit 256;
    for r in turned {
        let fewer = update mailbox_threads set unread = unread - 1
            where account = $account and mailbox_id = r.mailbox_id
                and thread_id = mail.thread_id
            returning unread;
        update mailbox_counts set unread = unread - 1,
                unread_threads = unread_threads
                    - case when fewer = 0 then 1 else 0 end
            where account = $account and mailbox_id = r.mailbox_id;
    }
}
command s2_retransmit(account bytes(16), submission bytes(16), blob bytes(16))
        for owner {
    update submissions set transmitted_blob_id = $blob
        where account = $account and id = $submission;
}
command seed_usage_set(account bytes(16), body u64) for owner {
    update account_usage set body_bytes = $body where account = $account;
}
command s2_change_run(account bytes(16), sequence u64, kind u8, first u32,
                      objects [bytes(16); 1024]) for owner {
    for x, n in $objects {
        insert changes (account, sequence, operation, kind, action, object)
            values ($account, $sequence, $first + n, $kind, 2, x);
    }
}
command s2_accounts(sequence u64, ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert accounts (id, sequence, floor) values (x, $sequence, 0);
    }
}
query d2_accounts() for owner {
    select id, sequence, floor from accounts order by key limit 4096
}
query d2_emails(account bytes(16)) for owner {
    select id, blob_id, thread_id, received_at, origin, peer_family,
        peer_octets, gateway, tls, ehlo, reverse_path, receipt_count, changed
    from emails where account = $account order by key limit 4096
}
query d2_blobs(account bytes(16)) for owner {
    select id, length, digest, created_at, changed, body from blobs
    where account = $account order by key limit 4096
}
query d2_blob_ids(account bytes(16)) for owner {
    select id from blob_ids where account = $account order by key limit 4096
}
query d2_threads(account bytes(16)) for owner {
    select id, changed from threads where account = $account
    order by key limit 4096
}
query d2_mailboxes(account bytes(16)) for owner {
    select id, name, parent_id, role, sort_order, subscribed, changed
    from mailboxes where account = $account order by key limit 4096
}
query d2_anchors(account bytes(16)) for owner {
    select message_id, email_id, changed from thread_anchors
    where account = $account order by key limit 4096
}
query d2_smtp(account bytes(16)) for owner {
    select email_id, ordinal, address from smtp_receipt_recipients
    where account = $account order by key limit 4096
}
query d2_usage(account bytes(16)) for owner {
    select body_bytes, blob_count, upload_bytes, queue_bytes,
        queue_submissions
    from account_usage where account = $account
}
query d2_account(account bytes(16)) for owner {
    select sequence, floor from accounts where id = $account
}
query d2_auth(account bytes(16)) for owner {
    select email_id, spf_result, spf_domain, spf_helo, dkim_complete,
        dmarc_result, dmarc_author, dmarc_policy_domain, dmarc_policy,
        dmarc_strict_spf, dmarc_strict_dkim, dmarc_aligned
    from email_authentication where account = $account
    order by key limit 4096
}
query d2_dkim(account bytes(16)) for owner {
    select email_id, ordinal, result, algorithm, domain, selector, key_bits
    from email_dkim_signatures where account = $account
    order by key limit 4096
}
query d2_summaries(account bytes(16)) for owner {
    select blob_id, version, body_length, body_digest from blob_summaries
    where account = $account order by key limit 4096
}
query d2_fields(account bytes(16)) for owner {
    select blob_id, ordinal, field from blob_summary_fields
    where account = $account order by key limit 4096
}
query d2_interpretations(account bytes(16)) for owner {
    select blob_id, version, body_length, body_digest, header_bytes,
        part_table, chunk_hashes, manifest_digest
    from blob_interpretations where account = $account
    order by key limit 4096
}
query d2_search(account bytes(16)) for owner {
    select blob_id, version from blob_search where account = $account
    order by key limit 4096
}
query d2_leases(account bytes(16)) for owner {
    select blob_id from leases where account = $account
    order by key limit 4096
}
query d2_submissions(account bytes(16)) for owner {
    select id, transmitted_blob_id, completed_at, changed from submissions
    where account = $account order by key limit 4096
}
query d2_recipients(account bytes(16)) for owner {
    select submission_id, ordinal, state, uncertain, attempt_id,
        attempt_count, last_attempt_at, phase, next_attempt_at, reason,
        diagnostic, changed
    from recipients where account = $account order by key limit 4096
}
query d2_attempts(account bytes(16)) for owner {
    select attempt_id, request_digest, submission_id, route_name,
        destination, owner_boot, owner_operation, generation, prepared_at,
        ordinals, old_sequence, new_sequence, active
    from submission_attempts where account = $account
    order by key limit 4096
}
query d2_owners(account bytes(16)) for owner {
    select route_name, generation, owner_boot, operation, last_clock,
        expires_at
    from route_owners where account = $account order by key limit 4096
}
";

/// The destroy fit tests' seeds: an email of its own blob, and an
/// authentication row with its four DKIM rows, its delete's most.
const SEED_D: &str = "
command d_email(account bytes(16), id bytes(16), thread bytes(16), body blob)
        for owner {
    insert blob_ids (account, id) values ($account, $id);
    insert blobs (account, id, length, digest, created_at, changed, body)
        values ($account, $id, 4,
            x'5555555555555555555555555555555555555555555555555555555555555555',
            0, 5, $body);
    insert threads (account, id, changed) values ($account, $thread, 5)
        on conflict ignore;
    insert emails (account, id, blob_id, thread_id, received_at, origin,
            changed)
        values ($account, $id, $id, $thread, 1000, 2, 5);
}
command d_auth(account bytes(16), email bytes(16)) for owner {
    insert email_authentication (account, email_id, spf_result, spf_helo,
            dkim_complete, dmarc_result)
        values ($account, $email, 'pass', false, true, 'none');
    insert email_dkim_signatures (account, email_id, ordinal, result)
        values ($account, $email, 0, 'pass');
    insert email_dkim_signatures (account, email_id, ordinal, result)
        values ($account, $email, 1, 'pass');
    insert email_dkim_signatures (account, email_id, ordinal, result)
        values ($account, $email, 2, 'fail');
    insert email_dkim_signatures (account, email_id, ordinal, result)
        values ($account, $email, 3, 'fail');
}
";

/// The test schema: td-mta's, 4a's seeding statements and these.
fn source() -> String {
    let mut src = format!("{}{SEED}{SEED2}{SEED_D}", crate::SCHEMA);
    for name in TRIGRAM {
        src.push_str(&small(name));
    }
    src
}

/// The trigram branch's statements.
const TRIGRAM: &[&str] = &[
    "search_candidate_blobs",
    "search_candidates",
    "search_candidates_in",
];

/// A copy of the statement `name` as `name_8` with its select's own
/// limit (its last, at the statement's indent) at 8, so that a test can
/// reach it.
fn small(name: &str) -> String {
    let start = format!("query {name}(");
    let at = crate::SCHEMA.find(&start).unwrap();
    let len = crate::SCHEMA[at..].find("\n}\n").unwrap() + 3;
    let text = &crate::SCHEMA[at..at + len];
    let key = "\n    limit ";
    let n = text.rfind(key).unwrap() + key.len();
    let end = n + text[n..].find(' ').unwrap();
    let copy = format!("{}8{}", &text[..n], &text[end..]);
    format!(
        "\n{}",
        copy.replacen(&start, &format!("query {name}_8("), 1)
    )
}

/// Run `f` over a fresh store of `mib` MiB holding 4a's fixture.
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

/// Whether `role` holds `statement`: the server's grant check, which
/// refuses a call before it runs.
fn holds(m: &Mta<'_>, role: &str, statement: &str) -> bool {
    let r = m.s.role(role).unwrap();
    m.s.statements()[usize::from(m.st(statement))].roles & (1 << r) != 0
}

/// A 16-byte id whose last two bytes are `n`: consecutive numbers are
/// each other's successors, so that a keyset page continued from the
/// successor of its last id starts at the next row.
fn run_id(n: u16) -> V {
    let mut v = vec![0x30; 16];
    v[14..].copy_from_slice(&n.to_be_bytes());
    V::By(v)
}

/// A 16-byte id from a number: two big-endian bytes, then `tag`.
fn nid(n: u16, tag: u8) -> V {
    let mut v = vec![tag; 16];
    v[0] = 0x20 | (n >> 8) as u8;
    v[1] = n as u8;
    V::By(v)
}

fn arr(vs: &[V]) -> A {
    A::Arr(vs.to_vec())
}

/// A body's trigram set as an upload's connection extracts it: every
/// three-byte window, packed big endian, sorted and distinct.
fn trigrams(b: &[u8]) -> Vec<u32> {
    let mut v: Vec<u32> = b
        .windows(3)
        .map(|w| (u32::from(w[0]) << 16) | (u32::from(w[1]) << 8) | u32::from(w[2]))
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

fn digest(n: u8) -> V {
    bytes(n, 32)
}

/// The digest `s2_blob` stores.
const BODY_DIGEST: u8 = 0x55;

// ---- search candidates -------------------------------------------------

const SEARCH_VERSION: u64 = 2;

/// One email of the search model: its id, received_at, blob, and
/// whether it is in Inbox.
#[derive(Clone)]
struct Mail {
    id: V,
    at: i64,
    blob: V,
    inbox: bool,
}

/// A blob's search row as the model holds it: its version and digest
/// (current when both are the search's and the blob's), its candidate
/// text (None for null), whether its upload carried no trigram set
/// (overflow), and whether the text is only a part of the body's.
#[derive(Clone)]
struct Row {
    version: u64,
    digest: u8,
    text: Option<Vec<u8>>,
    overflow: bool,
    incomplete: bool,
}

impl Row {
    fn current(&self) -> bool {
        self.version == SEARCH_VERSION && self.digest == BODY_DIGEST
    }
}

/// PostgreSQL's candidates: an email whose blob has a current row with
/// a candidate text matches by LIKE '%term%'; any other is a candidate.
fn pg_candidate(row: Option<&Row>, term: &[u8]) -> bool {
    match row {
        Some(
            r @ Row {
                text: Some(text), ..
            },
        ) if r.current() => text.windows(term.len()).any(|w| w == term),
        _ => true,
    }
}

/// td-db's: the same, but a current row is a candidate when its text
/// holds every trigram of the term, or it is overflow (DESIGN.md 14), or
/// the text is not all of the body's.
fn tdb_candidate(row: Option<&Row>, term: &[u8]) -> bool {
    match row {
        Some(
            r @ Row {
                text: Some(text), ..
            },
        ) if r.current() => {
            let have: BTreeSet<u32> = trigrams(text).into_iter().collect();
            r.overflow || r.incomplete || trigrams(term).iter().all(|t| have.contains(t))
        }
        _ => true,
    }
}

/// A Txn's calls.
type Calls = Vec<(&'static str, Vec<A>)>;

/// A blob's emails: (id, received_at, in Inbox).
type Mails = Vec<(V, i64, bool)>;

/// The candidate ids td-mta collects in one snapshot: every email of the
/// range when search_candidate_blobs reaches its limit, else the
/// branches, following partial pages by token, blobs of 16 rows by
/// search_blob_emails and full keyset pages by their last id.
fn collect(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    term: &str,
    mailbox: Option<u8>,
    lower: i64,
    upper: i64,
) -> (BTreeSet<V>, usize) {
    collect_at(m, e, term, mailbox, lower, upper, "", 4096)
}

/// `collect` over the trigram statements named with `suffix`, whose
/// limit is `limit`.
#[allow(clippy::too_many_arguments)]
fn collect_at(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    term: &str,
    mailbox: Option<u8>,
    lower: i64,
    upper: i64,
    suffix: &str,
    limit: usize,
) -> (BTreeSet<V>, usize) {
    let acct = || a(id(ACCOUNT));
    let mut out = BTreeSet::new();
    let mut partial = 0;
    // The trigram branch, unless its rows may pass its limit.
    let blobs = format!("search_candidate_blobs{suffix}");
    if count_candidates(m, e, &blobs, term, &mut partial) == limit {
        return (every(m, e, mailbox, lower, upper, &mut partial), partial);
    }
    let plain = format!("search_candidates{suffix}");
    let within = format!("search_candidates_in{suffix}");
    let (name, args) = match mailbox {
        None => (
            plain.as_str(),
            vec![acct(), u(SEARCH_VERSION), s(term), t(lower), t(upper)],
        ),
        Some(b) => (
            within.as_str(),
            vec![
                acct(),
                a(id(b)),
                u(SEARCH_VERSION),
                s(term),
                t(lower),
                t(upper),
            ],
        ),
    };
    let mut per_blob: BTreeMap<V, Vec<V>> = BTreeMap::new();
    let mut cont: Option<Vec<u8>> = None;
    loop {
        let (d, rows, next) = m.page(e, FRONTEND, name, &args, cont.as_deref()).unwrap();
        for r in rows {
            per_blob.entry(r[0].clone()).or_default().push(r[1].clone());
        }
        if !d.partial {
            break;
        }
        partial += 1;
        cont = Some(next);
    }
    for (blob, emails) in per_blob {
        out.extend(emails.iter().cloned());
        if emails.len() < 16 {
            continue;
        }
        // The join read 16 of this blob's emails: the rest by id.
        let mut after = emails.iter().max().unwrap().clone();
        loop {
            let (name, args) = match mailbox {
                None => (
                    "search_blob_emails",
                    vec![
                        acct(),
                        a(blob.clone()),
                        a(after.clone()),
                        t(lower),
                        t(upper),
                    ],
                ),
                Some(b) => (
                    "search_blob_emails_in",
                    vec![
                        acct(),
                        a(id(b)),
                        a(blob.clone()),
                        a(after.clone()),
                        t(lower),
                        t(upper),
                    ],
                ),
            };
            let rows = m.all(e, FRONTEND, name, &args);
            let n = rows.len();
            if let Some(last) = rows.last() {
                after = last[0].clone();
            }
            out.extend(rows.into_iter().map(|r| r[0].clone()));
            if n < 256 {
                break;
            }
        }
    }
    // The branch of emails without a current, prepared row.
    let mut from = vec![0u8; 16];
    loop {
        let (name, args) = match mailbox {
            None => (
                "search_unprepared",
                vec![
                    acct(),
                    u(SEARCH_VERSION),
                    a(V::By(from.clone())),
                    t(lower),
                    t(upper),
                ],
            ),
            Some(b) => (
                "search_unprepared_in",
                vec![
                    acct(),
                    a(id(b)),
                    u(SEARCH_VERSION),
                    a(V::By(from.clone())),
                    t(lower),
                    t(upper),
                ],
            ),
        };
        let mut rows = vec![];
        let mut cont: Option<Vec<u8>> = None;
        loop {
            let (d, page, next) = m.page(e, FRONTEND, name, &args, cont.as_deref()).unwrap();
            rows.extend(page);
            if !d.partial {
                break;
            }
            partial += 1;
            cont = Some(next);
        }
        let n = rows.len();
        let last = rows.last().map(|r| r[0].clone());
        out.extend(rows.into_iter().map(|r| r[0].clone()));
        match (n, last) {
            (256, Some(V::By(l))) => match successor(&l) {
                Some(next) => from = next,
                None => break,
            },
            _ => break,
        }
    }
    (out, partial)
}

/// How many rows search_candidate_blobs returns.
fn count_candidates(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    name: &str,
    term: &str,
    partial: &mut usize,
) -> usize {
    let args = [a(id(ACCOUNT)), u(SEARCH_VERSION), s(term)];
    let mut n = 0;
    let mut cont: Option<Vec<u8>> = None;
    loop {
        let (d, rows, next) = m.page(e, FRONTEND, name, &args, cont.as_deref()).unwrap();
        n += rows.len();
        if !d.partial {
            return n;
        }
        *partial += 1;
        cont = Some(next);
    }
}

/// Every email of [lower, upper] (in `mailbox`), by 4a's ascending email
/// pages: a full page continues from its last key's successor.
fn every(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    mailbox: Option<u8>,
    lower: i64,
    upper: i64,
    partial: &mut usize,
) -> BTreeSet<V> {
    let acct = || a(id(ACCOUNT));
    let mut out = BTreeSet::new();
    let (mut at, mut after) = (lower, vec![0u8; 16]);
    loop {
        let (name, args) = match mailbox {
            None => (
                "email_page_asc",
                vec![acct(), t(at), a(V::By(after.clone())), t(upper)],
            ),
            Some(b) => (
                "email_page_asc_in",
                vec![acct(), a(id(b)), t(at), a(V::By(after.clone())), t(upper)],
            ),
        };
        let mut rows = vec![];
        let mut cont: Option<Vec<u8>> = None;
        loop {
            let (d, page, next) = m.page(e, FRONTEND, name, &args, cont.as_deref()).unwrap();
            rows.extend(page);
            if !d.partial {
                break;
            }
            *partial += 1;
            cont = Some(next);
        }
        let n = rows.len();
        let last = rows.last().map(|r| (r[1].t(), r[0].by().to_vec()));
        out.extend(rows.into_iter().map(|r| r[0].clone()));
        match (n, last.and_then(|(t, l)| Some((t, successor(&l)?)))) {
            (256, Some((t, next))) => (at, after) = (t, next),
            _ => return out,
        }
    }
}

/// A search world: the fixture's six emails (blobs without search
/// rows), and blobs whose rows cover each case PostgreSQL's union
/// decides on.
struct SearchWorld {
    mails: Vec<Mail>,
    rows: BTreeMap<V, Row>,
}

/// Seed one blob with an email list, and its search row when `row`.
fn seed_search_blob(
    m: &mut Mta<'_>,
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    w: &mut SearchWorld,
    blob: V,
    row: Option<Row>,
    mails: &[(V, i64, bool)],
) {
    let acct = || a(id(ACCOUNT));
    let body = b"body";
    let tk = upload(db, body);
    let up = [Upload {
        add: tk.add(),
        trigrams: None,
    }];
    let b = V::Blob(td_db::checksum::sha256(body));
    ok(m.txn_op(
        e,
        OWNER,
        [0; 16],
        &[("s2_blob", vec![acct(), a(blob.clone()), u(4), a(b), u(5)])],
        &up,
    ));
    drop(tk);
    for chunk in mails.chunks(1024) {
        // One received_at a call: group by it.
        let mut by_at: BTreeMap<i64, Vec<V>> = BTreeMap::new();
        for (i, at, _) in chunk {
            by_at.entry(*at).or_default().push(i.clone());
        }
        for (at, ids) in by_at {
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "s2_emails",
                    vec![acct(), a(blob.clone()), a(id(60)), t(at), u(5), arr(&ids)],
                )],
            ));
        }
        let inbox: Vec<V> = chunk
            .iter()
            .filter(|(_, _, i)| *i)
            .map(|(i, _, _)| i.clone())
            .collect();
        if !inbox.is_empty() {
            ok(m.txn(
                e,
                OWNER,
                &[("s2_members", vec![acct(), a(id(INBOX)), u(5), arr(&inbox)])],
            ));
        }
    }
    for (i, at, inbox) in mails {
        w.mails.push(Mail {
            id: i.clone(),
            at: *at,
            blob: blob.clone(),
            inbox: *inbox,
        });
    }
    if let Some(r) = row {
        let text = r.text.clone();
        let fields: &[u8] = b"fields";
        let ft = upload(db, fields);
        let tt = text.as_ref().map(|x| upload(db, x));
        let set = text.as_ref().map(|x| trigrams(x));
        let mut up = vec![Upload {
            add: ft.add(),
            trigrams: None,
        }];
        if let Some(tt) = &tt {
            up.push(Upload {
                add: tt.add(),
                trigrams: if r.overflow { None } else { set.as_deref() },
            });
        }
        let (version, dig) = (r.version, r.digest);
        let text_arg = match &text {
            Some(x) => a(V::Blob(td_db::checksum::sha256(x))),
            None => null(),
        };
        ok(m.txn_op(
            e,
            OWNER,
            [0; 16],
            &[(
                "s2_search",
                vec![
                    acct(),
                    a(blob.clone()),
                    u(version),
                    u(4),
                    a(digest(dig)),
                    a(V::Blob(td_db::checksum::sha256(fields))),
                    text_arg,
                    a(V::B(r.incomplete)),
                ],
            )],
            &up,
        ));
        w.rows.insert(blob, r);
    }
}

fn prepared(text: &[u8]) -> Option<Row> {
    Some(Row {
        version: SEARCH_VERSION,
        digest: BODY_DIGEST,
        text: Some(text.to_vec()),
        overflow: false,
        incomplete: false,
    })
}

/// The model's candidate set under `pick`.
fn model(
    w: &SearchWorld,
    term: &[u8],
    mailbox: Option<u8>,
    lower: i64,
    upper: i64,
    pick: fn(Option<&Row>, &[u8]) -> bool,
) -> BTreeSet<V> {
    w.mails
        .iter()
        .filter(|x| x.at >= lower && x.at <= upper)
        .filter(|x| match mailbox {
            None => true,
            Some(INBOX) => x.inbox,
            Some(_) => false,
        })
        .filter(|x| pick(w.rows.get(&x.blob), term))
        .map(|x| x.id.clone())
        .collect()
}

#[test]
fn search_candidates_hold_postgres_s() {
    with_world(64, |m, db, e, _| {
        let mut w = SearchWorld {
            mails: vec![],
            rows: BTreeMap::new(),
        };
        // The fixture's emails have no search row: always candidates.
        for (n, at, inbox) in [
            (1, 100, true),
            (2, 200, true),
            (3, 200, true),
            (4, 300, false),
            (5, 50, false),
            (6, 400, false),
        ] {
            w.mails.push(Mail {
                id: id(n),
                at,
                blob: id(n),
                inbox,
            });
        }
        let stale = |version: u64, digest: u8| {
            Some(Row {
                version,
                digest,
                text: Some(b"nothing to see".to_vec()),
                overflow: false,
                incomplete: false,
            })
        };
        let cases: Vec<(u8, Option<Row>, Mails)> = vec![
            (0x21, prepared(b"hello world"), vec![(id(0x21), 500, true)]),
            // Two emails of one blob, at one received_at.
            (
                0x22,
                prepared(b"say hello there"),
                vec![(id(0x22), 600, false), (id(0x23), 600, true)],
            ),
            (0x24, prepared(b"goodbye"), vec![(id(0x24), 700, true)]),
            // Not current by version, then by digest: PostgreSQL's
            // second branch takes them whatever their text.
            (0x25, stale(1, BODY_DIGEST), vec![(id(0x25), 800, true)]),
            (
                0x26,
                stale(SEARCH_VERSION, 0x56),
                vec![(id(0x26), 800, false)],
            ),
            // Current without a candidate text: the second branch.
            (
                0x27,
                Some(Row {
                    version: SEARCH_VERSION,
                    digest: BODY_DIGEST,
                    text: None,
                    overflow: false,
                    incomplete: false,
                }),
                vec![(id(0x27), 900, true)],
            ),
            // Every trigram of "hello" but not the word: a candidate
            // td-mta's verification drops.
            (0x28, prepared(b"hell yellow"), vec![(id(0x28), 1000, true)]),
            // An upload without its set: overflow, always a candidate.
            (
                0x29,
                Some(Row {
                    version: SEARCH_VERSION,
                    digest: BODY_DIGEST,
                    text: Some(b"nothing here".to_vec()),
                    overflow: true,
                    incomplete: false,
                }),
                vec![(id(0x29), 1100, false)],
            ),
            // Not all of the body's text: always a candidate, once.
            (
                0x2D,
                Some(Row {
                    version: SEARCH_VERSION,
                    digest: BODY_DIGEST,
                    text: Some(b"goodbye, and".to_vec()),
                    overflow: false,
                    incomplete: true,
                }),
                vec![(id(0x2D), 1100, true)],
            ),
            // A matching row no email names: no candidate.
            (0x2A, prepared(b"hello orphan"), vec![]),
            // Twenty emails of one blob, past the join's 16.
            (
                0x2B,
                prepared(b"hello big"),
                (0..20)
                    .map(|n| (nid(2000 + n, 0xB0), 1200, n % 2 == 0))
                    .collect(),
            ),
            // 900 emails outside Inbox ahead, in the blob's id order, of
            // three inside it: the join's scan and the second branch's
            // storage reads cut pages.
            (
                0x2C,
                prepared(b"hello crowd"),
                (0..900)
                    .map(|n| (nid(n, 0xC0), 1300, false))
                    .chain((1000..1003).map(|n| (nid(n, 0xC1), 1300, true)))
                    .collect(),
            ),
        ];
        for (blob, row, mails) in cases {
            seed_search_blob(m, db, e, &mut w, id(blob), row, &mails);
        }
        let drops: BTreeSet<V> = [id(0x28), id(0x29), id(0x2D)].into_iter().collect();
        let mut cut = 0;
        // The rows pending, as uploaded, then merged into postings.
        for merged in [false, true] {
            if merged {
                assert!(m.merge_trigrams(e) > 0, "no merge step ran");
            }
            for term in ["hello", "goodbye", "absent"] {
                for mailbox in [None, Some(INBOX), Some(EMPTY)] {
                    for (lower, upper) in [
                        (i64::MIN, i64::MAX),
                        (600, 600),
                        (601, 1250),
                        (0, 99),
                        (1300, 1300),
                    ] {
                        let (got, partial) = collect(m, e, term, mailbox, lower, upper);
                        cut += partial;
                        let tb = term.as_bytes();
                        let want = model(&w, tb, mailbox, lower, upper, tdb_candidate);
                        let pg = model(&w, tb, mailbox, lower, upper, pg_candidate);
                        let at = format!("{term} {mailbox:?} [{lower}, {upper}]");
                        assert_eq!(got, want, "{at}");
                        assert!(pg.is_subset(&got), "{at}");
                        assert!(got.difference(&pg).all(|x| drops.contains(x)), "{at}");
                    }
                }
            }
        }
        assert!(cut > 0, "no page was cut");
    });
}

// ---- state dumps ----------------------------------------------------------

/// Every table these statements write, for one account: what a refused
/// Txn must leave as it was.
const DUMPS: &[&str] = &[
    "d2_account",
    "d2_emails",
    "d2_blobs",
    "d2_blob_ids",
    "d2_threads",
    "d2_mailboxes",
    "d2_anchors",
    "d2_smtp",
    "d2_usage",
    "d2_auth",
    "d2_dkim",
    "d2_summaries",
    "d2_fields",
    "d2_interpretations",
    "d2_search",
    "d2_leases",
    "d2_submissions",
    "d2_recipients",
    "d2_attempts",
    "d2_owners",
    "dump_changes",
    "dump_memberships",
    "dump_keywords",
];

fn state(m: &mut Mta<'_>, e: &Eng<'_>, account: u8) -> Vec<Vec<Vec<V>>> {
    DUMPS
        .iter()
        .map(|d| m.query(e, OWNER, d, &[a(id(account))]))
        .collect()
}

fn dump(m: &mut Mta<'_>, e: &Eng<'_>, name: &str, account: u8) -> Vec<Vec<V>> {
    m.query(e, OWNER, name, &[a(id(account))])
}

// ---- receiving -------------------------------------------------------------

const SECOND: u8 = 2;
const SECOND_INBOX: u8 = 20;
const JUNK: u8 = 14;
const BODY: &[u8] = b"From: a@example.net\r\n\r\nhello";

/// One delivery, as td-mta's write_delivery would send it.
#[derive(Clone)]
struct Delivery {
    account: u8,
    old: u64,
    email: u8,
    thread: u8,
    new_thread: bool,
    mailbox: u8,
    junk: Option<&'static str>,
    blob: u8,
    bytes: u64,
    recipients: Vec<String>,
    message_id: Option<&'static str>,
    body_cap: u64,
    blob_cap: u64,
    generation: u64,
}

impl Delivery {
    fn new(account: u8, old: u64, mailbox: u8) -> Self {
        Delivery {
            account,
            old,
            email: 0x31,
            thread: 0x51,
            new_thread: true,
            mailbox,
            junk: None,
            blob: 0x31,
            bytes: BODY.len() as u64,
            recipients: vec!["me@example.org".into(), "me+x@example.org".into()],
            message_id: Some("<m1@example.net>"),
            body_cap: 1 << 20,
            blob_cap: 100,
            generation: 1,
        }
    }

    fn call(&self) -> (&'static str, Vec<A>) {
        (
            "receive_deliver",
            vec![
                a(id(self.account)),
                u(self.old),
                u(self.generation),
                a(id(VERSION)),
                a(id(self.email)),
                a(id(self.thread)),
                a(V::B(self.new_thread)),
                a(id(self.mailbox)),
                self.junk.map_or(null(), s),
                a(id(self.blob)),
                a(V::Blob(td_db::checksum::sha256(BODY))),
                u(self.bytes),
                a(digest(0x77)),
                t(5_000),
                u(4),
                a(V::By(vec![192, 0, 2, 7])),
                null(),
                u(2),
                s("mx.example.net"),
                s("a@example.net"),
                A::Arr(self.recipients.iter().map(|r| txt(r)).collect()),
                self.message_id.map_or(null(), s),
                u(self.body_cap),
                u(self.blob_cap),
            ],
        )
    }
}

const PART: &[u8] = b"part table";

/// Run a Txn as receive with fresh uploads of the body and the part
/// table: a ticket is spent by the Txn that claims it.
fn receive(m: &mut Mta<'_>, db: &SDb<'_>, e: &mut Eng<'_>, calls: &[(&str, Vec<A>)]) -> End {
    let tk = upload(db, BODY);
    let pt = upload(db, PART);
    let up = [
        Upload {
            add: tk.add(),
            trigrams: None,
        },
        Upload {
            add: pt.add(),
            trigrams: None,
        },
    ];
    m.txn_op(e, "receive", [0; 16], calls, &up)
}

fn accounts(xs: &[u8]) -> A {
    A::Arr(xs.iter().map(|&x| id(x)).collect())
}

/// receive_summaries, receive_interpretations, receive_authentication
/// and two receive_signature calls for `email` in `accts`.
fn derived(accts: &[u8], email: u8, blob: u8, part: &[u8]) -> Vec<(&'static str, Vec<A>)> {
    let fields = A::Arr(vec![
        V::By(b"subject".to_vec()),
        V::By(b"from".to_vec()),
        V::By(b"to".to_vec()),
        V::By(b"date".to_vec()),
    ]);
    let sig = |ordinal: u64, result: &str, algorithm: Option<&str>| {
        (
            "receive_signature",
            vec![
                accounts(accts),
                a(id(email)),
                u(ordinal),
                s(result),
                algorithm.map_or(null(), s),
                s("example.net"),
                s("sel"),
                algorithm.map_or(null(), |_| u(2048)),
            ],
        )
    };
    vec![
        (
            "receive_summaries",
            vec![
                accounts(accts),
                a(id(email)),
                a(id(blob)),
                u(3),
                u(BODY.len() as u64),
                a(digest(0x77)),
                fields,
            ],
        ),
        (
            "receive_interpretations",
            vec![
                accounts(accts),
                a(id(email)),
                a(id(blob)),
                u(1),
                u(BODY.len() as u64),
                a(digest(0x77)),
                u(23),
                a(V::Blob(td_db::checksum::sha256(part))),
                a(V::By(vec![0xAB; 32])),
                a(digest(0x78)),
            ],
        ),
        (
            "receive_authentication",
            vec![
                accounts(accts),
                a(id(email)),
                s("pass"),
                s("example.net"),
                a(V::B(false)),
                a(V::B(true)),
                s("pass"),
                s("example.net"),
                s("example.net"),
                s("reject"),
                a(V::B(false)),
                a(V::B(true)),
                s("dkim"),
            ],
        ),
        sig(0, "pass", Some("ed25519-sha256")),
        sig(1, "permerror", None),
    ]
}

/// A second account at sequence 5 with an Inbox, and both accounts'
/// usage.
fn second_account(m: &mut Mta<'_>, e: &mut Eng<'_>) {
    ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(SECOND)), u(5)])]));
    ok(m.txn(
        e,
        OWNER,
        &[
            (
                "seed_mailbox",
                vec![
                    a(id(SECOND)),
                    a(id(SECOND_INBOX)),
                    s("Inbox"),
                    null(),
                    s("inbox"),
                    u(1),
                ],
            ),
            ("seed_usage", vec![a(id(ACCOUNT)), u(100), u(6), u(0), u(0)]),
            ("seed_usage", vec![a(id(SECOND)), u(0), u(0), u(0), u(0)]),
        ],
    ));
}

#[test]
fn a_delivery_writes_what_postgres_writes() {
    with_world(48, |m, db, e, _| {
        second_account(m, e);
        let acct = || a(id(ACCOUNT));
        // The snapshot: the account, the selection, the Inbox, no anchor.
        assert_eq!(
            m.query(e, RELAY, "account_state", &[acct()]),
            [vec![V::U(10), V::U(0)]]
        );
        assert_eq!(
            m.query(e, RELAY, "role_mailboxes", &[acct(), s("inbox")]),
            [vec![id(INBOX), V::U(1)]]
        );
        assert!(m
            .query(
                e,
                FRONTEND,
                "thread_anchor",
                &[acct(), s("<m1@example.net>")]
            )
            .is_empty());
        let d = Delivery::new(ACCOUNT, 10, INBOX);
        let before = state(m, e, ACCOUNT);
        let got = ok(receive(m, db, e, &[d.call()]));
        assert_eq!(got, [vec![V::U(11), V::T(NOW)]]);
        let after = state(m, e, ACCOUNT);
        // Each table: the rows PostgreSQL's INSERTs and UPDATEs leave.
        let email = vec![
            id(0x31),
            id(0x31),
            id(0x51),
            V::T(5_000),
            V::U(1),
            V::U(4),
            V::By(vec![192, 0, 2, 7]),
            V::N,
            V::U(2),
            txt("mx.example.net"),
            txt("a@example.net"),
            V::U(2),
            V::U(11),
        ];
        assert!(dump(m, e, "d2_emails", ACCOUNT).contains(&email));
        assert!(dump(m, e, "d2_blobs", ACCOUNT).contains(&vec![
            id(0x31),
            V::U(BODY.len() as u64),
            digest(0x77),
            V::T(NOW),
            V::U(11),
            V::Blob(td_db::checksum::sha256(BODY)),
        ]));
        assert!(dump(m, e, "d2_blob_ids", ACCOUNT).contains(&vec![id(0x31)]));
        assert!(dump(m, e, "d2_threads", ACCOUNT).contains(&vec![id(0x51), V::U(11)]));
        assert_eq!(
            dump(m, e, "d2_smtp", ACCOUNT),
            [
                vec![id(0x31), V::U(0), txt("me@example.org")],
                vec![id(0x31), V::U(1), txt("me+x@example.org")],
            ]
        );
        assert!(dump(m, e, "dump_memberships", ACCOUNT).contains(&vec![
            id(0x31),
            id(INBOX),
            V::U(11)
        ]));
        assert_eq!(
            dump(m, e, "d2_anchors", ACCOUNT),
            [vec![txt("<m1@example.net>"), id(0x31), V::U(11)]]
        );
        let inbox = dump(m, e, "d2_mailboxes", ACCOUNT);
        assert_eq!(inbox[0][0], id(INBOX));
        assert_eq!(inbox[0][6], V::U(11));
        assert_eq!(
            dump(m, e, "dump_changes", ACCOUNT),
            [
                vec![V::U(11), V::U(0), V::U(3), V::U(1), id(0x31)],
                vec![V::U(11), V::U(1), V::U(2), V::U(1), id(0x51)],
                vec![V::U(11), V::U(2), V::U(1), V::U(2), id(INBOX)],
            ]
        );
        assert_eq!(
            dump(m, e, "d2_usage", ACCOUNT),
            [vec![
                V::U(100 + BODY.len() as u64),
                V::U(7),
                V::U(0),
                V::U(0),
                V::U(0)
            ]]
        );
        // Nothing else moved: the tables a delivery does not write.
        for (i, name) in DUMPS.iter().enumerate() {
            if [
                "d2_account",
                "d2_emails",
                "d2_blobs",
                "d2_blob_ids",
                "d2_threads",
                "d2_mailboxes",
                "d2_anchors",
                "d2_smtp",
                "d2_usage",
                "dump_changes",
                "dump_memberships",
            ]
            .contains(name)
            {
                assert_ne!(before[i], after[i], "{name}");
            } else {
                assert_eq!(before[i], after[i], "{name}");
            }
        }

        // A reply: select_thread finds the first message's thread by its
        // anchor; no Message-ID, so no anchor; the thread updated.
        assert_eq!(
            m.query(
                e,
                FRONTEND,
                "thread_anchor",
                &[acct(), s("<m1@example.net>")]
            ),
            [vec![id(0x31), id(0x51), V::U(11), V::U(11), V::U(11)]]
        );
        let reply = Delivery {
            email: 0x32,
            blob: 0x32,
            new_thread: false,
            message_id: None,
            recipients: vec!["me@example.org".into()],
            ..Delivery::new(ACCOUNT, 11, INBOX)
        };
        assert_eq!(
            ok(receive(m, db, e, &[reply.call()])),
            [vec![V::U(12), V::T(NOW)]]
        );
        assert!(dump(m, e, "d2_threads", ACCOUNT).contains(&vec![id(0x51), V::U(12)]));
        assert_eq!(dump(m, e, "d2_anchors", ACCOUNT).len(), 1);
        assert_eq!(
            dump(m, e, "dump_changes", ACCOUNT)[3..],
            [
                vec![V::U(12), V::U(0), V::U(3), V::U(1), id(0x32)],
                vec![V::U(12), V::U(1), V::U(2), V::U(2), id(0x51)],
                vec![V::U(12), V::U(2), V::U(1), V::U(2), id(INBOX)],
            ]
        );

        // Junk created for a DMARC-junk delivery: junk::destination's
        // insert, its change a creation, the new mailbox not updated.
        let junk = Delivery {
            email: 0x33,
            blob: 0x33,
            thread: 0x53,
            mailbox: JUNK,
            junk: Some("Junk"),
            message_id: Some("<m3@example.net>"),
            ..Delivery::new(ACCOUNT, 12, JUNK)
        };
        ok(receive(m, db, e, &[junk.call()]));
        assert!(dump(m, e, "d2_mailboxes", ACCOUNT).contains(&vec![
            id(JUNK),
            txt("Junk"),
            V::N,
            txt("junk"),
            V::U(0),
            V::B(true),
            V::U(13),
        ]));
        assert_eq!(
            dump(m, e, "dump_changes", ACCOUNT)[6..],
            [
                vec![V::U(13), V::U(0), V::U(3), V::U(1), id(0x33)],
                vec![V::U(13), V::U(1), V::U(2), V::U(1), id(0x53)],
                vec![V::U(13), V::U(2), V::U(1), V::U(1), id(JUNK)],
            ]
        );
        assert_eq!(
            m.query(e, RELAY, "role_mailboxes", &[acct(), s("junk")]),
            [vec![id(JUNK), V::U(13)]]
        );

        // A fanout to both accounts in one Txn, with the rows the
        // message decides once for both.
        let first = Delivery {
            email: 0x34,
            blob: 0x34,
            thread: 0x54,
            message_id: Some("<m4@example.net>"),
            recipients: vec!["me@example.org".into()],
            ..Delivery::new(ACCOUNT, 13, INBOX)
        };
        let second = Delivery {
            account: SECOND,
            recipients: vec!["you@example.org".into(), "you2@example.org".into()],
            ..Delivery {
                mailbox: SECOND_INBOX,
                ..first.clone()
            }
        };
        let second = Delivery { old: 5, ..second };
        let mut calls = vec![first.call(), second.call()];
        calls.extend(derived(&[ACCOUNT, SECOND], 0x34, 0x34, PART));
        assert_eq!(
            ok(receive(m, db, e, &calls)),
            [vec![V::U(14), V::T(NOW)], vec![V::U(6), V::T(NOW)]]
        );
        // A reply into a thread, Junk made, a fanout: each counted.
        for acct in [ACCOUNT, SECOND] {
            super::counters::assert_counted(m, e, &id(acct), "deliveries");
        }
        for (acct, seq, rcpts) in [
            (ACCOUNT, 14, vec!["me@example.org"]),
            (SECOND, 6, vec!["you@example.org", "you2@example.org"]),
        ] {
            let smtp: Vec<Vec<V>> = rcpts
                .iter()
                .enumerate()
                .map(|(n, r)| vec![id(0x34), V::U(n as u64), txt(r)])
                .collect();
            let all = dump(m, e, "d2_smtp", acct);
            let mine: Vec<Vec<V>> = all.into_iter().filter(|r| r[0] == id(0x34)).collect();
            assert_eq!(mine, smtp, "{acct}");
            assert_eq!(
                dump(m, e, "d2_summaries", acct),
                [vec![
                    id(0x34),
                    V::U(3),
                    V::U(BODY.len() as u64),
                    digest(0x77)
                ]]
            );
            assert_eq!(
                dump(m, e, "d2_fields", acct)
                    .iter()
                    .map(|r| r[1].clone())
                    .collect::<Vec<_>>(),
                [V::U(0), V::U(1), V::U(2), V::U(3)]
            );
            assert_eq!(dump(m, e, "d2_interpretations", acct).len(), 1);
            assert_eq!(
                dump(m, e, "d2_auth", acct)[0][..3],
                [id(0x34), txt("pass"), txt("example.net")]
            );
            assert_eq!(
                dump(m, e, "d2_dkim", acct),
                [
                    vec![
                        id(0x34),
                        V::U(0),
                        txt("pass"),
                        txt("ed25519-sha256"),
                        txt("example.net"),
                        txt("sel"),
                        V::U(2048)
                    ],
                    vec![
                        id(0x34),
                        V::U(1),
                        txt("permerror"),
                        V::N,
                        txt("example.net"),
                        txt("sel"),
                        V::N
                    ],
                ]
            );
            assert_eq!(dump(m, e, "d2_account", acct)[0][0], V::U(seq));
        }
    });
}

/// Each guard of a delivery refuses its whole Txn, nothing applied, with
/// the error td-mta's PostgreSQL path returns.
#[test]
fn a_delivery_s_guards_refuse_and_apply_nothing() {
    with_world(48, |m, db, e, _| {
        second_account(m, e);
        let code = |m: &Mta<'_>, n: &str| m.code(n);
        // A used email id: an existing email, then a destroyed one's
        // change row.
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s2_change",
                vec![a(id(ACCOUNT)), u(9), u(0), u(3), u(3), a(id(0x3D))],
            )],
        ));
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s2_change",
                vec![a(id(ACCOUNT)), u(9), u(1), u(2), u(3), a(id(0x5D))],
            )],
        ));
        let before = state(m, e, ACCOUNT);
        let before2 = state(m, e, SECOND);
        let d = Delivery::new(ACCOUNT, 10, INBOX);
        let cases: Vec<(&str, Calls, End)> = vec![
            (
                "stale",
                vec![Delivery {
                    old: 9,
                    ..d.clone()
                }
                .call()],
                End::Refused(0, code(m, "stale")),
            ),
            (
                "policy",
                vec![Delivery {
                    generation: 2,
                    ..d.clone()
                }
                .call()],
                End::Refused(0, code(m, "policy")),
            ),
            (
                "quota: one byte past the cap",
                vec![Delivery {
                    body_cap: 100 + BODY.len() as u64 - 1,
                    ..d.clone()
                }
                .call()],
                End::Refused(0, code(m, "quota")),
            ),
            (
                "quota: the blob count at its cap",
                vec![Delivery {
                    blob_cap: 6,
                    ..d.clone()
                }
                .call()],
                End::Refused(0, code(m, "quota")),
            ),
            (
                "used email",
                vec![Delivery {
                    email: 1,
                    ..d.clone()
                }
                .call()],
                End::Refused(0, code(m, "conflict")),
            ),
            (
                "destroyed email",
                vec![Delivery {
                    email: 0x3D,
                    ..d.clone()
                }
                .call()],
                End::Refused(0, code(m, "conflict")),
            ),
            (
                "used thread",
                vec![Delivery {
                    thread: 50,
                    ..d.clone()
                }
                .call()],
                End::Refused(0, code(m, "conflict")),
            ),
            (
                "destroyed thread",
                vec![Delivery {
                    thread: 0x5D,
                    ..d.clone()
                }
                .call()],
                End::Refused(0, code(m, "conflict")),
            ),
            (
                "missing thread",
                vec![Delivery {
                    new_thread: false,
                    ..d.clone()
                }
                .call()],
                End::Refused(0, code(m, "integrity")),
            ),
            (
                "used blob",
                vec![Delivery {
                    blob: 1,
                    ..d.clone()
                }
                .call()],
                End::Refused(0, code(m, "conflict")),
            ),
            (
                "used junk id",
                vec![Delivery {
                    mailbox: ARCHIVE,
                    junk: Some("Junk"),
                    ..d.clone()
                }
                .call()],
                End::Refused(0, code(m, "conflict")),
            ),
            (
                "no such mailbox",
                vec![Delivery {
                    mailbox: JUNK,
                    ..d.clone()
                }
                .call()],
                End::Refused(0, code(m, "integrity")),
            ),
            (
                "the message's rows without the delivery",
                derived(&[ACCOUNT], 0x31, 0x31, PART),
                End::Refused(0, code(m, "stale")),
            ),
            (
                "the message's rows for an account the Txn did not reach",
                {
                    let mut c = vec![d.call()];
                    c.extend(derived(&[ACCOUNT, SECOND], 0x31, 0x31, PART));
                    c
                },
                End::Refused(1, code(m, "stale")),
            ),
            (
                "a signature's ordinal past the rows",
                {
                    let mut c = vec![d.call()];
                    c.extend(derived(&[ACCOUNT], 0x31, 0x31, PART));
                    c.remove(4);
                    c
                },
                End::Refused(4, code(m, "integrity")),
            ),
            (
                "ordinal 2 after only 0",
                {
                    let mut c = vec![d.call()];
                    c.extend(derived(&[ACCOUNT], 0x31, 0x31, PART));
                    c[5].1[2] = u(2);
                    c
                },
                End::Refused(5, code(m, "integrity")),
            ),
            (
                // The primary key's: undeclared.
                "a repeated ordinal",
                {
                    let mut c = vec![d.call()];
                    c.extend(derived(&[ACCOUNT], 0x31, 0x31, PART));
                    c[5].1[2] = u(0);
                    c
                },
                End::Refused(5, 0),
            ),
            (
                "three summary fields",
                {
                    let mut c = vec![d.call()];
                    c.extend(derived(&[ACCOUNT], 0x31, 0x31, PART));
                    if let A::Arr(f) = &mut c[1].1[6] {
                        f.pop();
                    }
                    c
                },
                End::Refused(1, code(m, "integrity")),
            ),
            (
                // publish_body charges every account before it writes
                // any: one refused by its quota refuses the Txn, and
                // td-mta starts over with it moved to a failure notice.
                "a fanout with one account over its quota",
                vec![
                    d.call(),
                    Delivery {
                        account: SECOND,
                        old: 5,
                        mailbox: SECOND_INBOX,
                        body_cap: 1,
                        ..d.clone()
                    }
                    .call(),
                ],
                End::Refused(1, code(m, "quota")),
            ),
        ];
        for (what, calls, want) in cases {
            assert_eq!(receive(m, db, e, &calls), want, "{what}");
            assert_eq!(state(m, e, ACCOUNT), before, "{what}");
            assert_eq!(state(m, e, SECOND), before2, "{what}");
        }
        // admit(): a delivery of 0 bytes passes over a full byte cap,
        // and one exactly reaching the cap passes.
        ok(receive(
            m,
            db,
            e,
            &[Delivery {
                body_cap: 100 + BODY.len() as u64,
                ..d.clone()
            }
            .call()],
        ));
        ok(receive(
            m,
            db,
            e,
            &[Delivery {
                old: 11,
                email: 0x35,
                blob: 0x35,
                thread: 0x55,
                bytes: 0,
                body_cap: 0,
                message_id: None,
                ..d.clone()
            }
            .call()],
        ));
        // receive_deliver is receive's and the owner's: no other login's
        // PostgreSQL grants cover smtp_receipt_recipients' INSERT.
        for role in ["frontend", "relay", "acme"] {
            assert!(!holds(m, role, "receive_deliver"), "{role}");
            assert!(!holds(m, role, "receive_signature"), "{role}");
        }
        assert!(holds(m, "receive", "receive_deliver"));
    });
}

// ---- the relay's due scan and claim ---------------------------------------

const ROUTE: &str = "smtp";
const FRESH: [u64; 2] = [1, 1];
const RETRY: [u64; 2] = [3, 7];
const LATE: i64 = NOW + 10_000_000;

fn dest(n: u8) -> V {
    bytes(n, 32)
}

fn states(st: [u64; 2]) -> A {
    A::Arr(st.iter().map(|&x| V::U(x)).collect())
}

/// Submissions `ids` on `route` to `dest`, each with one recipient
/// unless `bare`.
#[allow(clippy::too_many_arguments)]
fn submissions(
    m: &mut Mta<'_>,
    e: &mut Eng<'_>,
    ids: &[V],
    send: i64,
    expires: i64,
    completed: Option<i64>,
    route: &str,
    to: u8,
) {
    for chunk in ids.chunks(512) {
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s2_submissions",
                vec![
                    a(id(ACCOUNT)),
                    a(id(1)),
                    t(send),
                    t(expires),
                    completed.map_or(null(), t),
                    s(route),
                    a(dest(to)),
                    arr(chunk),
                ],
            )],
        ));
    }
}

/// One recipient: (submission, ordinal, state, next).
fn recipient(
    m: &mut Mta<'_>,
    e: &mut Eng<'_>,
    sub: &V,
    ordinal: u64,
    state: u64,
    next: Option<i64>,
) {
    let attempts = u64::from(state != 1);
    ok(m.txn(
        e,
        OWNER,
        &[(
            "s2_recipient",
            vec![
                a(id(ACCOUNT)),
                a(sub.clone()),
                u(ordinal),
                u(state),
                a(V::B(state == 7)),
                u(attempts),
                next.map_or(null(), t),
            ],
        )],
    ));
}

/// A submission of the due model: its id, route, destination, send and
/// expiry times, completion, and recipients (state, next).
struct Sub {
    id: V,
    route: &'static str,
    to: u8,
    send: i64,
    expires: i64,
    completed: bool,
    rcpts: Vec<(u64, Option<i64>)>,
}

/// PostgreSQL's scan: the GROUP BY's min(next_attempt_at) of each
/// submission of the route with a recipient in `st` due at `now`,
/// ordered by (due, id), past the cursor, LIMIT 65.
fn pg_due(subs: &[Sub], now: i64, st: [u64; 2], after: Option<(i64, V)>) -> Vec<(i64, V)> {
    let mut out: Vec<(i64, V)> = subs
        .iter()
        .filter(|x| x.route == ROUTE && x.to == 0xD0 && !x.completed)
        .filter(|x| x.send <= now && x.expires > now)
        .filter_map(|x| {
            x.rcpts
                .iter()
                .filter(|(state, next)| st.contains(state) && next.is_some_and(|n| n <= now))
                .filter_map(|(_, n)| *n)
                .min()
                .map(|due| (due, x.id.clone()))
        })
        .filter(|k| after.as_ref().is_none_or(|c| k > c))
        .collect();
    out.sort();
    out.truncate(65);
    out
}

/// td-mta's: submission_due's pages whole, sorted, past the cursor, 65.
fn tdb_due(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    now: i64,
    st: [u64; 2],
    after: Option<(i64, V)>,
) -> (Vec<(i64, V)>, usize) {
    let mut all = vec![];
    let mut from = vec![0u8; 16];
    let mut cut = 0;
    loop {
        let args = vec![
            a(id(ACCOUNT)),
            s(ROUTE),
            a(dest(0xD0)),
            t(now),
            states(st),
            a(V::By(from.clone())),
        ];
        let mut rows = vec![];
        let mut cont: Option<Vec<u8>> = None;
        loop {
            let (d, page, next) = m
                .page(e, RELAY, "submission_due", &args, cont.as_deref())
                .unwrap();
            rows.extend(page);
            if !d.partial {
                break;
            }
            cut += 1;
            cont = Some(next);
        }
        let n = rows.len();
        let next = rows.last().and_then(|l| successor(l[0].by()));
        all.extend(rows.into_iter().map(|r| (r[1].t(), r[0].clone())));
        match next {
            Some(f) if n == 256 => from = f,
            _ => break,
        }
    }
    all.retain(|k| after.as_ref().is_none_or(|c| k > c));
    all.sort();
    all.truncate(65);
    (all, cut)
}

#[test]
fn the_due_scan_is_postgres_s_grouped_query() {
    with_world(64, |m, _, e, _| {
        let now = NOW;
        let mut subs: Vec<Sub> = vec![];
        let mut add = |m: &mut Mta<'_>, e: &mut Eng<'_>, sub: Sub| {
            submissions(
                m,
                e,
                std::slice::from_ref(&sub.id),
                sub.send,
                sub.expires,
                sub.completed.then_some(now - 1),
                sub.route,
                sub.to,
            );
            for (n, (state, next)) in sub.rcpts.iter().enumerate() {
                recipient(m, e, &sub.id, n as u64, *state, *next);
            }
            subs.push(sub);
        };
        let sub = |n: u8, rcpts: Vec<(u64, Option<i64>)>| Sub {
            id: id(0x80 + n),
            route: ROUTE,
            to: 0xD0,
            send: 0,
            expires: LATE,
            completed: false,
            rcpts,
        };
        // An all-zero id, which the first page's `after` names.
        add(
            m,
            e,
            Sub {
                id: V::By(vec![0; 16]),
                ..sub(0, vec![(1, Some(now - 20))])
            },
        );
        // The minimum is not the first ordinal's.
        add(
            m,
            e,
            sub(1, vec![(1, Some(now - 100)), (1, Some(now - 150))]),
        );
        // A tie on due with the first: id order.
        add(m, e, sub(2, vec![(1, Some(now - 150))]));
        // Fresh and retry rows: each kind its own minimum.
        add(
            m,
            e,
            sub(
                3,
                vec![
                    (3, Some(now - 400)),
                    (1, Some(now - 60)),
                    (7, Some(now - 70)),
                ],
            ),
        );
        // Uncertain without a retry time; in flight; due exactly now.
        add(m, e, sub(4, vec![(7, None), (2, None), (1, Some(now))]));
        // Not yet due.
        add(m, e, sub(5, vec![(1, Some(now + 1))]));
        // Completed; sent in the future; expiring now; sent now.
        add(
            m,
            e,
            Sub {
                completed: true,
                ..sub(6, vec![(1, Some(now - 5))])
            },
        );
        add(
            m,
            e,
            Sub {
                send: now + 1,
                ..sub(7, vec![(1, Some(now - 5))])
            },
        );
        add(
            m,
            e,
            Sub {
                expires: now,
                ..sub(8, vec![(1, Some(now - 5))])
            },
        );
        add(
            m,
            e,
            Sub {
                send: now,
                ..sub(9, vec![(1, Some(now - 5))])
            },
        );
        // Another route; the route at another destination.
        add(
            m,
            e,
            Sub {
                route: "other",
                ..sub(10, vec![(1, Some(now - 5))])
            },
        );
        add(
            m,
            e,
            Sub {
                to: 0xD1,
                ..sub(11, vec![(1, Some(now - 5))])
            },
        );
        // A hundred retry rows ahead of a fresh one in the index: the
        // fresh scan's exists passes them, past its scan of 64.
        let big = sub(12, vec![]);
        add(
            m,
            e,
            Sub {
                rcpts: vec![],
                ..big
            },
        );
        let big = id(0x8C);
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s2_ordinals",
                vec![
                    a(id(ACCOUNT)),
                    a(big.clone()),
                    u(4),
                    t(now - 900),
                    A::Arr((0..100).map(V::U).collect()),
                ],
            )],
        ));
        recipient(m, e, &big, 100, 1, Some(now - 10));
        if let Some(x) = subs.iter_mut().find(|x| x.id == big) {
            x.rcpts = (0..100)
                .map(|_| (4, Some(now - 900)))
                .chain([(1, Some(now - 10))])
                .collect();
        }
        // 300 completed submissions of the route ahead, by id, then 300
        // due ones: the scan cuts pages, and a page of 256 continues
        // from its last id.
        let done: Vec<V> = (0..300).map(|n| nid(n, 0x10)).collect();
        submissions(m, e, &done, 0, LATE, Some(now - 1), ROUTE, 0xD0);
        for chunk in done.chunks(150) {
            ok(m.txn(
                e,
                OWNER,
                &[("s2_fresh", vec![a(id(ACCOUNT)), t(now - 7), arr(chunk)])],
            ));
        }
        let due: Vec<V> = (0..300).map(|n| nid(300 + n, 0x11)).collect();
        submissions(m, e, &due, 0, LATE, None, ROUTE, 0xD0);
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s2_fresh",
                vec![a(id(ACCOUNT)), t(now - 7 - 300), arr(&due[..150])],
            )],
        ));
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s2_fresh",
                vec![a(id(ACCOUNT)), t(now - 3), arr(&due[150..])],
            )],
        ));
        for (i, x) in done.iter().chain(&due).enumerate() {
            subs.push(Sub {
                id: x.clone(),
                route: ROUTE,
                to: 0xD0,
                send: 0,
                expires: LATE,
                completed: i < 300,
                rcpts: vec![(1, Some(if i < 450 { now - 307 } else { now - 3 }))],
            });
        }
        // Done submissions' recipients were seeded due at now - 7.
        for x in subs.iter_mut() {
            if done.contains(&x.id) {
                x.rcpts = vec![(1, Some(now - 7))];
            }
        }
        let mut cut = 0;
        for st in [FRESH, RETRY] {
            for at in [now, now - 100, now - 150, now - 151, now + 5] {
                let mut after = None;
                // Walk PostgreSQL's pages of 65 by their cursor.
                for _ in 0..10 {
                    let want = pg_due(&subs, at, st, after.clone());
                    let (got, c) = tdb_due(m, e, at, st, after.clone());
                    cut += c;
                    assert_eq!(got, want, "{st:?} at {at} after {after:?}");
                    if want.len() < 65 {
                        break;
                    }
                    after = want.last().cloned();
                }
            }
        }
        assert!(cut > 0, "no page was cut");
    });
}

/// The claim's world: an owner of the route, a submission on it with
/// five fresh recipients due and one not.
const SUB: u8 = 0x90;

fn claim_world(m: &mut Mta<'_>, e: &mut Eng<'_>) {
    ok(m.txn(
        e,
        OWNER,
        &[(
            "seed_owner",
            vec![
                a(id(ACCOUNT)),
                s(ROUTE),
                a(dest(0xD0)),
                u(1),
                a(id(0xA1)),
                a(id(0xA2)),
                t(NOW - 10),
                t(NOW + 30_000),
            ],
        )],
    ));
    submissions(m, e, &[id(SUB)], 0, LATE, None, ROUTE, 0xD0);
    submissions(m, e, &[id(SUB + 1)], 0, LATE, None, "other", 0xD0);
    submissions(m, e, &[id(SUB + 2)], 0, LATE, Some(NOW - 1), ROUTE, 0xD0);
    submissions(m, e, &[id(SUB + 3)], NOW + 1, LATE, None, ROUTE, 0xD0);
    for o in 0..5 {
        recipient(m, e, &id(SUB), o, 1, Some(NOW - 50 + o as i64));
    }
    recipient(m, e, &id(SUB), 5, 1, Some(NOW + 1));
    recipient(m, e, &id(SUB), 6, 3, Some(NOW - 50));
    for sub in [SUB + 1, SUB + 2, SUB + 3] {
        recipient(m, e, &id(sub), 0, 1, Some(NOW - 50));
    }
}

/// An attempt_claim call: the claimant A of generation 1 at `at`.
#[derive(Clone)]
struct Claim {
    old: u64,
    selection: u64,
    route: &'static str,
    generation: u64,
    boot: u8,
    sub: u8,
    attempt: u8,
    at: i64,
    st: [u64; 2],
    ordinals: Vec<u64>,
}

impl Claim {
    fn new() -> Self {
        Claim {
            old: 10,
            selection: 1,
            route: ROUTE,
            generation: 1,
            boot: 0xA1,
            sub: SUB,
            attempt: 0xAB,
            at: NOW,
            st: FRESH,
            ordinals: vec![0, 1, 2, 3, 4],
        }
    }

    fn call(&self) -> (&'static str, Vec<A>) {
        let encoded: Vec<u8> = self
            .ordinals
            .iter()
            .flat_map(|&o| (o as u32).to_be_bytes())
            .collect();
        (
            "attempt_claim",
            vec![
                a(id(ACCOUNT)),
                u(self.old),
                u(self.selection),
                a(id(VERSION)),
                s(self.route),
                a(dest(0xD0)),
                u(self.generation),
                a(id(self.boot)),
                a(id(0xA2)),
                a(id(self.sub)),
                a(id(self.attempt)),
                a(digest(0x99)),
                t(self.at),
                states(self.st),
                A::Arr(self.ordinals.iter().map(|&o| V::U(o)).collect()),
                a(V::By(encoded)),
            ],
        )
    }
}

#[test]
fn a_claim_writes_what_postgres_writes() {
    with_world(48, |m, _, e, _| {
        claim_world(m, e);
        let acct = || a(id(ACCOUNT));
        // The snapshot: the first 100 due fresh recipients in ordinal
        // order, at the claim's time.
        let due = m.query(
            e,
            RELAY,
            "due_recipients",
            &[acct(), a(id(SUB)), t(NOW), states(FRESH)],
        );
        let ordinals: Vec<V> = due.iter().map(|r| r[0].clone()).collect();
        assert_eq!(ordinals, (0..5).map(V::U).collect::<Vec<_>>());
        assert!(m
            .query(e, RELAY, "attempt_row", &[acct(), a(id(0xAB))])
            .is_empty());
        let before = dump(m, e, "d2_recipients", ACCOUNT);
        assert_eq!(
            ok(m.txn(e, RELAY, &[Claim::new().call()])),
            [vec![V::U(11)]]
        );
        let after = dump(m, e, "d2_recipients", ACCOUNT);
        for (b, r) in before.iter().zip(&after) {
            let claimed = b[0] == id(SUB) && b[1].u() < 5;
            if claimed {
                // `UPDATE td_mta.recipients SET state=2,attempt_id=$3,
                // attempt_count=attempt_count+1,last_attempt_at=$4,
                // phase=1,next_attempt_at=NULL,reason=0,diagnostic='',
                // changed=$5`.
                assert_eq!(
                    r[2..],
                    [
                        V::U(2),
                        V::B(false),
                        id(0xAB),
                        V::U(1),
                        V::T(NOW),
                        V::U(1),
                        V::N,
                        V::U(0),
                        txt(""),
                        V::U(11)
                    ]
                );
            } else {
                assert_eq!(b, r);
            }
        }
        let subs = dump(m, e, "d2_submissions", ACCOUNT);
        assert_eq!(subs.iter().find(|r| r[0] == id(SUB)).unwrap()[3], V::U(11));
        assert_eq!(
            dump(m, e, "dump_changes", ACCOUNT),
            [vec![V::U(11), V::U(0), V::U(5), V::U(2), id(SUB)]]
        );
        assert_eq!(
            dump(m, e, "d2_attempts", ACCOUNT),
            [vec![
                id(0xAB),
                digest(0x99),
                id(SUB),
                txt(ROUTE),
                dest(0xD0),
                id(0xA1),
                id(0xA2),
                V::U(1),
                V::T(NOW),
                V::By(vec![
                    0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4
                ]),
                V::U(10),
                V::U(11),
                V::B(true),
            ]]
        );
        // The attempt is its own receipt: inspect() reads it by id.
        let row = m.query(e, RELAY, "attempt_row", &[acct(), a(id(0xAB))]);
        assert_eq!(row[0][4..6], [V::U(10), V::U(11)]);
        assert_eq!(row[0][6], V::B(true));
        // A second claim on the route while this one is active: Busy.
        let again = Claim {
            old: 11,
            attempt: 0xAC,
            ordinals: vec![6],
            st: RETRY,
            ..Claim::new()
        };
        assert_eq!(
            m.txn(e, RELAY, &[again.call()]),
            End::Refused(0, m.code("busy"))
        );
        // Retry recipients by their own query and states.
        let due = m.query(
            e,
            RELAY,
            "due_recipients",
            &[acct(), a(id(SUB)), t(NOW), states(RETRY)],
        );
        assert_eq!(due.len(), 1);
        assert_eq!(due[0][0], V::U(6));
    });
}

#[test]
fn a_claim_s_guards_refuse_and_apply_nothing() {
    with_world(48, |m, _, e, clock| {
        claim_world(m, e);
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s2_attempts",
                vec![
                    a(id(ACCOUNT)),
                    a(id(SUB)),
                    s(ROUTE),
                    a(V::B(false)),
                    arr(&[id(0xAA)]),
                ],
            )],
        ));
        let before = state(m, e, ACCOUNT);
        let c = Claim::new();
        let code = |m: &Mta<'_>, n: &str| m.code(n);
        let cases: Vec<(&str, Claim, End)> = vec![
            (
                "policy",
                Claim {
                    selection: 2,
                    ..c.clone()
                },
                End::Refused(0, code(m, "policy")),
            ),
            (
                "the attempt id taken",
                Claim {
                    attempt: 0xAA,
                    ..c.clone()
                },
                End::Refused(0, code(m, "conflict")),
            ),
            (
                "no owner of the route",
                Claim {
                    route: "nobody",
                    ..c.clone()
                },
                End::Refused(0, code(m, "stale")),
            ),
            (
                "a superseded generation",
                Claim {
                    generation: 2,
                    ..c.clone()
                },
                End::Refused(0, code(m, "stale")),
            ),
            (
                "another boot",
                Claim {
                    boot: 0xB1,
                    ..c.clone()
                },
                End::Refused(0, code(m, "stale")),
            ),
            (
                "the lease expired at the claim's time",
                Claim {
                    at: NOW + 30_000,
                    ..c.clone()
                },
                End::Refused(0, code(m, "stale")),
            ),
            (
                "the claim's time behind the owner's clock",
                Claim {
                    at: NOW - 11,
                    ..c.clone()
                },
                End::Refused(0, code(m, "clock")),
            ),
            (
                "the claim's time ahead of the commit's",
                Claim {
                    at: NOW + 1,
                    ..c.clone()
                },
                End::Refused(0, code(m, "not_due")),
            ),
            (
                "stale",
                Claim {
                    old: 9,
                    ..c.clone()
                },
                End::Refused(0, code(m, "stale")),
            ),
            (
                "the submission on another route",
                Claim {
                    sub: SUB + 1,
                    ordinals: vec![0],
                    ..c.clone()
                },
                End::Refused(0, code(m, "missing")),
            ),
            (
                "completed",
                Claim {
                    sub: SUB + 2,
                    ordinals: vec![0],
                    ..c.clone()
                },
                End::Refused(0, code(m, "not_due")),
            ),
            (
                "not yet sent",
                Claim {
                    sub: SUB + 3,
                    ordinals: vec![0],
                    ..c.clone()
                },
                End::Refused(0, code(m, "not_due")),
            ),
            (
                "a recipient not due",
                Claim {
                    ordinals: vec![0, 5],
                    ..c.clone()
                },
                End::Refused(0, code(m, "integrity")),
            ),
            (
                "a recipient twice",
                Claim {
                    ordinals: vec![0, 0],
                    ..c.clone()
                },
                End::Refused(0, code(m, "integrity")),
            ),
            (
                "a fresh recipient claimed as a retry",
                Claim {
                    st: RETRY,
                    ..c.clone()
                },
                End::Refused(0, code(m, "integrity")),
            ),
        ];
        for (what, claim, want) in cases {
            assert_eq!(m.txn(e, RELAY, &[claim.call()]), want, "{what}");
            assert_eq!(state(m, e, ACCOUNT), before, "{what}");
        }
        // `encoded` not four bytes an ordinal: short, then long.
        for len in [8usize, 24] {
            let mut wrong = c.call();
            wrong.1[15] = a(V::By(vec![0; len]));
            assert_eq!(
                m.txn(e, RELAY, &[wrong]),
                End::Refused(0, code(m, "integrity")),
                "{len}"
            );
            assert_eq!(state(m, e, ACCOUNT), before);
        }
        // The commit's clock past the lease: check_locked_observed's
        // final read.
        clock.advance_ms(30_000);
        assert_eq!(
            m.txn(e, RELAY, &[c.call()]),
            End::Refused(0, code(m, "stale"))
        );
        assert_eq!(state(m, e, ACCOUNT), before);
    });
    // A full page of inactive history cannot block a claim.
    with_world(48, |m, _, e, _| {
        claim_world(m, e);
        let ids: Vec<V> = (0..1024).map(|n| nid(n, 0xAE)).collect();
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s2_attempts",
                vec![
                    a(id(ACCOUNT)),
                    a(id(SUB)),
                    s(ROUTE),
                    a(V::B(false)),
                    arr(&ids),
                ],
            )],
        ));
        assert_eq!(
            ok(m.txn(e, RELAY, &[Claim::new().call()])),
            [vec![V::U(11)]]
        );
        // The claim is the relay's: the frontend's PostgreSQL grants
        // lack submission_attempts' INSERT; it reads the due rows.
        assert!(!holds(m, "frontend", "attempt_claim"));
        assert!(!holds(m, "receive", "due_recipients"));
        assert!(holds(m, "relay", "attempt_claim"));
    });
}

// ---- destroy ----------------------------------------------------------------

fn begin(old: u64) -> (&'static str, Vec<A>) {
    (
        "publish_begin",
        vec![
            a(id(ACCOUNT)),
            u(old),
            a(V::B(true)),
            u(1),
            a(id(VERSION)),
            a(id(DEVICE)),
        ],
    )
}

fn ids(ns: &[u8]) -> A {
    A::Arr(ns.iter().map(|&n| id(n)).collect())
}

/// The fixture's emails with each kind of dependent row: email 1 has
/// receipt recipients, authentication with two DKIM rows and an anchor,
/// and its blob summaries, an interpretation and a search row; email 7
/// shares email 2's blob; email 4's blob is leased and email 6's is a
/// submission's; the usage counts the six blobs.
fn destroy_world(m: &mut Mta<'_>, db: &SDb<'_>, e: &mut Eng<'_>) {
    let acct = || a(id(ACCOUNT));
    ok(m.txn(
        e,
        OWNER,
        &[
            (
                "s2_smtp",
                vec![
                    acct(),
                    a(id(1)),
                    A::Arr(vec![txt("me@example.org"), txt("you@example.org")]),
                ],
            ),
            ("s2_auth", vec![acct(), a(id(1))]),
            ("s2_anchor", vec![acct(), s("<1@example.net>"), a(id(1))]),
            (
                "s2_emails",
                vec![acct(), a(id(2)), a(id(53)), t(250), u(8), ids(&[7])],
            ),
            ("s2_lease", vec![acct(), a(id(4)), a(id(DEVICE))]),
            ("seed_usage", vec![acct(), u(24), u(6), u(0), u(0)]),
        ],
    ));
    submissions(m, e, &[id(0x60)], 0, LATE, None, ROUTE, 0xD0);
    // submissions() transmits blob 1; the submission here holds blob 6.
    ok(m.txn(
        e,
        OWNER,
        &[("s2_retransmit", vec![acct(), a(id(0x60)), a(id(6))])],
    ));
    let part: &[u8] = b"parts";
    let tk = upload(db, part);
    let up = [Upload {
        add: tk.add(),
        trigrams: None,
    }];
    ok(m.txn_op(
        e,
        OWNER,
        [0; 16],
        &[(
            "s2_derived",
            vec![acct(), a(id(1)), a(V::Blob(td_db::checksum::sha256(part)))],
        )],
        &up,
    ));
    drop(tk);
    let text: &[u8] = b"hello searchable";
    let set = trigrams(text);
    let fields: &[u8] = b"fields";
    let ft = upload(db, fields);
    let tt = upload(db, text);
    let up = [
        Upload {
            add: ft.add(),
            trigrams: None,
        },
        Upload {
            add: tt.add(),
            trigrams: Some(&set),
        },
    ];
    ok(m.txn_op(
        e,
        OWNER,
        [0; 16],
        &[(
            "s2_search",
            vec![
                acct(),
                a(id(1)),
                u(SEARCH_VERSION),
                u(4),
                a(digest(BODY_DIGEST)),
                a(V::Blob(td_db::checksum::sha256(fields))),
                a(V::Blob(td_db::checksum::sha256(text))),
                a(V::B(false)),
            ],
        )],
        &up,
    ));
}

/// The destroy publication of `emails` (all found), as td-mta builds it
/// from its snapshot: publish_begin, email_destroy 16 a call,
/// mailboxes_touch, threads_settle, blobs_retire 16 a call.
fn destroy_calls(
    old: u64,
    emails: &[u8],
    mailboxes: &[u8],
    threads: &[u8],
    blobs: &[u8],
) -> Vec<(&'static str, Vec<A>)> {
    let next = old + 1;
    let acct = || a(id(ACCOUNT));
    let mut calls = vec![begin(old)];
    for (i, chunk) in emails.chunks(16).enumerate() {
        calls.push((
            "email_destroy",
            vec![acct(), u(next), u(16 * i as u64), ids(chunk)],
        ));
    }
    let mut first = emails.len() as u64;
    if !mailboxes.is_empty() {
        calls.push((
            "mailboxes_touch",
            vec![acct(), u(next), u(first), ids(mailboxes)],
        ));
        first += mailboxes.len() as u64;
    }
    calls.push((
        "threads_settle",
        vec![acct(), u(next), u(first), ids(threads)],
    ));
    for chunk in blobs.chunks(16) {
        calls.push(("blobs_retire", vec![acct(), u(next), ids(chunk)]));
    }
    calls
}

#[test]
fn a_destroy_deletes_what_postgres_deletes() {
    with_world(48, |m, db, e, _| {
        destroy_world(m, db, e);
        let acct = || a(id(ACCOUNT));
        // The snapshot: the rows apply_ids reads.
        let rows = m.query(
            e,
            FRONTEND,
            "destroy_rows",
            &[acct(), ids(&[1, 2, 4, 5, 6, 0x7F])],
        );
        assert_eq!(
            rows.iter().map(|r| r[0].clone()).collect::<Vec<_>>(),
            [id(1), id(2), id(4), id(5), id(6)]
        );
        assert_eq!(rows[0][6], V::N);
        let kw = m.query(e, FRONTEND, "email_keywords", &[acct(), ids(&[1, 5, 6])]);
        assert_eq!(kw.len(), 3);
        let anchors = m.query(e, FRONTEND, "email_anchors", &[acct(), ids(&[1, 2])]);
        assert_eq!(anchors, [vec![id(1), V::U(5)]]);
        let members = m.query(e, FRONTEND, "thread_members", &[acct(), ids(&[50, 51, 52])]);
        assert_eq!(
            members
                .iter()
                .map(|r| (r[0].clone(), r[2].clone()))
                .collect::<Vec<_>>(),
            [
                (id(50), id(1)),
                (id(50), id(2)),
                (id(51), id(3)),
                (id(51), id(4)),
                (id(52), id(5)),
                (id(52), id(6)),
            ]
        );
        let before = state(m, e, ACCOUNT);
        let calls = destroy_calls(
            10,
            &[1, 2, 4, 5, 6],
            &[INBOX, ARCHIVE, DRAFTS],
            &[50, 51, 52],
            &[1, 2, 4, 5, 6],
        );
        assert_eq!(ok(m.txn(e, FRONTEND, &calls)), [vec![V::U(11)]]);
        let after = state(m, e, ACCOUNT);
        // The model: PostgreSQL's deletes and their cascades.
        let gone = [id(1), id(2), id(4), id(5), id(6)];
        let keep = |rows: &Vec<Vec<V>>, col: usize| -> Vec<Vec<V>> {
            rows.iter()
                .filter(|r| !gone.contains(&r[col]))
                .cloned()
                .collect()
        };
        let at = |name: &str| DUMPS.iter().position(|d| *d == name).unwrap();
        assert_eq!(after[at("d2_account")], [vec![V::U(11), V::U(0)]]);
        assert_eq!(after[at("d2_emails")], keep(&before[at("d2_emails")], 0));
        assert_eq!(
            after[at("dump_memberships")],
            keep(&before[at("dump_memberships")], 0)
        );
        assert_eq!(
            after[at("dump_keywords")],
            keep(&before[at("dump_keywords")], 0)
        );
        assert!(after[at("d2_anchors")].is_empty());
        assert!(after[at("d2_smtp")].is_empty());
        assert!(after[at("d2_auth")].is_empty());
        assert!(after[at("d2_dkim")].is_empty());
        // Blobs 1 and 5 retired, their derived rows by cascade; 2 (email
        // 7's), 4 (leased) and 6 (a submission's) kept; ids reserved.
        let blobs: Vec<V> = after[at("d2_blobs")].iter().map(|r| r[0].clone()).collect();
        assert_eq!(blobs, [id(2), id(3), id(4), id(6)]);
        assert_eq!(after[at("d2_blob_ids")], before[at("d2_blob_ids")]);
        assert!(after[at("d2_summaries")].is_empty());
        assert!(after[at("d2_fields")].is_empty());
        assert!(after[at("d2_interpretations")].is_empty());
        assert!(after[at("d2_search")].is_empty());
        assert_eq!(
            after[at("d2_usage")],
            [vec![V::U(16), V::U(4), V::U(0), V::U(0), V::U(0)]]
        );
        // Threads: 50 and 52 lose every email, 51 keeps email 3; 53 is
        // email 7's.
        assert_eq!(
            after[at("d2_threads")],
            [vec![id(51), V::U(11)], vec![id(53), V::U(8)]]
        );
        let changes: Vec<Vec<V>> = [
            (0, 3, 3, 1),
            (1, 3, 3, 2),
            (2, 3, 3, 4),
            (3, 3, 3, 5),
            (4, 3, 3, 6),
            (5, 1, 2, INBOX),
            (6, 1, 2, ARCHIVE),
            (7, 1, 2, DRAFTS),
            (8, 2, 3, 50),
            (9, 2, 2, 51),
            (10, 2, 3, 52),
        ]
        .iter()
        .map(|&(op, kind, action, object)| {
            vec![V::U(11), V::U(op), V::U(kind), V::U(action), id(object)]
        })
        .collect();
        assert_eq!(after[at("dump_changes")], changes);
        let mailboxes = &after[at("d2_mailboxes")];
        for r in mailboxes {
            let touched = [id(INBOX), id(ARCHIVE), id(DRAFTS)].contains(&r[0]);
            assert_eq!(r[6], V::U(if touched { 11 } else { 1 }));
        }
        // The submission and lease untouched.
        assert_eq!(after[at("d2_submissions")], before[at("d2_submissions")]);
        assert_eq!(after[at("d2_leases")], before[at("d2_leases")]);
    });
}

#[test]
fn a_destroy_s_bounds_and_guards_refuse_and_apply_nothing() {
    with_world(48, |m, db, e, _| {
        destroy_world(m, db, e);
        let acct = || a(id(ACCOUNT));
        // Email 3 past email_destroy's bounds: 17 keywords, then 17
        // receipt recipients.
        let words: Vec<V> = (0..16).map(|n| txt(&format!("k{n:02}"))).collect();
        ok(m.txn(
            e,
            OWNER,
            &[("s2_keywords", vec![acct(), a(id(3)), A::Arr(words)])],
        ));
        let before = state(m, e, ACCOUNT);
        let code = |m: &Mta<'_>, n: &str| m.code(n);
        let narrow = destroy_calls(10, &[3], &[INBOX, ARCHIVE], &[51], &[3]);
        // The leftover keyword's foreign key, checked at commit.
        assert_eq!(m.txn(e, FRONTEND, &narrow), End::Refused(1, 0));
        assert_eq!(state(m, e, ACCOUNT), before);
        let mut cases: Vec<(&str, Calls, End)> = vec![
            (
                "without publish_begin",
                destroy_calls(10, &[1], &[INBOX], &[50], &[1])[1..].to_vec(),
                End::Refused(0, code(m, "stale")),
            ),
            (
                "a gap in the change ordinals",
                vec![
                    begin(10),
                    ("email_destroy", vec![acct(), u(11), u(3), ids(&[1])]),
                ],
                End::Refused(1, code(m, "integrity")),
            ),
            (
                "an email not found",
                vec![
                    begin(10),
                    ("email_destroy", vec![acct(), u(11), u(0), ids(&[0x7F])]),
                ],
                End::Refused(1, code(m, "integrity")),
            ),
            (
                "a thread not found",
                vec![
                    begin(10),
                    ("threads_settle", vec![acct(), u(11), u(0), ids(&[0x5F])]),
                ],
                End::Refused(1, code(m, "integrity")),
            ),
            (
                "the threads' ordinals past a gap",
                vec![
                    begin(10),
                    ("threads_settle", vec![acct(), u(11), u(2), ids(&[50])]),
                ],
                End::Refused(1, code(m, "integrity")),
            ),
        ];
        // Usage below a blob's length: release's guard.
        cases.push((
            "usage below the released length",
            {
                let mut c = vec![("seed_usage_set", vec![acct(), u(3)])];
                c.extend(destroy_calls(10, &[5], &[DRAFTS], &[52], &[5]));
                c
            },
            End::Refused(5, code(m, "integrity")),
        ));
        for (what, calls, want) in cases {
            let role = if calls[0].0 == "seed_usage_set" {
                OWNER
            } else {
                FRONTEND
            };
            assert_eq!(m.txn(e, role, &calls), want, "{what}");
            assert_eq!(state(m, e, ACCOUNT), before, "{what}");
        }
        // email_destroy_wide holds email 3's 17 keywords.
        let mut wide = vec![
            begin(10),
            ("email_destroy_wide", vec![acct(), u(11), u(0), a(id(3))]),
        ];
        wide.extend(destroy_calls(10, &[], &[INBOX, ARCHIVE], &[51], &[3])[1..].to_vec());
        if let Some(c) = wide.iter_mut().find(|c| c.0 == "mailboxes_touch") {
            c.1[2] = u(1);
        }
        if let Some(c) = wide.iter_mut().find(|c| c.0 == "threads_settle") {
            c.1[2] = u(3);
        }
        assert_eq!(ok(m.txn(e, FRONTEND, &wide)), [vec![V::U(11)]]);
        assert!(dump(m, e, "dump_keywords", ACCOUNT)
            .iter()
            .all(|r| r[0] != id(3)));
        // Thread 51 keeps email 4.
        assert!(dump(m, e, "d2_threads", ACCOUNT).contains(&vec![id(51), V::U(11)]));
    });
}

/// td-mta's largest destroy, 256 emails, is one Txn whatever their
/// bodies hold (gap 12, closed): a retired body is one blob change, and
/// its cascades unlink its search row's fields and text and its
/// interpretation's part table, so 256 fully derived bodies are 1,024,
/// a Txn's most. 257 bare bodies commit, so every other bound holds a
/// destroy one email past td-mta's; 257 fully derived are 1,028 and
/// Budget at the last blobs_retire call, call 36.
#[test]
fn td_mta_s_largest_destroy_is_one_txn() {
    // (search row, interpretation, emails, whether they commit)
    for (search, interpreted, n, fits) in [
        (false, false, 256u16, true),
        (true, false, 256, true),
        (true, true, 256, true),
        (false, false, 257, true),
        (true, true, 257, false),
    ] {
        with_world(64, |m, db, e, _| {
            destroy_past(m, db, e, n, search, interpreted, fits);
        });
    }
}

/// Seed `n` emails of their own blobs, derived as asked, and destroy
/// them all in one Txn: committed when `fits`, else Budget at the last
/// call.
fn destroy_past(
    m: &mut Mta<'_>,
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    n: u16,
    search: bool,
    interpreted: bool,
    fits: bool,
) {
    let acct = || a(id(ACCOUNT));
    let rows: Vec<(u8, V, u8, i64, u8, u64)> = (0..n)
        .map(|i| (ACCOUNT, nid(i, 0xD5), 99, 7000, INBOX, 5))
        .collect();
    super::statements::seed_emails(m, db, e, &rows);
    let ems: Vec<V> = (0..n).map(|i| nid(i, 0xD5)).collect();
    let (part, fields, text): (&[u8], &[u8], &[u8]) = (b"parts", b"fields", b"hello text");
    let set = trigrams(text);
    for chunk in ems.chunks(8) {
        let pt = upload(db, part);
        let ft = upload(db, fields);
        let tt = upload(db, text);
        let up = [
            Upload {
                add: pt.add(),
                trigrams: None,
            },
            Upload {
                add: ft.add(),
                trigrams: None,
            },
            Upload {
                add: tt.add(),
                trigrams: Some(&set),
            },
        ];
        let mut calls = vec![];
        for b in chunk {
            if interpreted {
                calls.push((
                    "s2_derived",
                    vec![
                        acct(),
                        a(b.clone()),
                        a(V::Blob(td_db::checksum::sha256(part))),
                    ],
                ));
            }
            if search {
                calls.push((
                    "s2_search",
                    vec![
                        acct(),
                        a(b.clone()),
                        u(SEARCH_VERSION),
                        u(4),
                        a(digest(BODY_DIGEST)),
                        a(V::Blob(td_db::checksum::sha256(fields))),
                        a(V::Blob(td_db::checksum::sha256(text))),
                        a(V::B(false)),
                    ],
                ));
            }
        }
        if !calls.is_empty() {
            ok(m.txn_op(e, OWNER, [0; 16], &calls, &up));
        }
    }
    ok(m.txn(
        e,
        OWNER,
        &[(
            "seed_usage",
            vec![
                acct(),
                u(24 + 4 * u64::from(n)),
                u(6 + u64::from(n)),
                u(0),
                u(0),
            ],
        )],
    ));
    let next = 11;
    let mut calls = vec![begin(10)];
    for (i, chunk) in ems.chunks(16).enumerate() {
        calls.push((
            "email_destroy",
            vec![acct(), u(next), u(16 * i as u64), arr(chunk)],
        ));
    }
    calls.push((
        "mailboxes_touch",
        vec![acct(), u(next), u(u64::from(n)), ids(&[INBOX])],
    ));
    calls.push((
        "threads_settle",
        vec![acct(), u(next), u(u64::from(n) + 1), ids(&[99])],
    ));
    for chunk in ems.chunks(16) {
        calls.push(("blobs_retire", vec![acct(), u(next), arr(chunk)]));
    }
    let end = m.txn(e, FRONTEND, &calls);
    let at = format!("{n} search {search} interpreted {interpreted}");
    if fits {
        assert_eq!(ok(end), [vec![V::U(11)]], "{at}");
        assert!(dump(m, e, "d2_search", ACCOUNT).is_empty(), "{at}");
        assert!(dump(m, e, "d2_interpretations", ACCOUNT).is_empty(), "{at}");
    } else {
        let last = calls.len() - 1;
        match end {
            End::Other(o) => assert_eq!(o, format!("Aborted(Budget {{ call: {last} }})"), "{at}"),
            o => panic!("{at}: {o:?}"),
        }
    }
}

// ---- the destroy fit (fit.rs DestroyBatch) ------------------------------

/// A destroy td-mta planned from one snapshot: the Txn, and the counts
/// its fit holds to one Txn (else it refuses the destroy Capacity).
struct DestroyPlan {
    calls: Calls,
    fit: crate::fit::DestroyBatch,
}

/// td-mta's port of apply_ids's plan over one snapshot: destroy_rows,
/// email_memberships, email_keywords and email_anchors read; then
/// publish_begin, email_destroy 16 narrow emails a call and
/// email_destroy_wide a wide one, the change ordinals in call order,
/// mailboxes_touch, threads_settle 64 a call, blobs_retire 16 a call
/// and flag_receipt_add.
fn plan_destroy(m: &mut Mta<'_>, e: &Eng<'_>, emails: &[V]) -> DestroyPlan {
    use crate::fit::{
        destroys_wide, DestroyBatch, RETIRE_CALL_BLOBS, SETTLE_CALL_THREADS, TOUCH_CALL_MAILBOXES,
    };
    let acct = || a(id(ACCOUNT));
    let old = m.query(e, FRONTEND, "account_state", &[acct()])[0][0].u();
    let next = old + 1;
    let found: BTreeMap<V, Vec<V>> = m
        .all(e, FRONTEND, "destroy_rows", &[acct(), arr(emails)])
        .into_iter()
        .map(|r| (r[0].clone(), r))
        .collect();
    assert_eq!(found.len(), emails.len(), "every email found");
    let mut members: BTreeMap<V, Vec<V>> = BTreeMap::new();
    let mut words: BTreeMap<V, u64> = BTreeMap::new();
    for chunk in emails.chunks(15) {
        for r in m.all(e, FRONTEND, "email_memberships", &[acct(), arr(chunk)]) {
            members.entry(r[0].clone()).or_default().push(r[1].clone());
        }
    }
    for chunk in emails.chunks(3) {
        for r in m.all(e, FRONTEND, "email_keywords", &[acct(), arr(chunk)]) {
            *words.entry(r[0].clone()).or_default() += 1;
        }
    }
    let anchors = m.all(e, FRONTEND, "email_anchors", &[acct(), arr(emails)]);
    let mut fit = DestroyBatch {
        emails: emails.len() as u64,
        anchors: anchors.len() as u64,
        ..Default::default()
    };
    let (mut narrow, mut wide) = (vec![], vec![]);
    let mut pairs: BTreeSet<(V, V)> = BTreeSet::new();
    let mut mailboxes: BTreeSet<V> = BTreeSet::new();
    let (mut threads, mut blobs): (Vec<V>, Vec<V>) = (vec![], vec![]);
    for x in emails {
        let row = &found[x];
        let (blob, thread) = (row[2].clone(), row[4].clone());
        let recipients = if row[6] == V::N { 0 } else { row[6].u() };
        let boxes = members.get(x).cloned().unwrap_or_default();
        let keywords = words.get(x).copied().unwrap_or(0);
        if destroys_wide(boxes.len() as u64, keywords, recipients) {
            wide.push(x.clone());
        } else {
            narrow.push(x.clone());
        }
        fit.memberships += boxes.len() as u64;
        fit.keywords += keywords;
        fit.recipients += recipients;
        for b in boxes {
            pairs.insert((b.clone(), thread.clone()));
            mailboxes.insert(b);
        }
        if !threads.contains(&thread) {
            threads.push(thread);
        }
        if !blobs.contains(&blob) {
            blobs.push(blob);
        }
    }
    fit.wide = wide.len() as u64;
    fit.mailbox_threads = pairs.len() as u64;
    fit.mailboxes = mailboxes.len() as u64;
    fit.threads = threads.len() as u64;
    fit.blobs = blobs.len() as u64;
    let mut calls = vec![begin(old)];
    let mut first = 0u64;
    for chunk in narrow.chunks(crate::fit::DESTROY_CALL_EMAILS as usize) {
        calls.push(("email_destroy", vec![acct(), u(next), u(first), arr(chunk)]));
        first += chunk.len() as u64;
    }
    for x in &wide {
        calls.push((
            "email_destroy_wide",
            vec![acct(), u(next), u(first), a(x.clone())],
        ));
        first += 1;
    }
    let mailboxes: Vec<V> = mailboxes.into_iter().collect();
    for chunk in mailboxes.chunks(TOUCH_CALL_MAILBOXES as usize) {
        calls.push((
            "mailboxes_touch",
            vec![acct(), u(next), u(first), arr(chunk)],
        ));
        first += chunk.len() as u64;
    }
    for chunk in threads.chunks(SETTLE_CALL_THREADS as usize) {
        calls.push((
            "threads_settle",
            vec![acct(), u(next), u(first), arr(chunk)],
        ));
        first += chunk.len() as u64;
    }
    for chunk in blobs.chunks(RETIRE_CALL_BLOBS as usize) {
        calls.push(("blobs_retire", vec![acct(), u(next), arr(chunk)]));
    }
    calls.push((
        "flag_receipt_add",
        vec![
            acct(),
            u(next),
            a(id(0xD0)),
            a(bytes(0xD1, 32)),
            u(old),
            a(V::By(vec![1; emails.len()])),
        ],
    ));
    assert_eq!(fit.calls(), Some(calls.len() as u64), "the fit's calls");
    DestroyPlan { calls, fit }
}

/// `n` emails of their own threads and blobs, filed as `boxes` says
/// (a mailbox and the indexes of its emails), and, when `derived`, each
/// with an authentication row and four DKIM rows and its blob with all
/// seven derived rows: what a destroy's delete cascades to at most. The
/// usage counts the blobs.
fn seed_destroy(
    m: &mut Mta<'_>,
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    n: u16,
    boxes: &[(V, std::ops::Range<u16>)],
    derived: bool,
) -> Vec<V> {
    let acct = || a(id(ACCOUNT));
    let emails: Vec<V> = (0..n).map(|i| nid(i, 0xD7)).collect();
    let body: &[u8] = b"body";
    let blob = V::Blob(td_db::checksum::sha256(body));
    for (c, chunk) in emails.chunks(64).enumerate() {
        let tk = upload(db, body);
        let up = [Upload {
            add: tk.add(),
            trigrams: None,
        }];
        let calls: Calls = chunk
            .iter()
            .enumerate()
            .map(|(i, x)| {
                let thread = nid((64 * c + i) as u16, 0x7C);
                let args = vec![acct(), a(x.clone()), a(thread), a(blob.clone())];
                ("d_email", args)
            })
            .collect();
        ok(m.txn_op(e, OWNER, [0; 16], &calls, &up));
    }
    for (mailbox, range) in boxes {
        let filed: Vec<V> = range
            .clone()
            .map(|i| emails[usize::from(i)].clone())
            .collect();
        for chunk in filed.chunks(256) {
            let args = vec![acct(), a(mailbox.clone()), u(5), arr(chunk)];
            ok(m.txn(e, OWNER, &[("s2_members", args)]));
        }
    }
    if derived {
        let (part, fields, text): (&[u8], &[u8], &[u8]) = (b"parts", b"fields", b"hello text");
        let set = trigrams(text);
        for chunk in emails.chunks(8) {
            let pt = upload(db, part);
            let ft = upload(db, fields);
            let tt = upload(db, text);
            let up = [
                Upload {
                    add: pt.add(),
                    trigrams: None,
                },
                Upload {
                    add: ft.add(),
                    trigrams: None,
                },
                Upload {
                    add: tt.add(),
                    trigrams: Some(&set),
                },
            ];
            let mut calls: Calls = vec![];
            for x in chunk {
                calls.push(("d_auth", vec![acct(), a(x.clone())]));
                calls.push((
                    "s2_derived",
                    vec![
                        acct(),
                        a(x.clone()),
                        a(V::Blob(td_db::checksum::sha256(part))),
                    ],
                ));
                calls.push((
                    "s2_search",
                    vec![
                        acct(),
                        a(x.clone()),
                        u(SEARCH_VERSION),
                        u(4),
                        a(digest(BODY_DIGEST)),
                        a(V::Blob(td_db::checksum::sha256(fields))),
                        a(V::Blob(td_db::checksum::sha256(text))),
                        a(V::B(false)),
                    ],
                ));
            }
            ok(m.txn_op(e, OWNER, [0; 16], &calls, &up));
        }
    }
    let blobs = 6 + u64::from(n);
    ok(m.txn(
        e,
        OWNER,
        &[(
            "seed_usage",
            vec![acct(), u(4 * blobs), u(blobs), u(0), u(0)],
        )],
    ));
    emails
}

/// 64 flag receipts past their 60 s, which flag_receipt_add deletes
/// before its insert: the reserve fit.rs RECEIPT_ROWS holds.
fn seed_expired_receipts(m: &mut Mta<'_>, e: &mut Eng<'_>) {
    let ops: Vec<V> = (0..64u16).map(|n| nid(n, 0xEE)).collect();
    ok(m.txn(
        e,
        OWNER,
        &[(
            "seed_flag_receipts",
            vec![a(id(ACCOUNT)), t(NOW - 60_001), A::Arr(ops)],
        )],
    ));
}

#[test]
fn a_destroy_detects_an_oversized_import_before_deletion() {
    with_world(48, |m, db, e, _| {
        destroy_world(m, db, e);
        let words: Vec<V> = (0..1026).map(|n| txt(&format!("k{n:04}"))).collect();
        for chunk in words.chunks(300) {
            ok(m.txn(
                e,
                OWNER,
                &[("s2_keywords", vec![a(id(ACCOUNT)), a(id(2)), arr(chunk)])],
            ));
        }
        let rows = m.all(e, FRONTEND, "email_keywords", &[a(id(ACCOUNT)), ids(&[2])]);
        assert_eq!(rows.len(), 1025);
        let p = plan_destroy(m, e, &[id(2)]);
        let before = state(m, e, ACCOUNT);
        assert_eq!(m.txn(e, FRONTEND, &p.calls), End::Refused(1, 0));
        assert_eq!(state(m, e, ACCOUNT), before);
    });
}

#[test]
fn a_destroy_counts_and_removes_all_keywords_after_both_flags() {
    with_world(48, |m, db, e, _| {
        destroy_world(m, db, e);
        let acct = || a(id(ACCOUNT));
        let words: Vec<V> = (0..1022).map(|n| txt(&format!("k{n:04}"))).collect();
        for chunk in words.chunks(300) {
            ok(m.txn(
                e,
                OWNER,
                &[("s2_keywords", vec![acct(), a(id(2)), arr(chunk)])],
            ));
        }
        ok(m.txn(
            e,
            FRONTEND,
            &[
                begin(10),
                ("keywords_add", vec![acct(), u(11), s("$seen"), ids(&[2])]),
                (
                    "keywords_add",
                    vec![acct(), u(11), s("$flagged"), ids(&[2])],
                ),
            ],
        ));
        let p = plan_destroy(m, e, &[id(2)]);
        assert_eq!(p.fit.keywords, 1024);
        assert!(p.fit.fits());
        ok(m.txn(e, FRONTEND, &p.calls));
        assert!(dump(m, e, "d2_emails", ACCOUNT)
            .iter()
            .all(|row| row[0] != id(2)));
        super::counters::assert_counted(m, e, &id(ACCOUNT), "destroyed");
    });
}

/// A destroy that reaches every reserve the fit holds is 8,192 rows by
/// the fit, and as many by td-db, and commits: 256 emails of their own
/// threads and blobs, each with its authentication's five rows and its
/// blob's seven derived rows (1,024 blob changes, a Txn's most), one
/// of them wide by its 978 keywords, holding 633 memberships over four
/// mailboxes, 64 receipts expired. One keyword more is 8,193 by the
/// fit, refused; sent anyway, td-db ends it Budget, nothing applied.
#[test]
fn the_largest_fitting_destroy_commits() {
    with_world(64, |m, db, e, _| {
        let acct = || a(id(ACCOUNT));
        let boxes = [
            (id(INBOX), 0..256),
            (id(ARCHIVE), 0..256),
            (id(DRAFTS), 0..120),
            (id(EMPTY), 0..1),
        ];
        let emails = seed_destroy(m, db, e, 256, &boxes, true);
        let words: Vec<V> = (0..978).map(|n| txt(&format!("w{n:03}"))).collect();
        for chunk in words.chunks(300) {
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "s2_keywords",
                    vec![acct(), a(emails[0].clone()), arr(chunk)],
                )],
            ));
        }
        ok(m.txn(
            e,
            OWNER,
            &[(
                "s2_keywords",
                vec![acct(), a(emails[1].clone()), A::Arr(vec![txt("$flagged")])],
            )],
        ));
        seed_expired_receipts(m, e);
        super::counters::assert_counted(m, e, &id(ACCOUNT), "seeded");
        let fit = crate::fit::DestroyBatch {
            emails: 256,
            wide: 1,
            memberships: 633,
            mailbox_threads: 633,
            keywords: 979,
            mailboxes: 4,
            threads: 256,
            blobs: 256,
            ..Default::default()
        };
        let p = plan_destroy(m, e, &emails);
        assert_eq!(p.fit, fit);
        assert_eq!(
            (p.fit.rows(), p.fit.calls(), p.fit.blob_changes()),
            (Some(8_193), Some(40), Some(1_024))
        );
        assert!(!p.fit.fits(), "one row past");
        let before = state(m, e, ACCOUNT);
        let counted = super::counters::stored(m, e, &id(ACCOUNT));
        let end = m.txn(e, FRONTEND, &p.calls);
        assert!(
            matches!(&end, End::Other(o) if o.starts_with("Aborted(Budget {")),
            "{end:?}"
        );
        assert_eq!(state(m, e, ACCOUNT), before);
        assert_eq!(super::counters::stored(m, e, &id(ACCOUNT)), counted);

        // Without email 1's keyword: 8,192 rows, and it commits.
        let old = m.query(e, FRONTEND, "account_state", &[acct()])[0][0].u();
        ok(m.txn(
            e,
            FRONTEND,
            &[
                begin(old),
                (
                    "keywords_remove",
                    vec![acct(), u(old + 1), s("$flagged"), arr(&emails[1..2])],
                ),
            ],
        ));
        let p = plan_destroy(m, e, &emails);
        assert_eq!(p.fit.rows(), Some(8_192));
        assert!(p.fit.fits());
        assert_eq!(ok(m.txn(e, FRONTEND, &p.calls)), [vec![V::U(old + 2)]]);
        let left: Vec<V> = dump(m, e, "d2_emails", ACCOUNT)
            .into_iter()
            .map(|r| r[0].clone())
            .collect();
        assert_eq!(left, [1, 2, 3, 4, 5, 6].map(id));
        assert!(dump(m, e, "d2_dkim", ACCOUNT).is_empty());
        assert!(dump(m, e, "d2_fields", ACCOUNT).is_empty());
        assert!(dump(m, e, "d2_search", ACCOUNT).is_empty());
        assert_eq!(m.query(e, OWNER, "dump_flag_receipts", &[acct()]).len(), 1);
        super::counters::assert_counted(m, e, &id(ACCOUNT), "destroyed");
    });
}

/// The counters review's example: 256 emails of their own threads, each
/// in seven mailboxes, with nothing else, are 11,856 rows by the fit,
/// which reserves their cascades and expired receipts, and refuses
/// them; sent anyway, their 8,720 rows end Budget, nothing applied. 176
/// of them fit (8,176 rows) and commit.
#[test]
fn a_destroy_of_emails_in_seven_mailboxes_is_refused() {
    with_world(64, |m, db, e, _| {
        let acct = || a(id(ACCOUNT));
        let extra: Vec<V> = (0..3).map(|n| nid(n, 0xB7)).collect();
        let made: Calls = extra
            .iter()
            .map(|b| {
                let args = vec![acct(), a(b.clone()), s("Label"), null(), null(), u(1)];
                ("seed_mailbox", args)
            })
            .collect();
        ok(m.txn(e, OWNER, &made));
        let mut seven: Vec<V> = [INBOX, ARCHIVE, DRAFTS, EMPTY].map(id).to_vec();
        seven.extend(extra);
        let boxes: Vec<(V, std::ops::Range<u16>)> =
            seven.iter().map(|b| (b.clone(), 0..256)).collect();
        let emails = seed_destroy(m, db, e, 256, &boxes, false);
        let p = plan_destroy(m, e, &emails);
        assert_eq!((p.fit.memberships, p.fit.mailbox_threads), (1_792, 1_792));
        assert_eq!(p.fit.rows(), Some(11_856));
        assert!(!p.fit.fits());
        let before = state(m, e, ACCOUNT);
        let end = m.txn(e, FRONTEND, &p.calls);
        assert!(
            matches!(&end, End::Other(o) if o.starts_with("Aborted(Budget {")),
            "{end:?}"
        );
        assert_eq!(state(m, e, ACCOUNT), before);
        let p = plan_destroy(m, e, &emails[..177]);
        assert_eq!(p.fit.rows(), Some(8_222));
        assert!(!p.fit.fits());
        let p = plan_destroy(m, e, &emails[..176]);
        assert_eq!(p.fit.rows(), Some(8_176));
        assert!(p.fit.fits());
        ok(m.txn(e, FRONTEND, &p.calls));
        assert_eq!(dump(m, e, "d2_emails", ACCOUNT).len(), 6 + 80);
        super::counters::assert_counted(m, e, &id(ACCOUNT), "176 destroyed");
    });
}

/// The fit's sizes are the statements': each call's most by the fit is
/// its planner's row-write bound (threads_settle's planner counting
/// both of a thread's branches, of which one runs); its blob changes
/// blobs_retire's; and how large a destroy of emails in one or two
/// mailboxes fits.
#[test]
fn destroy_fit_sizes_are_the_planner_s() {
    use crate::fit::{
        destroys_wide, DestroyBatch, BLOB_CHANGES, DESTROY_CALL_EMAILS, DESTROY_KEYWORDS,
        DESTROY_MEMBERSHIPS, DESTROY_RECIPIENTS, RECEIPT_ROWS, RETIRE_CALL_BLOBS,
        SETTLE_CALL_THREADS, TOUCH_CALL_MAILBOXES, TXN_BLOB_CHANGES, TXN_CALLS, TXN_ROW_WRITES,
    };
    assert_eq!(TXN_BLOB_CHANGES, td_db::blob::MAX_BLOB_CHANGES as u64);
    let src = source();
    let sch = schema(&src);
    let p = plans(&sch);
    let bound = |name: &str| p.statement(sch.statement(name).unwrap()).unwrap().bounds;
    // A batch's rows beside publish_begin's and the receipt's reserve.
    let own = |b: DestroyBatch| b.rows().unwrap() - 1 - RECEIPT_ROWS;
    assert_eq!(own(DestroyBatch::default()), 0);
    assert_eq!(bound("publish_begin").row_writes, 1);
    assert_eq!(bound("flag_receipt_add").row_writes, RECEIPT_ROWS);
    // email_destroy: 16 emails at its bounds, a pair a membership.
    let n = DESTROY_CALL_EMAILS;
    let narrow = DestroyBatch {
        emails: n,
        memberships: n * DESTROY_MEMBERSHIPS,
        mailbox_threads: n * DESTROY_MEMBERSHIPS,
        keywords: n * DESTROY_KEYWORDS,
        anchors: n,
        recipients: n * DESTROY_RECIPIENTS,
        ..Default::default()
    };
    assert_eq!(own(narrow), bound("email_destroy").row_writes);
    // email_destroy_wide: td-mta's own bounds.
    let wide = DestroyBatch {
        emails: 1,
        wide: 1,
        memberships: 256,
        mailbox_threads: 256,
        keywords: 1_024,
        anchors: 1,
        recipients: 1_000,
        ..Default::default()
    };
    assert_eq!(own(wide), bound("email_destroy_wide").row_writes);
    let touch = DestroyBatch {
        mailboxes: TOUCH_CALL_MAILBOXES,
        ..Default::default()
    };
    assert_eq!(own(touch), bound("mailboxes_touch").row_writes);
    let settle = DestroyBatch {
        threads: SETTLE_CALL_THREADS,
        ..Default::default()
    };
    assert_eq!(2 * own(settle), bound("threads_settle").row_writes);
    let retire = DestroyBatch {
        blobs: RETIRE_CALL_BLOBS,
        ..Default::default()
    };
    assert_eq!(own(retire), bound("blobs_retire").row_writes);
    assert_eq!(
        retire.blob_changes(),
        Some(bound("blobs_retire").blob_changes)
    );
    assert_eq!(BLOB_CHANGES * 256, TXN_BLOB_CHANGES);
    // Calls never bind: 256 wide emails in 256 threads, mailboxes and
    // blobs are 279.
    let widest = DestroyBatch {
        emails: 256,
        wide: 256,
        mailboxes: 256,
        threads: 256,
        blobs: 256,
        ..Default::default()
    };
    assert_eq!(widest.calls(), Some(279));
    assert!(widest.calls().unwrap() <= TXN_CALLS);
    // `n` emails of their own threads and blobs, each in `k` of `k`
    // mailboxes and with `x` keyword, anchor or recipient rows.
    let filed = |n: u64, k: u64, x: u64| DestroyBatch {
        emails: n,
        memberships: n * k,
        mailbox_threads: n * k,
        keywords: n * x,
        mailboxes: k,
        threads: n,
        blobs: n,
        ..Default::default()
    };
    // One mailbox fits nine extra rows per email, two fit five.
    assert_eq!(filed(256, 1, 9).rows(), Some(8_004));
    assert!(filed(256, 1, 9).fits() && !filed(256, 1, 10).fits());
    assert_eq!(filed(256, 2, 5).rows(), Some(8_006));
    assert!(filed(256, 2, 5).fits() && !filed(256, 2, 6).fits());
    assert_eq!(filed(238, 2, 8).rows(), Some(8_162));
    assert!(filed(238, 2, 8).fits() && !filed(239, 2, 8).fits());
    // Eight emails in 256 mailboxes fit if they share a thread.
    let eight = |threads: u64| DestroyBatch {
        emails: 8,
        wide: 8,
        memberships: 8 * 256,
        mailbox_threads: threads * 256,
        mailboxes: 256,
        threads,
        blobs: 8,
        ..Default::default()
    };
    assert_eq!(
        (eight(8).rows(), eight(1).rows()),
        (Some(8_914), Some(7_108))
    );
    assert!(!eight(8).fits() && eight(1).fits());
    // Nothing overflows, and more wide emails than emails is no fit.
    let huge = DestroyBatch {
        memberships: u64::MAX,
        ..Default::default()
    };
    assert_eq!(huge.rows(), None);
    assert!(!huge.fits());
    let odd = DestroyBatch {
        wide: 1,
        ..Default::default()
    };
    assert_eq!(odd.calls(), None);
    assert!(!odd.fits());
    assert!(DestroyBatch::default().fits());
    assert_eq!(filed(0, 0, 0).rows(), Some(1 + RECEIPT_ROWS));
    assert!(filed(0, 0, 0).rows() < Some(TXN_ROW_WRITES));
    // Counts no snapshot reads are no fit: past td-mta's 256 emails or
    // mailboxes, or more threads, blobs or anchors than emails, or
    // more pairs than memberships.
    assert!(filed(256, 1, 0).shaped() && !filed(257, 1, 0).shaped());
    let shapes = [
        DestroyBatch {
            mailboxes: 257,
            ..filed(1, 1, 0)
        },
        DestroyBatch {
            threads: 2,
            ..filed(1, 1, 0)
        },
        DestroyBatch {
            blobs: 2,
            ..filed(1, 1, 0)
        },
        DestroyBatch {
            anchors: 2,
            ..filed(1, 1, 0)
        },
        DestroyBatch {
            mailbox_threads: 2,
            ..filed(1, 1, 0)
        },
    ];
    for b in shapes {
        assert!(b.rows().is_some_and(|r| r <= TXN_ROW_WRITES), "{b:?}");
        assert!(!b.shaped() && !b.fits(), "{b:?}");
    }
    // An email is wide past any of email_destroy's bounds, not at them.
    assert!(!destroys_wide(16, 16, 16));
    assert!(destroys_wide(17, 0, 0) && destroys_wide(0, 17, 0) && destroys_wide(0, 0, 17));
}

/// A fitting destroy's tree operations stay within a Txn's 32,768, by
/// the planner's bounds: each unit's operations (a row and its index
/// entries, a trigram index's delete its parts, an update of no
/// indexed column one) at each call's most equal the call's planned
/// tree operations; then, given the row bound, the units td-mta caps
/// at 256 (emails, their anchors, mailboxes, threads and blobs) at
/// their caps and the rest at the highest operations a row of them,
/// 32,725 at most. A schema change that costs a destroy more fails
/// here. The planner's visits and log bytes cannot hold their margins
/// (16 email_destroy calls alone plan 879,152 visits, each planned
/// past its own deletes).
#[test]
fn a_fitting_destroy_s_tree_operations_are_within_a_txn_s() {
    use crate::fit::{
        DestroyBatch, DESTROY_CALL_EMAILS, DESTROY_EMAILS, DESTROY_KEYWORDS, DESTROY_MAILBOXES,
        DESTROY_MEMBERSHIPS, DESTROY_RECIPIENTS, RECEIPT_ROWS, RETIRE_CALL_BLOBS,
        SETTLE_CALL_THREADS, TOUCH_CALL_MAILBOXES, TXN_ROW_WRITES,
    };
    use td_db_client::schema::IndexKind;
    let src = source();
    let sch = schema(&src);
    let p = plans(&sch);
    let planned = |name: &str| {
        p.statement(sch.statement(name).unwrap())
            .unwrap()
            .bounds
            .tree_ops
    };
    // A row put or deleted: the row and its index entries.
    let put = |table: &str| -> u64 {
        let t = sch
            .tables()
            .iter()
            .find(|t| sch.text(t.name) == table)
            .unwrap();
        let entries: u64 = sch.indexes()[t.indexes.range()]
            .iter()
            .map(|ix| match ix.kind {
                IndexKind::Trigram => td_db_plan::TRIGRAM_DELETE_OPS,
                _ => 1,
            })
            .sum();
        1 + entries
    };
    let update = 1;
    // (tree operations, rows by the fit, cap) a unit.
    let rows = |b: DestroyBatch| b.rows().unwrap() - 1 - RECEIPT_ROWS;
    let one = DestroyBatch::default();
    let membership = (
        put("memberships") + 2 * update,
        rows(DestroyBatch {
            memberships: 1,
            ..one
        }),
    );
    let pair = (
        put("mailbox_threads"),
        rows(DestroyBatch {
            mailbox_threads: 1,
            ..one
        }),
    );
    let keyword = (put("keywords"), rows(DestroyBatch { keywords: 1, ..one }));
    let anchor = (
        put("thread_anchors"),
        rows(DestroyBatch { anchors: 1, ..one }),
    );
    let recipient = (
        put("smtp_receipt_recipients"),
        rows(DestroyBatch {
            recipients: 1,
            ..one
        }),
    );
    let email = (
        put("emails")
            + put("email_authentication")
            + 4 * put("email_dkim_signatures")
            + put("changes"),
        rows(DestroyBatch { emails: 1, ..one }),
    );
    let mailbox = (
        update + put("changes"),
        rows(DestroyBatch {
            mailboxes: 1,
            ..one
        }),
    );
    // Both branches, as the planner counts them.
    let thread = (
        update + put("threads") + 2 * put("changes"),
        rows(DestroyBatch { threads: 1, ..one }),
    );
    let blob = (
        put("blobs")
            + update
            + put("blob_summaries")
            + 4 * put("blob_summary_fields")
            + put("blob_interpretations")
            + put("blob_search"),
        rows(DestroyBatch { blobs: 1, ..one }),
    );
    let fixed = update + RECEIPT_ROWS * put("flag_receipts");
    // Each call at its most is its planned tree operations.
    let per_email = |m: u64, k: u64, r: u64| {
        m * (membership.0 + pair.0) + k * keyword.0 + anchor.0 + r * recipient.0 + email.0
    };
    assert_eq!(
        DESTROY_CALL_EMAILS * per_email(DESTROY_MEMBERSHIPS, DESTROY_KEYWORDS, DESTROY_RECIPIENTS),
        planned("email_destroy")
    );
    assert_eq!(per_email(256, 1_024, 1_000), planned("email_destroy_wide"));
    assert_eq!(TOUCH_CALL_MAILBOXES * mailbox.0, planned("mailboxes_touch"));
    assert_eq!(SETTLE_CALL_THREADS * thread.0, planned("threads_settle"));
    assert_eq!(RETIRE_CALL_BLOBS * blob.0, planned("blobs_retire"));
    assert_eq!(
        fixed,
        planned("publish_begin") + planned("flag_receipt_add")
    );
    // The uncapped units' highest operations a row, n/d.
    let mut ratio = (0, 1);
    for (c, r) in [membership, pair, keyword, recipient] {
        if c * ratio.1 > ratio.0 * r {
            ratio = (c, r);
        }
    }
    let (n, d) = ratio;
    let room = TXN_ROW_WRITES - 1 - RECEIPT_ROWS;
    let capped = [
        (email, DESTROY_EMAILS),
        (anchor, DESTROY_EMAILS),
        (mailbox, DESTROY_MAILBOXES),
        (thread, DESTROY_EMAILS),
        (blob, DESTROY_EMAILS),
    ];
    let above: u64 = capped
        .iter()
        .map(|((c, r), cap)| cap * (c * d).saturating_sub(n * r))
        .sum();
    let most = fixed + (n * room + above) / d;
    assert!(
        most <= td_db::engine::MAX_TXN_OPS as u64,
        "a fitting destroy takes {most} tree operations at most"
    );
    assert_eq!((ratio, blob, most), ((4, 3), (81, 9), 32_725));
}

#[test]
fn a_mailbox_destroy_is_postgres_s() {
    with_world(48, |m, _, e, _| {
        let acct = || a(id(ACCOUNT));
        ok(m.txn(
            e,
            OWNER,
            &[(
                "seed_mailbox",
                vec![acct(), a(id(15)), s("Child"), a(id(DRAFTS)), null(), u(1)],
            )],
        ));
        // A role mailbox with no child and no email: Forbidden alone.
        ok(m.txn(
            e,
            OWNER,
            &[(
                "seed_mailbox",
                vec![acct(), a(id(16)), s("Trash"), null(), s("trash"), u(1)],
            )],
        ));
        let st = |m: &mut Mta<'_>, e: &Eng<'_>, b: u8| {
            m.query(e, FRONTEND, "mailbox_destroy_state", &[acct(), a(id(b))])
        };
        // apply_delete's reads: Forbidden, HasChild, HasEmail, NotFound.
        assert_eq!(
            st(m, e, INBOX),
            [vec![txt("inbox"), V::U(1), V::B(false), V::B(true)]]
        );
        assert_eq!(
            st(m, e, DRAFTS),
            [vec![txt("drafts"), V::U(1), V::B(true), V::B(true)]]
        );
        assert_eq!(
            st(m, e, ARCHIVE),
            [vec![V::N, V::U(1), V::B(false), V::B(true)]]
        );
        assert_eq!(
            st(m, e, EMPTY),
            [vec![V::N, V::U(1), V::B(false), V::B(false)]]
        );
        assert_eq!(
            st(m, e, 16),
            [vec![txt("trash"), V::U(1), V::B(false), V::B(false)]]
        );
        assert!(st(m, e, 0x7F).is_empty());
        let before = state(m, e, ACCOUNT);
        let destroy = |b: u8| {
            vec![
                begin(10),
                ("mailbox_destroy", vec![acct(), u(11), a(id(b))]),
            ]
        };
        let integrity = m.code("integrity");
        for b in [INBOX, ARCHIVE, DRAFTS, 16, 0x7F] {
            assert_eq!(
                m.txn(e, FRONTEND, &destroy(b)),
                End::Refused(1, integrity),
                "{b}"
            );
            assert_eq!(state(m, e, ACCOUNT), before);
        }
        assert_eq!(
            m.txn(e, FRONTEND, &destroy(EMPTY)[1..]),
            End::Refused(0, m.code("stale"))
        );
        assert_eq!(ok(m.txn(e, FRONTEND, &destroy(EMPTY))), [vec![V::U(11)]]);
        assert!(dump(m, e, "d2_mailboxes", ACCOUNT)
            .iter()
            .all(|r| r[0] != id(EMPTY)));
        assert_eq!(
            dump(m, e, "dump_changes", ACCOUNT),
            [vec![V::U(11), V::U(0), V::U(1), V::U(3), id(EMPTY)]]
        );
        // The child of Drafts goes the same way, Drafts' role kept.
        assert_eq!(
            ok(m.txn(
                e,
                FRONTEND,
                &[
                    begin(11),
                    ("mailbox_destroy", vec![acct(), u(12), a(id(15))])
                ]
            )),
            [vec![V::U(12)]]
        );
        assert_eq!(st(m, e, DRAFTS)[0][2], V::B(false));
        assert!(!holds(m, "receive", "mailbox_destroy") && !holds(m, "relay", "email_destroy"));
    });
}

// ---- the change log ----------------------------------------------------------

/// A change row as both queries return it.
type Change = (u64, u64, u64, V, u64);

fn change(r: &[V]) -> Change {
    (r[0].u(), r[1].u(), r[2].u(), r[3].clone(), r[4].u())
}

/// Seed the log: runs of (sequence, kind, first operation, count).
fn change_world(m: &mut Mta<'_>, e: &mut Eng<'_>) -> Vec<Change> {
    let runs: &[(u64, u64, u64, u16)] = &[
        (11, 3, 0, 300),
        (12, 1, 0, 5),
        (12, 3, 5, 130),
        (12, 2, 135, 5),
        (13, 3, 0, 1),
        (14, 1, 0, 127),
        (14, 1, 127, 1),
        (15, 1, 0, 1),
    ];
    let mut log = vec![];
    for &(seq, kind, first, count) in runs {
        // An object names one row of its kind: changes_identity is unique.
        let tag = (seq as u8) << 4 | kind as u8;
        let objects: Vec<V> = (0..count).map(|n| nid(first as u16 + n, tag)).collect();
        for chunk in objects.chunks(150).enumerate() {
            let (c, chunk) = chunk;
            let from = first + 150 * c as u64;
            ok(m.txn(
                e,
                OWNER,
                &[(
                    "s2_change_run",
                    vec![a(id(ACCOUNT)), u(seq), u(kind), u(from), arr(chunk)],
                )],
            ));
            for (n, o) in chunk.iter().enumerate() {
                log.push((seq, from + n as u64, 2, o.clone(), kind));
            }
        }
    }
    log.sort();
    log
}

/// One page as td-mta reads it: rows to a page that is not partial.
fn change_rows(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    name: &str,
    args: &[A],
    cut: &mut usize,
) -> Vec<Change> {
    let mut rows = vec![];
    let mut cont: Option<Vec<u8>> = None;
    loop {
        let (d, page, next) = m.page(e, FRONTEND, name, args, cont.as_deref()).unwrap();
        rows.extend(page.iter().map(|r| change(r)));
        if !d.partial {
            return rows;
        }
        *cut += 1;
        cont = Some(next);
    }
}

#[test]
fn the_change_log_reads_as_postgres_s() {
    with_world(48, |m, _, e, _| {
        let log = change_world(m, e);
        let mut cut = 0;
        // Pages of 128 that were not partial, after which the walk read
        // on; and those whose next page was empty.
        let (mut full, mut ended_full) = (0, 0);
        // read_change by kind, from each cursor the reader may hold.
        for kind in [1u64, 2, 3, 4] {
            for start in [
                (0, 0),
                (11, 0),
                (11, 299),
                (12, 4),
                (12, 134),
                (14, 0),
                (14, 126),
                (15, 0),
            ] {
                let mut at = start;
                let mut pages = 0;
                loop {
                    let want: Vec<Change> = log
                        .iter()
                        .filter(|c| c.4 == kind && (c.0, c.1) > at)
                        .take(128)
                        .cloned()
                        .collect();
                    let args = [a(id(ACCOUNT)), u(kind), u(at.0), u(at.1)];
                    let got = change_rows(m, e, "change_page", &args, &mut cut);
                    assert_eq!(got, want, "kind {kind} after {at:?}");
                    if pages > 0 && got.is_empty() {
                        ended_full += 1;
                    }
                    pages += 1;
                    match got.last() {
                        Some(l) if got.len() == 128 => {
                            full += 1;
                            at = (l.0, l.1);
                        }
                        _ => break,
                    }
                }
                assert!(pages < 10);
            }
        }
        // The history audit, inclusive from its cursor.
        for start in [(0, 0), (11, 128), (12, 140), (13, 0), (16, 0)] {
            let mut at = start;
            loop {
                let want: Vec<Change> = log
                    .iter()
                    .filter(|c| (c.0, c.1) >= at)
                    .take(128)
                    .cloned()
                    .collect();
                let args = [a(id(ACCOUNT)), u(at.0), u(at.1)];
                let got = change_rows(m, e, "change_history", &args, &mut cut);
                assert_eq!(got, want, "history from {at:?}");
                match got.last() {
                    Some(l) if got.len() == 128 => at = (l.0, l.1 + 1),
                    _ => break,
                }
            }
        }
        // Other accounts' rows are not read.
        assert!(m
            .query(
                e,
                FRONTEND,
                "change_history",
                &[a(id(SECOND_ACCOUNT)), u(0), u(0)]
            )
            .is_empty());
        // A page of 128 not partial is not the end: the walk read on
        // past each, and from (14, 0) found exactly 128 and then none.
        assert!(full > 0 && ended_full > 0, "{full} {ended_full}");
        // No page of these queries is cut here: neither has a residual,
        // and 128 rows of about 35 bytes, with their index entries and
        // gets, stay well under a page's 16 KiB and 4,096 storage
        // reads. change_rows follows a partial page's token all the
        // same, as td-mta must.
        assert_eq!(cut, 0);
        for role in ["frontend", "relay", "owner"] {
            assert!(holds(m, role, "change_page") && holds(m, role, "change_history"));
        }
        assert!(!holds(m, "receive", "change_page") && !holds(m, "acme", "change_history"));
    });
}

const SECOND_ACCOUNT: u8 = 2;

#[test]
fn history_retire_raises_every_floor() {
    with_world(48, |m, _, e, _| {
        // An all-zero id, which the first call's `after` names, and
        // ids each the successor of the one before.
        let ids: Vec<V> = std::iter::once(V::By(vec![0; 16]))
            .chain((0..300).map(run_id))
            .collect();
        for (c, chunk) in ids.chunks(151).enumerate() {
            ok(m.txn(
                e,
                OWNER,
                &[("s2_accounts", vec![u(100 + 150 * c as u64), arr(chunk)])],
            ));
        }
        let all = m.query(e, OWNER, "d2_accounts", &[]);
        assert_eq!(all.len(), 302);
        assert!(all.iter().all(|r| r[2] == V::U(0)));
        // Recovery's walk: 256 accounts a call from the last raised.
        let mut after = vec![0u8; 16];
        let mut raised = vec![];
        let mut calls = 0;
        loop {
            let got = ok(m.txn(
                e,
                OWNER,
                &[("history_retire", vec![a(V::By(after.clone()))])],
            ));
            calls += 1;
            let n = got.len();
            let next = got.last().and_then(|l| successor(l[0].by()));
            raised.extend(got.into_iter().map(|r| r[0].clone()));
            match next {
                Some(f) if n == 256 => after = f,
                _ => break,
            }
        }
        assert_eq!(calls, 2);
        let all = m.query(e, OWNER, "d2_accounts", &[]);
        assert_eq!(raised, all.iter().map(|r| r[0].clone()).collect::<Vec<_>>());
        assert!(
            all.iter().all(|r| r[2] == r[1]),
            "every floor at its sequence"
        );
        // Only the owner, as postgres_recovery runs as it.
        for role in ["frontend", "receive", "relay", "acme"] {
            assert!(!holds(m, role, "history_retire"), "{role}");
        }
    });
}

/// Past the pages' bounds: 270 matching blobs fill the trigram branch's
/// scan of 256 (a partial page, continued by token), and 300 emails
/// without a row fill the second branch's limit of 256 (a full page,
/// continued from its last id); 900 emails of a prepared blob that does
/// not match lie ahead of them in id order.
#[test]
fn search_candidates_continue_past_their_pages() {
    with_world(64, |m, db, e, _| {
        let mut w = SearchWorld {
            mails: vec![],
            rows: BTreeMap::new(),
        };
        for (n, at, inbox) in [
            (1, 100, true),
            (2, 200, true),
            (3, 200, true),
            (4, 300, false),
            (5, 50, false),
            (6, 400, false),
        ] {
            w.mails.push(Mail {
                id: id(n),
                at,
                blob: id(n),
                inbox,
            });
        }
        seed_search_blob(
            m,
            db,
            e,
            &mut w,
            nid(1, 0x70),
            prepared(b"nothing at all"),
            &(0..900)
                .map(|n| (nid(n, 0x01), 500, n % 3 == 0))
                .collect::<Vec<_>>(),
        );
        for n in 0..270u16 {
            seed_search_blob(
                m,
                db,
                e,
                &mut w,
                nid(n, 0x71),
                prepared(b"hello again"),
                &[(nid(n, 0x72), 600 + i64::from(n % 7), n % 2 == 0)],
            );
        }
        seed_search_blob(
            m,
            db,
            e,
            &mut w,
            nid(2, 0x70),
            None,
            &(0..300)
                .map(|n| (run_id(n), 700, n % 2 == 1))
                .collect::<Vec<_>>(),
        );
        let mut cut = 0;
        // 272 rows pend, past the 256 a server merges above: read them
        // pending; after the merge steps of one slice, posted and
        // pending mixed, as the writer leaves them once 256 or fewer
        // pend; then all merged.
        for stage in 0..3 {
            if stage == 1 {
                let steps = m.merge_trigrams_until(e, |st| st.total > 0 && !st.merging);
                assert!(steps > 0, "no merge step ran");
                let st = m.trigram_states(e);
                assert!(st.iter().any(|t| t.total > 0 && t.pending > 0), "{st:?}");
            }
            if stage == 2 {
                assert!(m.merge_trigrams(e) > 0, "no merge step ran");
            }
            for mailbox in [None, Some(INBOX)] {
                for (lower, upper) in [(i64::MIN, i64::MAX), (603, 700), (500, 500)] {
                    let (got, partial) = collect(m, e, "hello", mailbox, lower, upper);
                    cut += partial;
                    let want = model(&w, b"hello", mailbox, lower, upper, tdb_candidate);
                    let pg = model(&w, b"hello", mailbox, lower, upper, pg_candidate);
                    let at = format!("{stage} {mailbox:?} [{lower}, {upper}]");
                    assert_eq!(got, want, "{at}");
                    assert_eq!(got, pg, "{at}");
                }
            }
        }
        assert!(cut >= 6, "{cut}");
    });
}

/// The trigram branch at its limit, through copies of its statements
/// whose limit is 8 (`small`): the joined query counts search rows to
/// its limit as search_candidate_blobs does, whether their blob is
/// current or not, so a count at the limit is exactly when the joined
/// query may have dropped rows, and td-mta then takes every email of
/// the range.
#[test]
fn a_trigram_branch_at_its_limit_takes_every_email() {
    for (current, stale, other) in [(7u16, 0u16, 1u16), (7, 1, 0), (8, 0, 0), (9, 0, 0)] {
        with_world(64, |m, db, e, _| {
            let mut w = SearchWorld {
                mails: vec![],
                rows: BTreeMap::new(),
            };
            for (n, at, inbox) in [
                (1, 100, true),
                (2, 200, true),
                (3, 200, true),
                (4, 300, false),
                (5, 50, false),
                (6, 400, false),
            ] {
                w.mails.push(Mail {
                    id: id(n),
                    at,
                    blob: id(n),
                    inbox,
                });
            }
            seed_search_blob(
                m,
                db,
                e,
                &mut w,
                nid(1, 0x74),
                prepared(b"nothing at all"),
                &[(nid(0, 0x76), 800, true), (nid(1, 0x76), 801, false)],
            );
            let mut k = 0;
            let mut blob = |m: &mut Mta<'_>, e: &mut Eng<'_>, w: &mut SearchWorld, row| {
                let mails: Vec<(V, i64, bool)> = (0..3)
                    .map(|j| (nid(3 * k + j, 0x75), 800 + i64::from(j % 2), j != 1))
                    .collect();
                seed_search_blob(m, db, e, w, nid(k, 0x77), row, &mails);
                k += 1;
            };
            for _ in 0..current {
                blob(m, e, &mut w, prepared(b"hello there"));
            }
            for _ in 0..stale {
                // Counted by both, though no email of it is a trigram
                // candidate: the blob's digest is not the row's.
                let row = Row {
                    digest: 0x56,
                    ..prepared(b"hello there").unwrap()
                };
                blob(m, e, &mut w, Some(row));
            }
            for _ in 0..other {
                // Another version: neither counts it.
                let row = Row {
                    version: 1,
                    ..prepared(b"hello there").unwrap()
                };
                blob(m, e, &mut w, Some(row));
            }
            let limit = usize::from(current + stale) >= 8;
            for mailbox in [None, Some(INBOX)] {
                for (lower, upper) in [(i64::MIN, i64::MAX), (800, 800)] {
                    let (got, _) = collect_at(m, e, "hello", mailbox, lower, upper, "_8", 8);
                    let tdb = model(&w, b"hello", mailbox, lower, upper, tdb_candidate);
                    let all = model(&w, b"hello", mailbox, lower, upper, |_, _| true);
                    let at = format!("{current} {stale} {other} {mailbox:?} [{lower}, {upper}]");
                    assert_eq!(got, if limit { all } else { tdb }, "{at}");
                    let pg = model(&w, b"hello", mailbox, lower, upper, pg_candidate);
                    assert!(pg.is_subset(&got), "{at}");
                }
            }
            if current == 9 {
                // Why: the joined query alone ends at its limit and
                // drops the ninth blob's emails.
                let rows = m.all(
                    e,
                    FRONTEND,
                    "search_candidates_8",
                    &[
                        a(id(ACCOUNT)),
                        u(SEARCH_VERSION),
                        s("hello"),
                        t(i64::MIN),
                        t(i64::MAX),
                    ],
                );
                let blobs: BTreeSet<V> = rows.iter().map(|r| r[0].clone()).collect();
                assert_eq!(blobs.len(), 8);
            }
        });
    }
}
