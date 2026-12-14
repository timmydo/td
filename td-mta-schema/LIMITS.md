# td-mta's limits on td-db

Every fixed number on td-mta's storage path through td-db has a row
here: every number of `statements.tdb`'s queries and commands, the
constants of `src/fit.rs`, the td-db and td-db-server limits a td-mta
request can reach, and the PostgreSQL-era td-mta caps the port copies.
A number not listed is a defect in this document. `src/tests/limits.rs`
reads the sources and fails unless each statement holding a number,
each fit.rs constant and each td-db limit it knows is named by exactly
one row that states exactly its values, and every name a row gives is
one of them.

## How to read a row

The first column names what a row covers, in backticks:

- a query or command of `statements.tdb` by its name;
- a fit.rs constant as `fit::NAME`;
- a td-db constant by its Rust path, and a td-db-server default by its
  struct and field (`td_db_server::config::Config.connections`).

The second column holds only the values, in the same order as the
names, separated by `; `; a name's several numbers by ` / `, in source
order with repeats kept. A statement's values are every integer
literal of its text but 0 and 1, comments dropped, whatever precedes
it. A `Duration` is stated in ms. So a new number anywhere in a
statement, or a changed one, fails the ratchet until its row says
so. Rows whose first column names nothing in backticks are prose the
ratchet does not read.

Each limit is one of three categories:

1. **A limit on one request.** The request is refused whole and
   visibly, nothing else is affected, and the client can retry
   smaller. Acceptable when the refusal is clean, documented to the
   client where JMAP has a place for it (`maxObjectsInSet` and its
   kin), and tested at the boundary.
2. **A limit on accumulating state or a rate over time.** It can
   refuse future, unrelated work. Each must drain itself, with a test
   that drives sustained traffic past it and shows it draining, or be
   removed. A boundary test alone does not meet this bar: the
   receiving-receipt outage (commits 30d83e610, 26fce5b9c) had one.
3. **A limit that hangs or retries forever instead of refusing.**
   None is acceptable; each is listed under "Category 3" with what
   would turn it into a refusal.

`-` in "Cat" marks a number that refuses nothing: a lease's or a
window's length.

"At it" is what a client sees, by td-mta's mapping of a store refusal:

- **Capacity/JMAP**: the method or the object fails `serverFail`;
  JMAP has no property that names the limit.
- **Capacity/upload**: the upload answers HTTP 413.
- **Capacity/SMTP**: receiving answers 451; the sender retries later.
- **Capacity/relay**: an outbound worker step is refused; the message
  stays queued and is retried, and its sender sees nothing unless the
  queue's expiry later bounces it.
- **Capacity/owner**: an operator or maintenance command fails.
- **Budget**, **Footprint**, **Busy**, **Space**: td-db's own
  outcomes (td-db DESIGN.md §12, §16). The client classifies `Busy`
  as retry and an aborted `Budget` or `Footprint` as not applied;
  td-mta's facade decides what follows.

"Test" names a test only where mutation shows that it drives the number.
In a scratch copy, every occurrence of the number in the statement that
bounds something (after `limit`, `scan`, a comparison or `+ - *`, as an
array's length, or before a comparison) became one more and, separately,
one less, and the cited test ran on the mutated schema each time. A
direction counted only if the schema still parsed and planned, and the
cite stands if the test failed in either; the cell lists the numbers
that stood. A constant's cite was checked the same way on its definition
in a scratch copy of its crate, a direction counting only if it still
built (`CALLS_MAX` and `MAX_STATEMENTS` are asserted equal at compile
time, so neither can move alone). The cites tried were the earlier hand
reading's, the review's, and every test that calls a statement and
spells one of its numbers or one off: of 447 statement cites, 184 stood;
of 81 constant cites, 29. A row whose cites all fell says "none", a gap.
The PostgreSQL-era rows' numbers are td-mta's own and were not mutated,
so they cite nothing. For category 2 a row says separately whether any
test shows draining under sustained traffic.

## The statements' numbers

Every query and command of `statements.tdb` with an integer literal
other than 0 and 1 has a row naming it; a row may name several
statements of one shape. Its values are every such integer of the
statement's text, comments dropped, in source order with repeats
kept, whatever precedes it: bounds, array lengths, type widths and
codes alike. "Meaning" names the array lengths and the bounds, in
order. The rest it leaves unnamed: a type's width (`bytes(16)`,
`text(254)`, `bytes(..32768)`) caps one argument or column and the
client refuses an argument past it before sending, and a code compared
with `=`, listed with `in` or written by `insert` refuses nothing.

In a command, a `require .. else CODE` guard aborts the whole Txn with
its code, nothing applied; a walk past a `scan` aborts Budget; an
argument past its array length is refused before anything runs; and a
`limit` with no guard after it leaves the rest to a later call. In a
query, `limit` ends the result, and a walk reaching its `scan` ends the
page partial, which td-mta continues by token: no query refuses.

### Sequence headroom

An account's `sequence` is its JMAP state and every write advances it
by one. An ordinary write leaves at least 1,024 increments, which
final reservations (`attempt_reserve`) consume through `relay_begin`.
Each check refuses every later write of its kind for the account, for
good; they are listed for completeness, not because they can be
reached: 1.8 × 10^19 writes are some 580,000 years at a million a
second. These sequence limits are exempt from sustained drain tests.

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `publish_begin` | 16 / 16 / 16 / 18,446,744,073,709,550,590 | the sequence before an advance, u64::MAX less 1,025; PostgreSQL's `postgres_sequence::next` headroom | 2 | Capacity/JMAP on every write of the account | nothing | `queue::the_sequence_keeps_headroom_for_final_claims` (18,446,744,073,709,550,590); sustained: n/a |
| `receive_deliver` | 16 / 16 / 16 / 16 / 16 / 1,024 / 16 / 32 / 16 / 64 / 255 / 254 / 254 / 1,000 / 1,004 / 18,446,744,073,709,550,590 / 3 / 2 / 3 / 2 / 2 / 2 / 2 | a delivery's 1,000 recipients (`MAX_RECIPIENTS`); the headroom as above | 2 | Capacity/SMTP for the account | nothing | `queue::the_sequence_keeps_headroom_for_final_claims` (18,446,744,073,709,550,590); sustained: n/a |
| `receive_notice` | 16 / 16 / 16 / 16 / 16 / 16 / 32 / 1,004 / 18,446,744,073,709,550,590 / 3 / 2 / 4 / 3 / 2 / 2 / 2 | the headroom as above | 2 | Capacity/SMTP: the receiving fanout stores a quota notice in this Txn | nothing | `service::receive_s_notice_keeps_the_headroom` (18,446,744,073,709,550,590); sustained: n/a |
| `relay_begin` | 16 / 64 / 32 / 16 / 16 / 16 / 16 / 18,446,744,073,709,550,590 / 18,446,744,073,709,551,615 | the headroom as above, or below u64::MAX for a write consuming its own reservation | 2 | Capacity/relay | nothing | `lifecycle::a_reserved_expiry_passes_the_headroom` (18,446,744,073,709,550,590); `queue::a_reservation_settles_past_the_headroom` (18,446,744,073,709,550,590); `queue::a_reserved_increment_is_one_and_never_overflows` (18,446,744,073,709,551,615); `queue::the_sequence_keeps_headroom_for_final_claims` (18,446,744,073,709,550,590); sustained: n/a |
| `replica_graph_begin`, `replica_apply_begin` | 16 / 18,446,744,073,709,551,614; 16 / 128 / 128 / 16 / 32 / 40 / 18,446,744,073,709,551,614 | the sequence before an advance, u64::MAX less 1 | 2 | the replica's publication fails | nothing | `replica::a_graph_s_sequence_stops_at_u64_max` (replica_graph_begin 18,446,744,073,709,551,614); `replica::an_email_effect_s_quotas_are_postgres_s` (replica_apply_begin 18,446,744,073,709,551,614); sustained: n/a |

### Receipt ledgers of HTTP writes

Each family's receipt settles only its own publication's uncertain
commit; it dedupes no client retry. Its writer deletes the account's
receipts of its table older than 60,000 ms (`limit 1024 scan 1025`
over the account's primary-key prefix), counts the live ones (`limit
1024`) and refuses at 1,024 (`postgres_receipt_expiry`, commit
934ea75f1): a flood bound of 1,024 publications a minute, some 17 a
second sustained. The cap is load-bearing twice: with more than 1,024
rows in the prefix the delete's scan would abort `Budget` ("Category
3"), and `submission_retire` plans at 4,077 of a statement's 4,096 row
writes by counting 1,024 of each submission receipt kind.

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `flag_receipt_add` | 16 / 16 / 32 / 256 / 60,000 / 1,024 / 1,025 / 1,024 / 1,024 | the window in ms, the sweep's limit and scan, the count's limit, the cap; `postgres_email_set::MAX_RECEIPTS` | 2 | Capacity/JMAP on every Email/set update and destroy of the account | receipts expire 60 s after their write and go at the family's next publication | `hard::a_fitting_destroy_s_tree_operations_are_within_a_txn_s` (1,024); `statements::flag_receipts_are_admitted_as_postgres_admits_them` (60,000, 1,024, 1,025); sustained: none |
| `mailbox_receipt_add` | 16 / 16 / 32 / 4,352 / 60,000 / 1,024 / 1,025 / 1,024 / 1,024 | the same for folder creations; `postgres_mailbox_set::MAX_RECEIPTS` | 2 | Capacity/JMAP on Mailbox/set create | as above | `jmap::folder_receipts_are_admitted_as_postgres_admits_them` (60,000, 1,024, 1,025); sustained: none |
| `draft_receipt_add` | 16 / 16 / 32 / 16 / 16 / 16 / 16 / 60,000 / 1,024 / 1,025 / 1,024 / 1,024 | the same for drafts; `postgres_drafts::MAX_RECEIPTS` | 2 | Capacity/JMAP on Email/set create (every send begins with one) | as above | `jmap::draft_receipts_are_admitted_as_postgres_admits_them` (60,000, 1,024, 1,025); sustained: none |
| `upload_receipt_add` | 16 / 16 / 32 / 16 / 60,000 / 1,024 / 1,025 / 1,024 / 1,024 | the same for uploads; `postgres_uploads::MAX_RECEIPTS` | 2 | Capacity/upload | as above | `lifecycle::upload_receipts_are_admitted_as_postgres_admits_them` (60,000, 1,024, 1,025); sustained: none |
| `submission_receipt_add` | 16 / 16 / 32 / 16 / 16 / 60,000 / 1,024 / 1,025 / 1,024 / 1,024 | the same for submissions, by `send_at`; `postgres_submissions::MAX_RECEIPTS` | 2 | Capacity/JMAP on EmailSubmission/set create | as above | `lifecycle::submission_receipts_are_postgres_s` (60,000, 1,024, 1,025); sustained: none |
| `cancel_receipt_add` | 16 / 16 / 32 / 16 / 1,001 / 6 / 1,001 / 60,000 / 1,024 / 1,025 / 1,024 / 1,024 | the scans of the submission's recipients for receipt()'s two pairs (`integrity`), then the same as flag_receipt_add's for cancellations; `postgres_submission_cancel::MAX_RECEIPTS` | 2 | Capacity/JMAP on a submission's cancel | as above | `lifecycle::a_cancel_s_guards_refuse_and_apply_nothing` (1,001, 60,000, 1,024, 1,025); sustained: none |

### A submission's recipients

mail.tdb holds a submission to 1,000 recipients
(`format::row::MAX_RECIPIENTS`) by `recipients`' primary key and its
`check (ordinal <= 999)`, which every write passes, an import's and a
restore's included. So these counts of 1,000 count them all and these
scans of 1,001 (a row each and the cursor's end) are whole: unlike the
caps of the other sections, nothing puts a submission past them while
the check stands.

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `submission_publish` | 16 / 16 / 16 / 16 / 16 / 16 / 32 / 254 / 64 / 64 / 32 / 5 / 1,000 / 432,000,000 / 5 | the recipients counted into `recipient_count`; the submission's lifetime in ms (5 days), its `expires_at` | 1 | none: the count is whole; past its lifetime the queue's expiry ends the submission | n/a | `statements::a_submission_publishes_its_rows_and_wakes_the_relay` (432,000,000) |
| `recipients_add` | 16 / 16 / 254 / 256 / 1,000 | 256 recipients a call; the rows so far, which must be `first` (`integrity`) | 1 | none: the count is whole | n/a | none |
| `attempt_settle` | 16 / 16 / 16 / 64 / 32 / 16 / 16 / 1,000 / 2 / 3 / 7 / 1,001 / 5 / 7 / 1,001 / 2 / 2 / 1,001 / 5 / 2 | a final phase's count against `recipient_count` (`integrity`); the scans counting the pending and the failed, and the attempt's recipients in flight | 1 | none: the count and the scans are whole | n/a | none |
| `submission_expire` | 16 / 16 / 64 / 32 / 16 / 100 / 2 / 3 / 7 / 2 / 3 / 2 / 3 / 3 / 7 / 5 / 3 / 4 / 6 / 1,000 / 2 / 3 / 7 / 2 / 1,001 / 5 / 2 | 100 ordinals a call; the count against `recipient_count` (`integrity`); the scan of the attempt's recipients in flight | 1 | as above | n/a | none |
| `submission_cancel` | 16 / 16 / 1,000 / 4 / 3 / 1,001 / 2 / 1,001 / 5 / 2 | the count against `recipient_count`; the scans of its recipients' states | 1 | as above | n/a | `lifecycle::a_cancel_s_guards_refuse_and_apply_nothing` (1,000, 1,001) |
| `release_canceled` | 16 / 64 / 16 / 6 / 1,001 / 6 / 1,001 | the scans for the attempt's canceled recipients and for any not canceled | 1 | as above | n/a | none |
| `recovery_quarantine` | 16 / 16 / 16 / 2 / 3 / 7 / 7 / 4 / 10 / 2 / 3 / 7 / 256 / 1,001 / 2 / 3 / 7 / 1,000 | recipients quarantined a call, the walk's scan by the primary key, the pending count deciding completion | 1 | a call takes 256; td-mta calls on from the last ordinal | n/a | `recovery::the_release_s_reads_continue_past_their_pages` (256, 1,001) |
| `recipients_cancel` | 16 / 16 / 6 / 4 / 7 / 256 | recipients canceled a call from `first`; `cancel_receipt_add` refuses (`integrity`) a cancel that left any unwritten | 1 | td-mta calls from each 256th ordinal | n/a | `lifecycle::a_cancel_s_guards_refuse_and_apply_nothing` (256) |
| `submission_retire` | 16 / 16 / 5 / 3 / 1,024 / 1,024 / 1,024 / 1,000 / 5 / 3 | a retired submission's submission, cancel and expiry receipts deleted, 1,024 each (each family's cap an account), then its recipients | 2 | nothing: none of the three receipt tables has a foreign key to `submissions` and no check follows the deletes, so rows past 1,024 of a submission stay behind silently, orphaned, and count against their ledger's cap until its age sweep takes them ("Category 3") | the ledger's age sweep, which runs only while the account holds at most 1,025 rows of the table | none; sustained: none |

### The outbound queue

An account's attempts and every receipt keyed by one go together:
`attempts_reclaim` takes 64 inactive attempts a call (on the claiming
route at any age, elsewhere an hour after they were prepared; none
with a final reservation or a pending route reset) and
`attempts_retire` those of a retired submission. Each receipt table
holds at most a row or two an attempt, so the attempt cap bounds
them all.

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `attempt_claim` | 16 / 16 / 64 / 32 / 16 / 16 / 16 / 16 / 32 / 2 / 100 / 400 / 1,024 / 1,024 / 18,446,744,073,709,550,590 / 2 / 5 / 2 | the claimable states and 100 ordinals a claim (`attempt_claim`'s `ordinals`, publish_inner's 100); the account's attempts counted, active or not yet reclaimed, and the cap; the sequence headroom as publish_begin's; `postgres_attempts` | 2 | Capacity/relay: no new attempt for any of the account's mail | `attempts_reclaim`, `attempts_retire` | `hard::a_claim_s_guards_refuse_and_apply_nothing` (2, 1,024); `queue::the_sequence_keeps_headroom_for_final_claims` (2, 18,446,744,073,709,550,590); sustained: none |
| `attempt_reserve` | 16 / 16 / 400 / 3,600,000 / 1,024 / 1,025 / 1,024 / 1,024 / 1,024 / 1,024 / 1,024 / 1,024 / 1,024 / 1,024 / 1,024 | the expiry receipts' window in ms, their sweep's limit and scan; the acceptance, refusal, recovery and expiry receipts and the final reservations counted; each kind's cap beside the reservations; `postgres_final_capacity` | 2 | Capacity/relay at the attempt's phase 3 | reclaimed attempts' receipts; expiry receipts an hour after publication | `queue::final_reservations_are_admitted_as_postgres_admits_them` (3,600,000, 1,024, 1,025); sustained: none |
| `attempt_phase_receipt_add` | 16 / 16 / 32 / 2 / 1,024 / 2,049 / 3 / 1,024 / 2,049 / 2,048 | phase 2's count and its scan, phase 3's and its scan, the cap on the two; `postgres_attempt_phases` | 2 | Capacity/relay | reclaimed attempts' receipts | `queue::phase_receipts_are_capped_as_postgres_caps_them` (1,024, 2,048); sustained: none |
| `attempt_rcpt_receipt_add` | 16 / 16 / 32 / 1,024 / 1,024 | RCPT receipts counted, the cap; `postgres_attempt_phases` | 2 | Capacity/relay | reclaimed attempts' receipts | `queue::phase_receipts_are_capped_as_postgres_caps_them` (1,024); sustained: none |
| `attempt_command_receipt_add` | 16 / 16 / 32 / 1,024 / 1,024 | command receipts (phases 7 and 8) counted, the cap; `postgres_attempt_phases` | 2 | Capacity/relay | reclaimed attempts' receipts | `queue::phase_receipts_are_capped_as_postgres_caps_them` (1,024); sustained: none |
| `attempt_acceptance_receipt_add`, `attempt_refusal_receipt_add`, `attempt_recovery_receipt_add` | 16 / 16 / 32 / 1,024 / 1,024 / 1,024; 16 / 16 / 32 / 1,024 / 1,024 / 1,024; 16 / 16 / 32 / 16 / 1,024 / 1,024 / 1,024 | the kind's receipts counted, the final reservations counted, the cap on the two; `postgres_final_capacity` | 2 | Capacity/relay | reclaimed attempts' receipts | `queue::phase_receipts_are_capped_as_postgres_caps_them` (attempt_acceptance_receipt_add 1,024; attempt_refusal_receipt_add 1,024); `queue::recovery_receipts_are_capped_as_postgres_caps_them` (attempt_recovery_receipt_add 1,024); sustained: none |
| `expiry_receipt_add` | 16 / 16 / 32 / 16 / 10,000 / 1,000 / 3,600,000 / 1,024 / 1,025 / 1,024 / 1,024 / 1,024 | the cutoff token's life in ms on the store clock (`clock`); ms between two expiry publications, store-wide, by the singleton `queue_expiry_progress` (`rate_limited`); the expiry receipts' window, sweep limit and scan; the receipts and the claims counted; the cap; `postgres_queue_expiry`, `postgres_final_capacity` | 2 | the token: the publication is refused and td-mta samples a new cutoff; the rate: the queue's expiry publishes one submission a second for the whole store; the cap: Capacity/relay, so expired mail is not bounced | a new cutoff; the next second; expiry receipts an hour after publication, and `submission_retire` | `lifecycle::an_expiry_s_guards_refuse_and_apply_nothing` (10,000, 1,000, 1,024); `lifecycle::expiry_receipts_and_the_token_are_postgres_s` (3,600,000, 1,025); sustained: none |
| `attempts_reclaim` | 16 / 64 / 3,600,000 / 4 / 3 / 64 / 2,049 / 2 / 3 / 6 / 7 / 8 / 4 / 5 / 3 | the age in ms past which another route's inactive attempt goes; attempts a call; the walk's scan over the account's 1,024 attempts; one recovery receipt deleted an attempt | 2 | td-mta calls again while a call takes 64; an attempt's second recovery receipt (past the writers' one) stays behind, orphaned, and counts against attempt_recovery_receipt_add's cap for good ("Category 3") | nothing for an orphan | `queue::reclamation_deletes_what_postgres_deletes` (64, 3,600,000); `queue::reclamation_walks_an_account_s_every_attempt` (2,049); sustained: none |
| `attempts_retire` | 16 / 16 / 64 / 2 / 3 / 6 / 7 / 8 / 4 / 5 / 3 | 64 attempts a call; one recovery receipt deleted an attempt, as attempts_reclaim's | 2 | as attempts_reclaim's orphan | nothing for an orphan | none; sustained: none |
| `recovery_account` | 16 / 16 / 1,024 / 1,025 / 1,024 / 1,025 / 1,025 / 1,024 | the active attempts rewritten and the scan past them; the route owners rewritten, the scan past them and the check's scan; the final reservations deleted; a check after each refusing what is left (`integrity`, or Budget at a scan) | 1 | Capacity/owner: the recovery release refuses a store past the caps, nothing applied | nothing but a store within the caps | `recovery::an_account_s_rewrites_refuse_what_they_cannot_finish` (1,024, 1,025) |

### Routes

A route is a configured relay profile's name, so an account has as
many owner rows as the configuration has relay routes.

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `route_claim` | 16 / 64 / 32 / 16 / 16 / 16 / 1,024 / 1,024 / 30,000 / 30,000 | owner rows counted, the cap for a new route; the lease's length in ms, inserted and updated; `postgres_route_owners::MAX_ROWS` | 2 | Capacity/relay: the route cannot be claimed | `route_owners_retire`: rows of other routes idle 7 days (`IDLE_OWNER_MS`) | `statements::route_claims_reclaim_fence_and_count` (30,000); sustained: none |
| `route_renew` | 16 / 64 / 32 / 16 / 16 / 16 / 30,000 | the lease's length in ms | - | refuses nothing: a lease not renewed within it lapses and the route may be claimed | renewal | none |
| `route_reclaim` | 16 / 1,024 / 1,025 | owner rows the reclaim rewrites, and the scan past an account's 1,024 | 1 | none under the cap ("Category 3") | n/a | `statements::route_claims_reclaim_fence_and_count` (1,025) |
| `route_owners_retire` | 16 / 64 / 604,800,000 / 1,024 / 1,025 | the idle age in ms (7 days); owner rows retired a call and the scan past 1,024 | 1 | the drain of route_claim's cap | n/a | `queue::the_route_owner_s_upkeep_is_postgres_s` (604,800,000) |
| `route_owner_receipt_add` | 16 / 64 / 16 / 32 / 3,600,000 / 1,024 / 1,025 / 1,024 / 1,024 / 30,000 | ms a receipt is kept past its lease's expiry, the sweep's limit and scan, receipts counted, the cap, the new lease's length in ms; `postgres_route_owners::MAX_ROWS`, `RECEIPT_RETENTION_MS` | 2 | Capacity/relay: no claim of any route, so no outbound mail, while 1,024 claims fall within the hour | the claim's own sweep | `queue::the_route_owner_s_upkeep_is_postgres_s` (3,600,000, 1,024, 1,025, 30,000); sustained: none |
| `route_health_fail` | 16 / 64 / 32 / 16 / 16 / 16 / 32 / 3 / 4 / 5 / 8 / 4 / 5 / 1,024 / 1,024 / 1,024 / 1,024 | health rows counted for a new route and destination, receipts counted, the two caps; `postgres_route_health` | 2 | Capacity/relay: the failure is not recorded | `route_health_retire`; receipts by `route_receipts_expire`, `route_repair_receipt_expire` and with their attempts | `queue::route_health_capacity_is_postgres_s` (1,024); sustained: none |
| `route_health_reset` | 16 / 64 / 32 / 16 / 16 / 16 / 32 / 4 / 1,024 / 1,024 / 1,024 / 1,024 / 3 | as route_health_fail's | 2 | Capacity/relay: the reset is not recorded, and the accepted attempt it would free is kept | as above | none; sustained: none |
| `route_health_repair` | 16 / 64 / 32 / 16 / 32 / 1,024 / 1,024 / 2 | health receipts counted, the cap | 2 | Capacity/owner: an explicit route repair fails | as above | `queue::a_repair_is_held_to_the_receipt_cap` (1,024); sustained: none |
| `route_receipts_expire` | 16 / 64 / 3 / 3 / 3,600,000 / 1,024 / 1,025 | the age in ms past which another route's attempt's receipts go; the sweep's limit and scan over an account's 1,024 health receipts | 1 | the drain of the health receipt cap | n/a | `queue::route_receipt_expiry_deletes_what_postgres_deletes` (3,600,000) |
| `route_repair_receipt_expire` | 16 / 16 / 2 / 2 / 2 / 2 / 2 / 7 | the scan of a repair receipt's newer chain: three rows by the index, two visits each, and the cursor's end | 1 | none: the walk is whole | n/a | `queue::route_receipt_expiry_deletes_what_postgres_deletes` (7) |
| `route_health_retire` | 16 / 64 / 32 / 64 / 32 / 20,001 / 2 / 1,024 | the scan of the route's open submissions, whole at 10,000 queued (`queue_submissions`' ceiling); a retired row's repair receipts deleted | 2 | past the ceiling Budget at every retirement; repair receipts past 1,024 of a retired row stay behind, orphaned (route_health_receipts has no foreign key to route_health); route_repair_receipt_expire takes all but the newest four, which count for good against the account's one 1,024 route_health_receipts cap that route_health_fail, route_health_reset and route_health_repair share ("Category 3") | route_repair_receipt_expire, down to four | none; sustained: none |

### Accounts, devices, configuration, folders, keywords and logs

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `device_create` | 16 / 16 / 32 / 32 / 128 / 32 / 2,592,000,000 / 320 / 321 / 320 / 320 / 256 / 320 / 256 | revoked devices' retention in ms (30 days, `REVOKED_RETENTION_MS`); the sweep's limit and scan; device rows counted and their cap; active devices counted (limit, scan) and their cap; `device_credentials::DEVICE_RECORDS`, `DEVICE_CAPACITY` | 2 | Capacity/owner: no new device | revoked devices 30 days after revocation, at the next creation; the owner revoking a device | `accounts::devices_are_created_as_postgres_creates_them` (2,592,000,000, 320, 321, 256); sustained: none |
| `selection_publish` | 16 / 32 / 16 / 32 / 63 / 1,024 / 1,025 / 1,024 / 1,024 | generations a receipt outlives (`RETAINED_GENERATIONS` 64 less 1); the sweep's limit and scan; receipts counted; the cap; `postgres_selection::MAX_RECEIPTS` | 2 | Capacity/owner: no new configuration | each publish deletes receipts 64 generations old, so at most 64 remain and the cap is unreachable | `accounts::selection_receipts_are_capped_as_postgres_caps_them` (1,024, 1,025); sustained: none |
| `mailbox_create` | 16 / 16 / 1,024 / 256 / 256 | mailboxes counted, the cap; `postgres_mailboxes::MAX_MAILBOXES` | 2 | Capacity/JMAP on Mailbox/set create; receiving files Junk into the Inbox instead | the user destroying a mailbox | `jmap::a_folder_creation_s_guards_refuse_and_apply_nothing` (256); sustained: n/a, the user's own folders |
| `keywords_add`, `keywords_remove` | 16 / 255 / 16 / 256 / 1,024 / 1,024 / 1,024 / 1,280; 16 / 255 / 16 / 256 / 1,024 / 1,024 / 1,024 / 1,280 | 256 emails a call (`MAX_UPDATES`); the memberships of a `$seen` or `$draft` call's emails counted (a let's 1,024 rows) and the cap; the walk of those turning unread or read, its limit and scan (256 emails' 1,023 memberships and 256 probe ends); td-mta fills a call to `fit::KEYWORD_CALL_MEMBERSHIPS` | 1 | none while td-mta fills calls as fit.rs says; otherwise Capacity/JMAP | a smaller call | `counters::a_keyword_call_of_256_emails_walks_within_its_scan` (keywords_add 256, 1,024; keywords_remove 256, 1,024); `counters::a_keyword_call_s_memberships_are_bounded` (keywords_add 1,024; keywords_remove 1,024) |
| `emails_touch`, `memberships_add`, `memberships_remove` | 16 / 16 / 256 / 3 / 2; 16 / 16 / 16 / 256; 16 / 16 / 16 / 256 | 256 emails a call (`MAX_UPDATES`) | 1 | none: td-mta's batches hold at most 256 | n/a | `statements::the_largest_flag_batch_is_one_txn` (emails_touch 256) |
| `mailboxes_touch` | 16 / 16 / 256 / 2 | 256 mailboxes a call (`fit::TOUCH_CALL_MAILBOXES`) | 1 | td-mta makes a further call | n/a | `hard::a_fitting_destroy_s_tree_operations_are_within_a_txn_s` (256); `hard::destroy_fit_sizes_are_the_planner_s` (256); `replica::the_largest_effect_is_one_txn` (256); `statements::the_largest_flag_batch_is_one_txn` (256) |
| `threads_settle` | 16 / 16 / 64 / 2 / 2 / 2 / 3 | 64 threads a call (`fit::SETTLE_CALL_THREADS`) | 1 | td-mta makes a further call | n/a | `hard::a_fitting_destroy_s_tree_operations_are_within_a_txn_s` (64); `hard::destroy_fit_sizes_are_the_planner_s` (64) |
| `blobs_retire` | 16 / 16 / 16 | 16 blobs a call (`fit::RETIRE_CALL_BLOBS`) | 1 | td-mta makes a further call | n/a | `hard::destroy_fit_sizes_are_the_planner_s` (16); `hard::td_mta_s_largest_destroy_is_one_txn` (16) |
| `draft_attachments` | 16 / 16 / 16 / 64 | 64 attachment blobs a draft (`MAX_ATTACHMENTS`) | 1 | a call past it is refused before anything runs | n/a | none |
| `lease_reclaim` | 16 / 16 / 16 | 16 blobs a call | 1 | td-mta makes a further call | n/a | none |
| `email_destroy` | 16 / 16 / 16 / 16 / 16 / 16 / 3 / 3 | 16 emails a call; an email's memberships, keywords and receipt recipients deleted, 16 each; td-mta takes `email_destroy_wide` past them (`fit::DESTROY_*`), and a row left fails the email's delete on its foreign key | 1 | none while td-mta chooses the call as fit.rs says | n/a | `hard::a_destroy_s_bounds_and_guards_refuse_and_apply_nothing` (16); `hard::destroy_fit_sizes_are_the_planner_s` (16); `hard::td_mta_s_largest_destroy_is_one_txn` (16) |
| `email_destroy_wide` | 16 / 16 / 256 / 1,024 / 1,000 / 3 / 3 | memberships, keywords including both flags and receipt recipients deleted per email | 2 | Capacity/JMAP for an oversized email. A leftover row blocks the delete on its foreign key ("Category 3") | the replica leaves room for both flags. Oversized imported data needs repair | `hard::a_destroy_counts_and_removes_all_keywords_after_both_flags` (1,024); `hard::destroy_fit_sizes_are_the_planner_s` (256, 1,024, 1,000); `hard::a_fitting_destroy_s_tree_operations_are_within_a_txn_s` (256, 1,024, 1,000); sustained: n/a |
| `history_retire` | 16 / 256 | accounts whose floor is raised a call | 1 | recovery calls on from the last id raised | n/a | `hard::history_retire_raises_every_floor` (256) |
| `material_bindings_add`, `certificate_bindings_add` | 16 / 64 / 16 / 179; 16 / 64 / 64 / 16 | a login's 179 materials (`inputs::MAX_SLOTS`); its 16 certificates | 1 | none: the configuration holds no more | n/a | none |
| `bindings_clear` | 16 / 716 / 64 | material and certificate bindings deleted: four logins of 179 materials and 16 certificates; a row left is `integrity` | 1 | Capacity/owner: the configuration's publication fails while more bindings exist | n/a: bindings come only from publish_bindings within those bounds | `service::bindings_are_replaced_as_publish_bindings_replaces_them` (716, 64) |
| `acme_claim` | 64 / 32 / 16 / 32,768 / 180,000 / 180,000 | the ACME lease's length in ms, on insert and on a claim | - | refuses nothing: a lease lapsed past it may be claimed by another owner | n/a | `service::acme_claims_are_postgres_s` (180,000) |
| `log_sweep` | 60,000 / 60,000 / 2,592,000,000 / 1,024 | the log's minute window in ms, for its restart and its count; retention in ms (30 days, `RETENTION_MS`); rows past it deleted a sweep | - | refuses nothing: the rest go at the next append | n/a | `service::log_appends_write_what_postgres_writes` (60,000); `service::log_retention_is_postgres_s` (1,024) |
| `log_record` | 64 / 1,024 / 60,000 / 60,000 / 600 / 18,446,744,073,709,551,615 / 600 / 18,446,744,073,709,551,615 / 600 | the minute's window in ms twice; events stored a minute (`PER_MINUTE`); `evicted`'s saturation; the 600 again for `suppressed`, and its saturation; the 600 again for the result; `postgres_logs` | 2 | events past 600 a minute are counted in `suppressed`, not stored | the window restarts each minute | `service::log_appends_write_what_postgres_writes` (60,000, 600, 18,446,744,073,709,551,615); sustained: none |
| `receive_summaries`, `blob_summaries_add`, `summary_put` | 16 / 16 / 16 / 16 / 32 / 16,384 / 4 / 4; 16 / 16 / 32 / 16,384 / 4 / 4; 16 / 16 / 16 / 32 / 16,384 / 4 / 4 | for the first, 16 accounts a delivery's call; a summary's four fields of up to 16 KiB | 1 | the fanout makes a further call | n/a | `service::receive_s_notice_writes_what_write_notice_writes` (receive_summaries 4) |
| `receive_interpretations`, `receive_authentication`, `receive_signature` | 16 / 16 / 16 / 16 / 32 / 32,768 / 32; 16 / 16 / 16 / 9 / 253 / 9 / 253 / 253 / 10 / 4; 16 / 16 / 16 / 9 / 14 / 253 / 253 | 16 accounts a delivery's call | 1 | the fanout makes a further call | n/a | none |

### The replica's commands

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `replica_mailbox_receipts_present` | 16 / 16 / 256 / 768 / 769 | 256 mailboxes a call; mailbox receipts deleted and the scan: the graph's 256, the retained folders' and the dropped mailboxes', 256 each | 1 | none while the replica holds those; past them Budget at every page ("Category 3") | n/a | `replica::a_graph_of_wide_names_is_bounded_by_the_frame` (256); `replica::the_largest_graph_is_one_txn` (256) |
| `replica_mailbox_receipts_absent`, `replica_mailboxes_held` | 16 / 16 / 256; 16 / 16 / 256 | 256 mailboxes a call | 1 | none: a graph holds at most 256 | n/a | none |
| `replica_advance` | 16 / 128 / 153 / 153 / 16,384 / 153 / 1,024 | absent email receipts deleted a page transition | 1 | the rest go at the next transition | n/a | none |
| `replica_email_put` | 16 / 16 / 16 / 16 / 16 / 256 / 256 / 1,024 / 3 / 3 / 2 / 2 / 2 | 256 mailboxes an email; its memberships deleted, then its keywords; any left refuse (`capacity`) | 2 | the replica's publication of that email is refused each time it is sent, for an email holding more than 256 memberships or 1,024 keywords | the replica leaves room for both flags. Oversized imported data needs repair | `replica::the_largest_effect_is_one_txn` (256, 1,024); sustained: n/a |
| `replica_keywords` | 16 / 16 / 255 / 1,022 / 256 | 1,022 keywords per email, leaving two slots for `$seen` and `$flagged` within the 1,024 that deletion and replacement handle. Memberships turn read for `$seen` or `$draft` | 1 | the replica refuses Capacity before sending more | n/a | `replica::an_email_s_keywords_stop_at_1022` (1,022); `replica::the_largest_effect_is_one_txn` (1,022) |
| `replica_email_remove` | 16 / 16 / 16 / 256 / 1,024 / 1,000 / 3 / 3 | an email's memberships, keywords and receipt recipients deleted; a row left fails the email's delete on its foreign key, at every attempt ("Category 3") | 2 | the replica's removal of an email past them fails each time it is sent | as for replica_email_put | none; sustained: n/a |

### Statements whose numbers are widths and codes

These hold no array length and no bound: a row by key, or one row's
write. Each argument is capped by its type's width.

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `account_state`, `device_credential`, `flag_receipt`, `route_owner`, `submission_source`, `account_usage`, `attempt_row`, `mailbox_destroy_state`, `account_bootstrap`, `device_creation`, `device_revocation`, `config_version`, `selection_receipt`, `material`, `blob_read`, `blob_lease`, `interpretation`, `thread_state`, `submission_row`, `mailbox_receipt`, `draft_receipt`, `envelope_submission`, `attempt_body`, `attempt_phase_receipt`, `attempt_rcpt_receipt`, `attempt_command_receipt`, `attempt_acceptance_receipt`, `attempt_refusal_receipt`, `attempt_recovery_receipt`, `attempt_reservation`, `route_active_attempt`, `route_health_state`, `route_health_receipt`, `route_owner_receipt`, `upload_receipt`, `submission_receipt`, `expiry_receipt`, `cancel_receipt`, `cancel_submission`, `acme_profile`, `acme_active`, `service_certificate`, `service_material`, `replica_progress`, `replica_pending`, `replica_email_receipt`, `replica_email`, `replica_blob_identity`, `replica_inventory_upper`, `delivery_body` | 16; 16 / 16; 16 / 16; 16 / 64; 16 / 16; 16; 16 / 16; 16 / 16; 16; 16 / 16; 16 / 16; 16; 16; 16; 16 / 16; 16 / 16; 16 / 16; 16 / 16; 16 / 16; 16 / 16; 16 / 16; 16 / 16 / 64 / 32; 16 / 16 / 64 / 32; 16 / 16; 16 / 16; 16 / 16; 16 / 16; 16 / 16; 16 / 16; 16 / 16; 16 / 64; 16 / 64 / 32; 16 / 16; 16 / 16; 16 / 16; 16 / 16; 16 / 16; 16 / 16; 16 / 16; 64; 64; 64; 16; 16; 16; 16 / 16; 16 / 16; 16 / 16; 16; 16 / 16 / 64 / 32 | reads by key: widths only | 1 | an argument past its width is refused before sending | n/a | none |
| `thread_anchor` | 16 / 1,004 | a Message-ID's 1,004 bytes (`text(1004)`), which keeps the anchor key under `td_db_types::KEY_MAX` | 1 | an argument past its width is refused before sending | n/a | none |
| `route_release`, `mailbox_destroy`, `store_install`, `account_create`, `device_revoke`, `config_version_add`, `material_add`, `draft_create`, `relay_hold`, `attempt_consume`, `recipient_settle`, `route_health_hold`, `upload_publish`, `notice_publish`, `acme_save`, `acme_publish`, `maintenance_enter`, `blob_interpretation_add`, `recovery_release`, `replica_source_bind`, `replica_account_create`, `replica_mailbox_put`, `replica_mailbox_drop`, `replica_blob_add`, `interpretation_put`, `search_put`, `search_drop` | 16 / 64 / 32 / 16 / 16; 16 / 16 / 3; 16; 16 / 16 / 1,024 / 16 / 64; 16 / 16 / 16 / 32; 16 / 32; 16 / 32; 16 / 16 / 16 / 16 / 16 / 32 / 1,004 / 3 / 2 / 2 / 3 / 2 / 2 / 2 / 2; 16 / 64 / 32 / 16 / 16 / 16; 16 / 16 / 400; 16 / 16 / 16 / 4,096 / 4,096 / 2; 16 / 64 / 32; 16 / 16 / 16 / 32 / 3; 16 / 16 / 16 / 16 / 16 / 16 / 32 / 1,004 / 3 / 2 / 4 / 3 / 2 / 2 / 2 / 2 / 3 / 5 / 2; 64 / 16 / 32,768; 64 / 16 / 32,768 / 1,024; 16; 16 / 16 / 32 / 32,768 / 32; 16 / 16 / 2 / 3 / 7; 4,096 / 16; 16 / 16 / 32 / 16,384 / 128 / 153; 16 / 16 / 1,024 / 16 / 64 / 2; 16 / 16 / 3; 16 / 16 / 32; 16 / 16 / 16 / 32 / 32,768 / 32; 16 / 16 / 16 / 32 / 32; 16 / 16 / 16 | one row's write: widths, and codes compared or written | 1 | an argument past its width is refused before sending | n/a | none |

### Queries

A query's limit is a page, or one row past a cap (`N + 1`, so td-mta
sees a set past it); a scan bounds a page's walk; an array is a call's
keys. None refuses, so each is category 1 and at it the page ends,
short or partial.

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `mailbox_list`, `mailbox_count_list`, `receive_mailbox_names` | 16 / 257; 16 / 257; 16 / 256 | an account's 256 mailboxes (`MAX_MAILBOXES`) and, for the first two, a 257th that shows more | 1 | the page ends | n/a | none |
| `emails_changed`, `mailbox_rows`, `destroy_rows` | 16 / 16 / 256 / 256; 16 / 16 / 256 / 256; 16 / 16 / 256 / 256 | a batch's 256 emails (`MAX_UPDATES`) or mailboxes, as the key array and the limit | 1 | the batch is whole | n/a | none |
| `flag_keywords` | 16 / 16 / 256 / 512 | a batch's 256 emails, and their `$seen` and `$flagged` rows, two each | 1 | the batch is whole | n/a | none |
| `email_memberships`, `email_keywords`, `thread_members` | 16 / 16 / 15 / 257 / 15; 16 / 16 / 3 / 1,025 / 3; 16 / 16 / 15 / 257 / 15 | memberships of 15 emails, keywords of three emails or members of 15 threads, each to one past its bound (256, 1,024 or 256) | 1 | td-mta sees a set past its cap | n/a | `hard::a_destroy_detects_an_oversized_import_before_deletion` (email_keywords 1,025) |
| `email_anchors` | 16 / 16 / 256 / 2 / 256 | 256 emails a call; an email's anchors to two, so td-mta sees a second (Integrity) | 1 | as above | n/a | none |
| `email_page_asc`, `email_page_asc_in`, `email_page_desc`, `email_page_desc_tie`, `email_page_desc_in`, `email_page_desc_tie_in` | 16 / 16 / 256 / 4,096; 16 / 16 / 16 / 256 / 4,096; 16 / 256 / 4,096; 16 / 16 / 256 / 4,096; 16 / 16 / 256 / 4,096; 16 / 16 / 16 / 256 / 4,096 | an Email/query page and its walk | 1 | the page ends | n/a | none |
| `email_mailbox_prefixes`, `email_keyword_prefixes` | 16 / 16 / 16 / 9 / 16; 16 / 16 / 16 / 9 / 16 | 16 emails a call; nine values an email, and 16 rows | 1 | td-mta reads the rest with `email_mailboxes_after` and `email_keywords_after` | n/a | `statements::value_prefixes_equal_array_agg` (email_mailbox_prefixes 9; email_keyword_prefixes 9) |
| `email_mailboxes_after`, `email_keywords_after`, `thread_emails` | 16 / 16 / 16 / 257; 16 / 16 / 255 / 257; 16 / 16 / 16 / 257 | a page of 256 values and one more (`MAX_VALUES`, `MAX_THREAD_EMAILS`) | 1 | the page ends | n/a | `jmap::email_values_continue_as_postgres_s` (email_mailboxes_after 257; email_keywords_after 257); `jmap::thread_pages_are_postgres_s` (thread_emails 257) |
| `import_rows` | 16 / 16 / 32 / 256 / 256 | 256 import lookups a call, and their rows | 1 | the call is whole | n/a | none |
| `import_claims` | 16 / 16 / 256 / 1,025 | 256 local objects a call; 1,024 claims and one more | 1 | td-mta refuses Capacity rather than decide on part of the set | n/a | none |
| `search_candidate_blobs` | 16 / 4,096 / 4,096 / 4,096 | candidate blobs a page and its walk | 1 | the page ends | n/a | none |
| `search_candidates`, `search_candidates_in` | 16 / 4,096 / 16 / 64 / 4,096 / 256; 16 / 16 / 4,096 / 16 / 64 / 4,096 / 256 | 16 emails a candidate blob and their walk, then candidates a page and the page's walk | 1 | a blob with 16 emails continues by `search_blob_emails` | n/a | none |
| `search_blob_emails`, `search_blob_emails_in`, `search_unprepared`, `search_unprepared_in` | 16 / 16 / 16 / 256 / 4,096; 16 / 16 / 16 / 16 / 256 / 4,096; 16 / 16 / 256 / 4,096; 16 / 16 / 16 / 256 / 4,096 | a page of 256 and its walk | 1 | the page ends | n/a | none |
| `role_mailboxes` | 16 / 64 / 2 / 257 | an Inbox or Junk and a second one, which td-mta refuses; the walk over 256 mailboxes | 1 | the page ends | n/a | none |
| `submission_due` | 16 / 64 / 32 / 2 / 16 / 64 / 64 / 256 / 256 | the claimable states; a submission's due recipient and its walk, the same in the exists, then 256 submissions a page and their walk | 1 | the page ends | n/a | none |
| `due_recipients`, `envelope_recipients`, `expiry_recipients`, `notice_recipients` | 16 / 16 / 2 / 100 / 1,001; 16 / 16 / 100 / 100; 16 / 16 / 2 / 3 / 7 / 100; 16 / 16 / 100 | 100 recipients a claim: the first's states, limit and walk over 1,000; the others' 100 ordinals or limit | 1 | a further attempt or call | n/a | `hard::a_claim_writes_what_postgres_writes` (due_recipients 2); `lifecycle::an_expiry_publishes_what_postgres_publishes` (expiry_recipients 100); `lifecycle::notice_candidates_and_recipients_are_postgres_s` (notice_recipients 100) |
| `attempt_recipients`, `expiry_reserved` | 16 / 16 / 16 / 2 / 101 / 1,001; 16 / 16 / 16 / 2 / 3 / 101 / 1,001 | 100 recipients and one more, and the walk over 1,000 | 1 | the page ends | n/a | `queue::the_attempt_s_reads_return_postgres_s_rows` (attempt_recipients 1,001) |
| `destroy_blob_emails` | 16 / 16 / 256 / 4,096 | a batch's 256 blobs, and the walk over their emails | 1 | the page ends partial and continues | n/a | `derived::a_destroy_s_shared_blobs_are_postgres_s` (256) |
| `change_page`, `change_history` | 16 / 128; 16 / 128 | a page of 128 changes | 1 | the page ends | n/a | `hard::the_change_log_reads_as_postgres_s` (change_page 128; change_history 128) |
| `device_list` | 16 / 321 | 320 devices (`DEVICE_RECORDS`) and one more | 1 | td-mta answers Capacity | n/a | `accounts::the_device_list_is_postgres_s` (321) |
| `usage_blobs`, `usage_submissions`, `mailbox_roles`, `email_total`, `email_total_in` | 16 / 16 / 4,096; 16 / 16 / 4,096; 16 / 16 / 4,096 / 4,096; 16 / 16 / 4,096; 16 / 16 / 16 / 4,096 / 4,096 | an audit's or a total's page of 4,096, and its walk | 1 | the page ends | n/a | none |
| `audit_blobs`, `audit_emails`, `audit_anchors`, `audit_submissions`, `audit_recipients`, `audit_imports` | 16 / 16 / 256; 16 / 16 / 256; 16 / 1,004 / 16 / 256; 16 / 16 / 256; 16 / 16 / 256; 16 / 16 / 32 / 256 | an audit page of 256 | 1 | the page ends | n/a | `accounts::the_account_audit_reads_what_postgres_reads` (audit_blobs 256); `jmap::the_metadata_audit_reads_what_postgres_reads` (audit_emails 256; audit_anchors 256; audit_submissions 256; audit_recipients 256; audit_imports 256) |
| `audit_receipt_recipients` | 16 / 16 / 1,000 | an email's 1,000 receipt recipients | 1 | the page is whole | n/a | `jmap::the_metadata_audit_reads_what_postgres_reads` (1,000) |
| `audit_memberships`, `audit_keywords`, `audit_threads`, `audit_leases` | 16 / 16 / 16 / 1,024; 16 / 16 / 255 / 1,024; 16 / 16 / 1,024; 16 / 16 / 1,024 | an audit page of 1,024 | 1 | the page ends | n/a | `jmap::the_metadata_audit_reads_what_postgres_reads` (audit_memberships 1,024; audit_keywords 1,024; audit_threads 1,024; audit_leases 1,024) |
| `email_metadata`, `email_authentications` | 16 / 16 / 16 / 16; 16 / 16 / 16 / 16 | 16 emails a call, and their rows | 1 | the call is whole | n/a | `jmap::authentication_reads_are_postgres_s` (email_authentications 16); `jmap::email_metadata_and_bodies_are_postgres_s` (email_metadata 16) |
| `email_signatures` | 16 / 16 / 16 / 64 | 16 emails a call, and four signatures each | 1 | the call is whole | n/a | `jmap::authentication_reads_are_postgres_s` (16, 64) |
| `summary_rows` | 16 / 16 / 16 / 4 / 16 / 32 | 16 blobs a call; four fields a summary, 16 summaries and their walk | 1 | the call is whole | n/a | `jmap::derived_rows_are_postgres_s` (16, 4, 32) |
| `search_descriptors` | 16 / 16 / 16 / 16 / 32 | 16 blobs a call; 16 descriptors and their walk | 1 | the call is whole | n/a | `jmap::derived_rows_are_postgres_s` (16, 32) |
| `submission_page_asc`, `submission_page_desc`, `submission_page_desc_tie` | 16 / 16 / 16 / 1,025; 16 / 16 / 1,025; 16 / 16 / 16 / 1,025 | a page of `MAX_SUBMISSION_PAGE` 1,024 and one more | 1 | the page ends | n/a | none |
| `filing_keywords` | 16 / 16 / 2 | two keywords | 1 | the call is whole | n/a | none |
| `abandoned_attempts` | 16 / 1,024 / 2,049 | 1,024 attempts and the walk over them | 1 | the page ends | n/a | none |
| `route_health_keys`, `route_reserved`, `route_receipt_operations` | 16 / 1,025; 16 / 4 / 1,025 / 1,025; 16 / 1,025 | an account's 1,024 health keys, reservations or receipts and one more | 1 | the page ends | n/a | `queue::route_reads_return_postgres_s_rows` (route_reserved 1,025) |
| `expired_leases` | 16 / 64 | the oldest 64 expired leases | 1 | a later call takes the rest | n/a | `lifecycle::expired_leases_are_the_oldest_64` (64) |
| `expiry_candidates`, `expiry_candidates_tie` | 16 / 64 / 32 / 2 / 3 / 7 / 65 / 16,384; 16 / 64 / 32 / 16 / 2 / 3 / 7 / 65 / 16,384 | 64 submissions and one more, and the walk | 1 | the page ends | n/a | none |
| `expiry_subset` | 16 / 16 / 1,025 | the walk over the account's final reservations, 1,024 at most (`attempt_reserve`'s cap), for the first of the submission's | 1 | the page ends | n/a | none |
| `cancel_recipients` | 16 / 16 / 1,001 | a submission's 1,000 recipients and one more | 1 | the page is whole | n/a | none |
| `retention_candidates` | 16 / 4 / 3 / 129 / 64 / 101 | the walk of a candidate's attempts; 64 candidates a page and their walk | 1 | the page ends partial and continues | n/a | `lifecycle::retention_candidates_are_postgres_s` (64) |
| `submission_attempt_ids` | 16 / 16 / 1,024 | 1,024 attempts a submission | 1 | the page is whole | n/a | none |
| `notice_candidates` | 16 / 16 / 64 / 10,001 | 64 candidates a page, and the walk over 10,000 queued submissions | 1 | the page ends | n/a | `lifecycle::notice_candidates_and_recipients_are_postgres_s` (64) |
| `route_open_submission` | 16 / 64 / 32 / 20,001 | the walk over 10,000 queued submissions | 1 | the page ends partial and continues | n/a | none |
| `acme_slots`, `acme_generations`, `service_certificate_generations` | 16; 17; 17 | 16 ACME slots, and 16 generations and one more | 1 | the page is whole | n/a | `service::acme_claims_are_postgres_s` (acme_slots 16) |
| `log_page` | 100 | a page of 100 events | 1 | the page ends | n/a | `service::log_pages_are_postgres_s` (100) |
| `recovery_active_devices`, `recovery_accounts`, `recovery_pending` | 4,096; 16 / 4,096; 16 / 16 / 2 / 3 / 7 / 4,096 | recovery_active_devices: a walk of 4,096 devices for one unrevoked (`limit 1 scan 4096`); the others: a recovery page of 4,096 | 1 | the page ends | n/a | `recovery::the_release_s_reads_continue_past_their_pages` (recovery_pending 4,096) |
| `capacity_accounts` | 17 | 16 accounts and one more | 1 | the page ends | n/a | `recovery::the_store_counts_are_postgres_s` (17) |
| `capacity_upload_receipts`, `capacity_draft_receipts`, `capacity_submission_receipts`, `capacity_flag_receipts`, `capacity_mailbox_create_receipts`, `capacity_cancel_receipts`, `capacity_route_owner_receipts`, `capacity_expiry_receipts` | 16 / 1,025 / 4,096; 16 / 1,025 / 4,096; 16 / 1,025 / 4,096; 16 / 1,025 / 4,096; 16 / 1,025 / 4,096; 16 / 1,025 / 4,096; 16 / 1,025 / 4,096; 16 / 1,025 / 4,096 | a ledger's live receipts counted to its cap and one more, and the walk | 1 | the count stops one past the cap | n/a | `recovery::the_ledgers_live_counts_are_postgres_s` (capacity_upload_receipts 1,025; capacity_draft_receipts 1,025; capacity_submission_receipts 1,025; capacity_flag_receipts 1,025; capacity_mailbox_create_receipts 1,025; capacity_cancel_receipts 1,025; capacity_route_owner_receipts 1,025; capacity_expiry_receipts 1,025) |
| `capacity_mailboxes`, `capacity_attempts`, `capacity_route_owners`, `capacity_reservations`, `capacity_phase_receipts`, `capacity_rcpt_receipts`, `capacity_command_receipts`, `capacity_acceptance_receipts`, `capacity_refusal_receipts`, `capacity_recovery_receipts` | 16 / 257; 16 / 1,025; 16 / 1,025; 16 / 1,025; 16 / 2,049; 16 / 1,025; 16 / 1,025; 16 / 1,025; 16 / 1,025; 16 / 1,025 | an account's rows counted to their cap and one more | 1 | as above | n/a | `recovery::the_account_counts_are_postgres_s` (capacity_mailboxes 257; capacity_attempts 1,025; capacity_route_owners 1,025; capacity_reservations 1,025; capacity_phase_receipts 2,049; capacity_rcpt_receipts 1,025; capacity_command_receipts 1,025; capacity_acceptance_receipts 1,025; capacity_refusal_receipts 1,025; capacity_recovery_receipts 1,025) |
| `capacity_devices`, `capacity_active_devices` | 16 / 321 / 4,096; 16 / 257 / 4,096 | devices counted to their caps and one more, and the walk | 1 | as above | n/a | `recovery::the_device_counts_are_postgres_s` (capacity_devices 321; capacity_active_devices 257) |
| `capacity_selection_receipts`, `capacity_log_slots` | 1,025; 4,096 | selection receipts to 1,024 and one more; the log's slots a page | 1 | as above | n/a | `recovery::the_store_counts_are_postgres_s` (capacity_selection_receipts 1,025; capacity_log_slots 4,096) |
| `replica_local_emails` | 16 / 16 / 1,024 / 16 | 1,024 ids a call; 16 emails | 1 | the call is whole | n/a | `replica::local_work_is_select_local_work` (16, 1,024) |
| `replica_mailboxes`, `replica_inventory_page` | 16 / 257; 16 / 16 / 16 / 257 / 4,096 | 256 mailboxes or emails and one more (and the inventory's walk) | 1 | the page ends | n/a | `replica::the_inventory_pages_are_postgres_s` (replica_inventory_page 257) |
| `replica_mailbox_receipts` | 16 / 16 / 1,024 | 1,024 mailbox receipts | 1 | the page ends | n/a | none |
| `blob_scrub_page` | 16 / 16 / 16 / 16 / 257 | 256 blobs and one more | 1 | the page ends | n/a | `derived::the_scrub_pages_are_postgres_s` (257) |
| `backfill_blobs`, `search_prepare_blobs` | 16 / 16 / 17 / 4,096; 16 / 16 / 16 / 16 / 17 / 4,096 | 16 blobs and one more, and the walk | 1 | the page ends | n/a | `derived::the_backfill_pages_are_postgres_s` (backfill_blobs 17); `derived::the_search_preparation_pages_are_postgres_s` (search_prepare_blobs 17) |

## fit.rs

td-mta refuses a flag batch or a destroy Capacity/JMAP before sending
when its counts, read in the snapshot, pass a Txn's bounds; a batch is
never split over Txns. JMAP's `maxObjectsInSet` (256) does not reveal
this: a batch within it can be refused, and the client cannot know how
much smaller to retry. The fit does not count queued foreign key
checks (`td_db_server::exec::FK_CHECKS`).

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `fit::TXN_ROW_WRITES` | 8,192 | td-db's row writes a Txn | 1 | Capacity/JMAP on a too-large Email/set or destroy | a smaller batch | `statements::a_flag_batch_fits_one_txn_by_its_memberships` |
| `fit::TXN_CALLS` | 520 | td-db's calls a Txn | 1 | as above | a smaller batch | `statements::the_largest_flag_batch_is_one_txn` |
| `fit::TXN_BLOB_CHANGES` | 1,024 | td-db's blob changes a Txn | 1 | as above | a smaller destroy | `hard::destroy_fit_sizes_are_the_planner_s` |
| `fit::KEYWORD_CALL_MEMBERSHIPS` | 1,023 | memberships a `$seen`/`$draft` call, under `keywords_add`'s 1,024 | 1 | a further call, no refusal | n/a | none |
| `fit::RECEIPT_ROWS` | 1,025 | flag_receipt_add's insert and the 1,024 its sweep may delete | 1 | counted against the 8,192 | n/a | `hard::destroy_fit_sizes_are_the_planner_s` |
| `fit::DESTROY_EMAILS` | 256 | Email/destroy's ids (`postgres_email_set::MAX_UPDATES`, advertised as `maxObjectsInSet`) | 1 | `requestTooLarge` before storage | a smaller batch | `hard::a_fitting_destroy_s_tree_operations_are_within_a_txn_s` |
| `fit::DESTROY_MAILBOXES` | 256 | mailboxes an account (`postgres_mailboxes::MAX_MAILBOXES`) | 1 | an input to the fit; the cap itself is `mailbox_create`'s | n/a | `hard::a_fitting_destroy_s_tree_operations_are_within_a_txn_s` |
| `fit::DESTROY_CALL_EMAILS`, `fit::DESTROY_MEMBERSHIPS`, `fit::DESTROY_KEYWORDS`, `fit::DESTROY_RECIPIENTS` | 16; 16; 16; 16 | an `email_destroy` call's emails, and an email's rows past which it takes an `email_destroy_wide` call | 1 | shapes calls, no refusal | n/a | `hard::destroy_fit_sizes_are_the_planner_s` (`DESTROY_CALL_EMAILS`, `DESTROY_MEMBERSHIPS`, `DESTROY_KEYWORDS`, `DESTROY_RECIPIENTS`) |
| `fit::TOUCH_CALL_MAILBOXES` | 256 | mailboxes a `mailboxes_touch` call | 1 | shapes calls | n/a | `hard::destroy_fit_sizes_are_the_planner_s` |
| `fit::SETTLE_CALL_THREADS` | 64 | threads a `threads_settle` call | 1 | shapes calls | n/a | `hard::destroy_fit_sizes_are_the_planner_s` |
| `fit::RETIRE_CALL_BLOBS` | 16 | blobs a `blobs_retire` call | 1 | shapes calls | n/a | `hard::destroy_fit_sizes_are_the_planner_s` |
| `fit::EMAIL_CASCADE_ROWS` | 5 | an email's cascaded rows (1 + 4) | 1 | a count of mail.tdb's cascades, not a cap | n/a | `hard::destroy_fit_sizes_are_the_planner_s` |
| `fit::BLOB_CASCADE_ROWS` | 7 | a retired blob's cascaded rows (1 + 4 + 1 + 1) | 1 | a count, not a cap | n/a | `hard::destroy_fit_sizes_are_the_planner_s` |
| `fit::BLOB_CHANGES` | 4 | blob changes a retired blob | 1 | a count, not a cap | n/a | `hard::destroy_fit_sizes_are_the_planner_s` |

## td-db and td-db-server

The limits of td-db DESIGN.md §18 a td-mta request can reach. A
statement's own bounds (its `limit`, `scan`, row writes and visits)
are planned when the schema is created, so a schema that plans holds
them; they bind at run time only through the accumulating state the
statements above cap ("Category 3").

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `td_db_client::wire::CALLS_MAX`, `td_db::receipt::MAX_STATEMENTS` | 520; 520 | calls a Txn, statements its receipt lists | 1 | the client does not encode the Txn | fit.rs keeps td-mta under it | none |
| `td_db_types::KEY_MAX`, `td_db_types::ROW_MAX` | 1,120; 64 KiB | an encoded key's bytes, and a row value's | 1 | the schema does not plan a table whose key or row could pass them; mail.tdb's widths are chosen under them (`thread_anchors`' Message-ID, hashed `imports`, split `blob_summary_fields`) | n/a | none |
| `td_db::txn::MAX_ROW_WRITES` | 8,192 | row writes a Txn | 1 | Budget, nothing applied | fit.rs keeps flag batches and destroys under it | td-db `every_program_bound_holds_at_and_one_past`; `hard::the_largest_fitting_destroy_commits` |
| `td_db_plan::ROW_WRITES_MAX` | 4,096 | row writes a statement | 1 | the schema does not plan | n/a | none |
| `td_db::txn::MAX_VISITS`, `td_db_plan::VISITS_MAX` | 65,536; 65,536 | row visits a Txn and a statement | 1 | Budget | a smaller batch | none |
| `td_db::engine::MAX_TXN_OPS`, `td_db_plan::TREE_OPS_MAX` | 32,768; 32,768 | tree operations a Txn | 1 | Budget | a smaller batch | none |
| `td_db::log::MAX_TXN_PAYLOAD`, `td_db_plan::LOG_MAX` | 4 MiB; 4 MiB | log payload a Txn | 1 | Budget | a smaller batch | td-db `every_program_bound_holds_at_and_one_past` (`MAX_TXN_PAYLOAD`) |
| `td_db::log::MAX_PAYLOAD` | 8 MiB | log payload a group | 1 | the writer starts another group; one Txn, at most 4 MiB, always fits | n/a | none |
| `td_db::blob::MAX_BLOB_CHANGES`, `td_db_plan::BLOB_CHANGES_MAX` | 1,024; 1,024 | blob changes a Txn | 1 | Budget | fit.rs keeps destroys under it | td-db `every_program_bound_holds_at_and_one_past` (`MAX_BLOB_CHANGES`) |
| `td_db_server::exec::FK_CHECKS`, `td_db_server::exec::FK_BYTES` | 16,384; 512 KiB | foreign key checks a Txn queues, distinct ones once, and their bytes | 1 | Budget, deterministic | a smaller batch; fit.rs does not count them | none |
| `td_db::txn::MAX_READS` | 256 | storage reads a Txn's send | 3 | Budget, not applied. A send's pins go when it returns, so a resend hits the pages earlier sends loaded that are still cached (td-db DESIGN.md §12). A Txn of P distinct pages, P at most txn_pages (below): with none of its pages evicted between sends it commits by its ceil(P/256)th send; with e < 256 evicted between two sends it still gains 256 - e pages a send and commits, taking more sends; with e >= 256 between every two sends it never progresses, Budget at every send ("Category 3") | resending, while other work evicts fewer than 256 of its pages between sends | td-db `a_program_past_the_frames_is_refused_not_resent_for_ever` (256) |
| Distinct pages a Txn's program reaches (td-db's Cache::txn_pages, sent in Ready's txn_pages) | half the cache frames: 4,096 at 8,192, 512 at 1,024 | pages a run pins, the directory's and overflow pages included | 1 | `Aborted(Footprint, call)` at the page past them, before it is read, at every send that reaches it: deterministic and distinct from Budget, so it ends the resends ("Category 3") | a smaller request, or a larger cache | td-db `a_program_past_the_frames_is_refused_not_resent_for_ever` (the half) |
| `td_db_client::wire::TXN_PAGES_MAX` | 2,097,152 | the most txn_pages a Ready may carry, half the server's most cache frames (4,194,304) | 1 | the client refuses a Ready past it as malformed | n/a | none |
| `td_db::txn::MAX_CURSORS` | 16 | cursors a Txn holds open | 1 | Budget | n/a; td-mta's statements open fewer | none |
| `td_db::log::MAX_RESULT`, `td_db_client::wire::RESULT_MAX` | 16 KiB; 16 KiB | a Txn's result | 1 | Budget | statements return less (`attempt_claim` returns a sequence, not addresses) | none |
| `td_db_client::wire::FRAME_MAX` | 256 KiB | a frame | 1 | the client does not encode the request | td-mta's fit; the replica's largest change (`replica::a_graph_of_wide_names_is_bounded_by_the_frame`) | none |
| `td_db_client::wire::BLOB_DATA_MAX`, `td_db::blob::MAX_READ` | 64 KiB; 256 KiB | blob data an upload frame, and a `BlobRead` | 1 | the client chunks uploads and reads | n/a | none |
| `td_db_client::schema::ARRAY_MAX`, `td_db_client::schema::LET_ROWS`, `td_db_client::schema::LIMIT_MAX`, `td_db_client::schema::SCAN_MAX`, `td_db_client::schema::CASCADE_MAX`, `td_db_client::schema::PARAMS` | 1,024; 1,024; 4,096; 65,536; 4,096; 32 | array elements, `let` rows, `limit`, `scan`, cascade children, parameters | 1 | the schema does not plan; an argument past its array bound is refused before anything runs | n/a | `counters::a_keyword_call_s_memberships_are_bounded` (`LET_ROWS`) |
| `td_db_plan::PROBES_MAX` | 1,024 | probes a lookup | 1 | the schema does not plan | n/a | none |
| `td_db_plan::WORK_MAX` | 256 KiB | a statement's working memory | 1 | the schema does not plan | n/a | none |
| `td_db_plan::QUERY_READS` | 4,096 | storage reads a query page | 1 | the page ends partial with a continuation | the next page | none |
| `td_db::blob::DEFAULT_BLOB_MAX`, `td_db_server::config::Config.blob_max`, `td_db::blob::BLOB_MAX_CEILING`, `td_db_client::wire::BLOB_MAX` | 64 MiB; 64 MiB; 1 GiB; 1 GiB | a blob's size, by default and at most | 1 | the upload is refused | a configured larger `blob_max` | none |
| `td_db::blob::MAX_RUNS` | 64 | extents a blob's upload may take | 3 | Busy `free space too fragmented`, which records no growth (DESIGN.md §16): it clears only when frees leave a larger run | checkpoints freeing adjacent blocks; nothing bounds when | none; the case that never clears: none |
| `td_db::freeset::RELEASE_RUNS` | 65,536 | runs the release queue holds | 3 | Busy for a Txn whose lost blobs' extents need more, each time it runs ("Category 3") | nothing for that Txn | none |
| `td_db::freeset::GROUP_ALLOCS` | 65,536 | blocks one writer group may allocate | 3 | the affected Txn alone receives Busy `group allocations`. If it exceeds the bound alone, retrying never helps ("Category 3") | a smaller Txn | none |
| `td_db::engine::RESERVE_MAX` | 335,544 | the largest space reserve in blocks, 2% of the grid (2.56 GiB), held back from ordinary writes | 2 | Space for writes while free space is under the reserve | deletes, checkpoints, growth | td-db `space_reserve_breakpoints`; sustained: none |
| `td_db::log::MAX_COUNT`, `td_db_server::server::writer::GROUP` | 64; 64 | Txns a log entry holds, and the writer's group | 1 | the writer starts another group | n/a | none |
| `td_db_client::wire::ROWS_MAX` | 65,536 | rows a query page yields at most | 1 | the page ends | the next page | none |
| `td_db::blob::MAX_UPLOADS`, `td_db_server::config::UPLOADS_PER_CONNECTION`, `td_db_server::config::UPLOADS_PER_ROLE`, `td_db::blob::MAX_RESERVED` | 16; 2; 4; 2 GiB | uploads in progress store-wide, a connection's, a role's by default, their reserved bytes | 2 | Busy for the next upload | an upload's end or its deadline | td-db-server `uploads_are_bounded_by_grant_connection_and_role` (`MAX_UPLOADS`, `UPLOADS_PER_CONNECTION`); sustained: none |
| `td_db::blob::MAX_UPLOAD_MS`, `td_db_client::wire::UPLOAD_TIMEOUT_MAX_MS`, `td_db_server::config::Config.upload_timeout_ms` | 3,600,000; 3,600,000; 300,000 | an upload's deadline in ms: at most, and as served by default | 1 | the upload is abandoned | a new upload | none |
| `td_db::receipt::DAY_MS`, `td_db::receipt::GRACE_MS`, `td_db::receipt::MAINTENANCE_RECEIPTS` | 86,400,000; 3,600,000; 1,024 | an operation's lifetime in ms, how long its receipt outlives its expiry, receipts a maintenance step deletes | 2 | engine receipts accumulate to the Txns of the expiry td-mta chooses plus an hour; at the store's size, Space for every write | maintenance in expiry order, a step a second or back to back while more remain | none; sustained: none |
| `td_db_plan::TRIGRAM_MERGE_ABOVE`, `td_db_plan::TRIGRAM_PENDING_CAP` | 256; 1,024 | pending trigram rows past which merges run, and at which inserts refuse | 2 | Busy for `search_put`, search preparation and its backfill; new mail is not found by search until merges catch up ("Category 3") | merge steps between client groups | td-db-server `the_cap_refuses_at_1024_until_a_merge` (`TRIGRAM_MERGE_ABOVE`, `TRIGRAM_PENDING_CAP`); sustained: none |
| `td_db_server::exec::write::TRIGRAMS_MAX` | 65,536 | trigrams indexed a row | 1 | the row is `overflow`, found by scan rather than its postings | n/a | td-db-server `an_empty_body_a_full_set_and_an_overflow` |
| `td_db_server::config::Config.statement_deadline_ms`, `td_db_client::wire::STATEMENT_DEADLINE_MAX_MS`, `td_db_client::wire::TXN_DEADLINE_MAX_MS`, `td_db_client::wire::WAIT_MAX_MS` | 5,000; 30,000; 10,000; 30,000 | a statement's deadline by default and at most, a Txn's at most, a `Wait`'s at most, in ms | 1 | a page or Txn ends Deadline (a Txn's is unknown, resolved by its receipt) | a retry | none |
| `td_db::db::DEFAULT_SNAPSHOT_MAX_MS`, `td_db_server::config::Config.snapshot_max_ms`, `td_db_client::wire::SNAPSHOT_AGE_MAX_MS`, `td_db_server::server::SNAPSHOT_IDLE` | 30,000; 30,000; 300,000; 10,000 | a snapshot's age in ms, by default and at most; ms a connection may idle inside one | 1 | past its age Busy `snapshot expired`, and td-mta reads again; idle past 10 s the server closes the connection | a new snapshot, or a new connection | none |
| `td_db_server::server::HANDLES` | 1,024 | distinct blob handles a connection's snapshot remembers from its queries' rows, for `BlobRead` | 3 | nothing at the query: a 1,025th handle is silently not recorded, and its `BlobRead` answers `Invalid`, as for a handle never given ("Category 3") | a new snapshot that reads fewer | none |
| `td_db_server::config::Config.connections`, `td_db_server::config::CONNECTIONS_MAX`, `td_db_server::server::serve::READERS_PER_SLOT`, `td_db::db::MAX_READERS` | 128; 508; 2; 1,024 | connections by default and at most; readers, two a connection slot and four more, 1,024 in all | 2 | Busy at connect at a role's quota or when its reserve is used and the shared pool is full. The server reserves enough readers for every admitted slot | a connection closing; idle ones close after the role's idle time | none; sustained: none |
| `td_db_server::config::Role.idle_ms`, `td_db_server::config::Config.write_timeout_ms` | 60,000; 10,000 | ms a role's connection may idle, and a write to a client may take | 1 | the server closes the connection; td-mta connects again | a new connection | none |
| `td_db_server::server::conn::HELD_WRITE` | 1,000 | ms per Rows frame sent while holding an executor, or the configured write timeout if shorter | 1 | the server closes the connection | a new connection | none |
| `td_db_server::config::EXECUTORS_DEFAULT`, `td_db_server::server::EXEC_WAIT` | 16; 100 | executors the connections' queries share; ms a query waits for one | 2 | a query finding none free waits at most 100 ms, within its deadline, then Busy: shared, so one client's queries refuse another's | an executor given back | none; sustained: none |
| `td_db::cache::MIN_FRAMES`, `td_db::cache::DEFAULT_FRAMES`, `td_db_server::config::Config.cache_frames` | 1,024; 8,192; 8,192 | cache frames at least and by default (64 MiB) | 3 | half of them bound two things: a Txn program's distinct pages read, refused `Aborted(Footprint, call)` deterministically (above), and its unsealed pages written, with those its group holds, refused Busy (`BUSY_TXN_CACHE`) at every run when it needs more than half alone ("Category 3", Busy that never clears) | a larger cache | none |
| `td_db::layout::DEFAULT_STORE`, `td_db_server::config::MAX_SIZE_DEFAULT`, `td_db_server::config::GROW_STEP_DEFAULT`, `td_db::layout::MAX_STORE`, `td_db::layout::DEFAULT_LOG` | 8 GiB; 64 GiB; 1 GiB; 1,024 GiB; 256 MiB | a store file's size by default, grown to `max-size` in steps, never past 1 TiB however `max-size` is raised; its log area, the ring half of it | 2 | Space, or a full log refusing a Txn unrun | checkpoints free the ring; growth or an operator frees space | none; sustained: none |

## PostgreSQL-era td-mta caps the port carries

PostgreSQL's `deletion::apply_ids` still refuses more than 256
keywords on one email. The td-db port counts up to 1,025 to detect
an overflow and deletes up to 1,024 in `email_destroy_wide`.

The caps above name their PostgreSQL source. These others bound what
td-mta sends, outside any statement. Their numbers are td-mta's own
constants, which this ratchet does not read and the mutation check did
not change, so their Test cells cite nothing:

| Cap | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| Email/set and Email/destroy objects | 256 | `postgres_email_set::MAX_UPDATES`; advertised `maxObjectsInSet` | 1 | the method refuses before storage | a smaller request | not mutated here |
| Recipients a submission | 1,000 | `format::row::MAX_RECIPIENTS`; `receive_deliver` takes 1,000 a delivery | 1 | `tooManyRecipients` with `maxRecipients` | fewer recipients | not mutated here |
| Recipients a claim | 100 | publish_inner's; `attempt_claim`'s `ordinals` | 1 | a further attempt, no refusal | n/a | not mutated here |
| Retention batch | 64 / 2,048 / 64 MiB | submissions, recipients and bytes a pass; `postgres_submission_retention` | 1 | a later retention pass takes the rest | n/a | not mutated here |
| Queue submissions an account | 10,000 | the configured `queue_submissions`' ceiling (`limits.rs`), which `route_health_retire`'s `scan 20001`, `route_open_submission`'s `scan 20001` and `notice_candidates`' `scan 10001` rely on | 2 | `overQuota` on EmailSubmission/set create | delivery or bounce of queued mail | not mutated here |
| Application log | 65,536 / 600 / 30 days | ring slots, events a minute, retention; `postgres_logs` | 2 | events past 600 a minute are counted in `suppressed`, not stored | the ring overwrites; the window restarts each minute | not mutated here; sustained: none |

## Category 3

- **Budget at every send, fixed.** A Txn whose program read more
  distinct pages than the cache held aborted Budget on its 256
  storage reads at every send: the clock evicted its first pages to
  load its last. td-db now pins every page a run reaches and refuses
  the page past half the frames `Aborted(Footprint, call)` (td-db
  DESIGN.md §12, the resend contract), so a Txn commits within
  ceil(P/256) sends or is refused deterministically, 16 sends at most
  at the default cache. What remains is load: pages are unpinned
  between sends, and a Txn whose pages other work evicts faster than
  256 a send does not progress; td-db does not pin across sends. The
  facade, not yet written, must bound its Budget resends (the load
  harness allows 16) and must treat Footprint as final.
- **Budget that is not about reads.** Visits, row writes, tree
  operations, log payload, a result past 16 KiB (`MAX_RESULT`), cursors,
  blob changes and queued foreign key checks (16,384 checks or 512 KiB)
  past their bounds also answer `Aborted(Budget, call)`,
  deterministically. A facade that resends on Budget so that reads
  converge loops on these. td-mta must bound its resends, or td-db must
  answer the two differently.
- **Busy that never clears.** A Txn losing the last reference to blobs
  whose extents exceed the release queue's 65,536 runs, or whose
  unsealed pages written need more than half the cache frames
  (`BUSY_TXN_CACHE`), is refused Busy each time it runs (DESIGN.md §12),
  as is one whose group needs more than 65,536 new blocks
  (`GROUP_ALLOCS`, `Busy("group allocations")`) when it runs alone; an
  upload needing more than 64 extents of a fragmented store is refused
  Busy and records no growth. Busy is the client's retry.
- **Trigram merges that cannot finish.** Search-row inserts answer Busy
  while 1,024 rows pend and only merge steps drain them; a merge step
  that cannot commit leaves search preparation Busy for good.
- **A blob handle dropped without a refusal.** A connection's snapshot
  remembers 1,024 distinct blob handles (`HANDLES`); the query that
  returns a 1,025th succeeds, the handle is not recorded, and its
  `BlobRead` answers `Invalid`, which a client cannot tell from a
  handle never given. A read that returns more than 1,024 bodies'
  handles in one snapshot before reading them fails so at every
  attempt. `audit_blobs`' comment puts one in a snapshot: the account
  audit pages an account's blobs with their bodies in the snapshot
  that read `account_state`, so an account with more than 1,024 blobs
  reaches it unless td-mta's facade opens a new snapshot first; a
  search that reads more candidates' `fields` (`search_descriptors`)
  in one snapshot would too. td-db-server answering the query with a
  refusal naming the cap, or remembering every handle a snapshot
  returned, would make it a category 1 refusal.
- **Scans whose bound rests on a cap.** A command walking past its
  `scan` aborts Budget at every send. These hold only while the cap
  under them holds; rows past it, from an import, a restore or a
  raised configuration ceiling, make the statement fail at every
  publication of its kind:
  - the receipt sweeps, `limit 1024 scan 1025` over the account's
    prefix (the six HTTP ledgers, `route_owner_receipt_add`,
    `attempt_reserve`, `expiry_receipt_add`), resting on their caps;
  - `route_receipts_expire` (1,025), on 1,024 health receipts;
  - `selection_publish`'s sweep (1,025), on its 1,024 receipts;
  - `device_create`'s sweep and active count (321, 320), on its 320
    rows;
  - `route_reclaim` and `route_owners_retire` (1,025), on 1,024 route
    owners;
  - `attempt_phase_receipt_add`'s counts and `attempts_reclaim` (2,049),
    on 1,024 attempts;
  - `recovery_account` (1,025), on the attempt and owner caps;
  - `replica_mailbox_receipts_present` (769), on the replica's mailbox
    receipts, at most 768 (256 each of the graph, the retained and the
    dropped mailboxes);
  - `route_health_retire` (20,001), on 10,000 queued submissions.

  A capped delete with a check or a foreign key after it fails the
  same way when rows pass its `limit`: `bindings_clear`'s 716 and 64
  (on four logins' slots, `require none`); `replica_email_put`'s 256
  memberships and 1,024 keywords (`require none`); and the deletes
  before `delete from emails` in `email_destroy_wide` (256 memberships,
  1,024 keywords, one anchor, 1,000 receipt recipients) and
  `replica_email_remove` (256 memberships, 1,024 keywords, one anchor,
  1,000 receipt recipients), whose leftovers keep the email's foreign
  keys (memberships, keywords, thread_anchors and
  smtp_receipt_recipients reference emails without a cascade).

  The `scan 1001` walks over a submission's recipients
  (`submission_cancel`, `cancel_receipt_add`, `attempt_settle`,
  `release_canceled`, `submission_expire`, `recovery_quarantine`) are
  not of this list: mail.tdb's `check (ordinal <= 999)` and primary
  key hold every submission, an imported or restored one included, to
  1,000 recipients, so the walks are whole while the check stands.

  The queries `route_open_submission` (20,001) and `notice_candidates`
  (10,001) rest on the same 10,000; a query past its scan ends its
  page partial and continues, so they slow rather than fail.
- **Rows orphaned by a capped delete.** Where a capped delete removes a
  parent's children, no check follows and the children have no foreign
  key to the parent, rows past the `limit` are not refused: the parent
  goes and they stay behind, silently, a category 2 leak counted
  against their ledger's cap. Every capped delete or update of
  statements.tdb was read for this; four commands remove a parent:
  - `submission_retire` deletes 1,024 each of a submission's
    submission, cancel and expiry receipts, then the submission; the
    three tables reference only `accounts`. Orphans count against
    their ledger's cap until its age sweep (60 s, or an hour for
    expiry receipts) takes them, which it can only while the account
    holds at most 1,025 of the table's rows: past the cap, the sweep's
    scan aborts first (above).
  - `route_health_retire` deletes 1,024 repair receipts of a retired
    route_health row; `route_health_receipts` references only
    `accounts`. `route_repair_receipt_expire` takes those its snapshot
    finds past their route and destination's newest four, and the
    four left count for good against the account's one 1,024 cap on
    `route_health_receipts`, which `route_health_fail` and
    `route_health_reset` on the relay path share with
    `route_health_repair`.
  - `attempts_reclaim` and `attempts_retire` delete one recovery
    receipt an attempt (`limit 1`; a recovery commits at most once an
    attempt), then the attempt; `attempt_recovery_receipts` references
    only `accounts` and has no age sweep, so a second receipt of an
    attempt counts against `attempt_recovery_receipt_add`'s cap for
    good.

  Each rests on the cap above it; an import or restore past it leaks.
  A check after the delete (`require none`, as `recovery_account`
  does) would turn each into a refusal; a foreign key with a cascade
  would delete them.
