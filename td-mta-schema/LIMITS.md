# td-mta's limits on td-db

Every fixed number on td-mta's storage path through td-db has a row
here: every number of `statements.tdb`'s queries and commands, the
constants of `src/fit.rs` and `src/write.rs`, the operation expiry, the
td-db and td-db-server limits a td-mta request can reach, and td-mta's
own caps on what it sends. A number not listed is a defect in this
document. `src/tests/limits.rs` checks each statement holding a number,
each constant of fit.rs and write.rs, the operation expiry and each
td-db limit it knows. Each must have exactly one row stating its values.
Every name a row gives must be one of them.

## How to read a row

The first column names what a row covers, in backticks:

- a query or command of `statements.tdb` by its name;
- a constant of fit.rs as `fit::NAME`, one of write.rs as `write::NAME`,
  the operation expiry by its Rust path;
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
   removed. A boundary test alone does not meet this bar.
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
- **Handles** refuses a query page that would exceed the snapshot's
  distinct blob handle limit.
- **Budget**, **ReadBudget**, **Footprint**, **Busy**, **Space**: td-db's own
  outcomes (td-db DESIGN.md §12, §16). The client classifies `Busy`
  as retry and aborted budgets and `Footprint` as not applied.
  td-mta treats Budget, Footprint and Handles as Capacity, and Busy,
  Space and ReadBudget as failures that pass: a JMAP method fails
  `serverUnavailable`, an upload answers HTTP 503 and receiving 451.
  It first asks a busy store again, for a transaction and for the start
  of an upload, until the job's time is over. A second upload beside the
  first waits ten seconds: jobs that each keep one could else wait for
  each other.

"Test" names a test only where mutation shows that it drives the number.
In a scratch copy, every occurrence of the number in the statement that
bounds something (after `limit`, `scan`, a comparison or `+ - *`, as an
array's length, or before a comparison) becomes one more and, separately,
one less, and the cited test runs on the mutated schema each time. A
direction counts only if the schema still parses and plans, and the cite
stands if the test fails in either; the cell lists the numbers that
stand. A constant's cite is checked the same way on its definition in a
scratch copy of its crate, a direction counting only if it still builds
(`CALLS_MAX` and `MAX_STATEMENTS` are asserted equal at compile time, so
neither can move alone). A row without a cite that stands says "none", a
gap. td-mta's own caps have no mutation citations. For category 2 a row
says separately whether any test shows draining under sustained traffic.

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
| `publish_begin` | 16 / 16 / 16 / 16 / 18,446,744,073,709,550,590 | the sequence before an advance, u64::MAX less 1,025: the headroom | 2 | Capacity/JMAP on every write of the account | nothing | `queue::the_sequence_keeps_headroom_for_final_claims` (18,446,744,073,709,550,590); sustained: n/a |
| `receive_deliver` | 16 / 16 / 16 / 16 / 16 / 1,024 / 16 / 32 / 254 / 1,000 / 1,004 / 16 / 18,446,744,073,709,550,590 / 3 / 2 / 3 / 2 / 2 / 2 / 2 | a delivery's 1,000 recipients (`MAX_RECIPIENTS`); the headroom as above | 2 | Capacity/SMTP for the account | nothing | `queue::the_sequence_keeps_headroom_for_final_claims` (18,446,744,073,709,550,590); sustained: n/a |
| `receive_notice` | 16 / 16 / 16 / 16 / 16 / 16 / 32 / 1,004 / 16 / 18,446,744,073,709,550,590 / 3 / 2 / 3 / 2 / 2 / 2 | the headroom as above | 2 | Capacity/SMTP: the receiving fanout stores a quota notice in this Txn | nothing | `service::receive_s_notice_keeps_the_headroom` (18,446,744,073,709,550,590); sustained: n/a |
| `relay_begin` | 16 / 64 / 16 / 16 / 16 / 16 / 16 / 18,446,744,073,709,550,590 / 18,446,744,073,709,551,615 | the headroom as above, or below u64::MAX for a write consuming its own reservation | 2 | Capacity/relay | nothing | `lifecycle::a_reserved_expiry_passes_the_headroom` (18,446,744,073,709,550,590); `queue::a_reservation_settles_past_the_headroom` (18,446,744,073,709,550,590); `queue::a_reserved_increment_is_one_and_never_overflows` (18,446,744,073,709,551,615); `queue::the_sequence_keeps_headroom_for_final_claims` (18,446,744,073,709,550,590); sustained: n/a |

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
| `submission_publish` | 16 / 16 / 16 / 16 / 16 / 16 / 32 / 254 / 64 / 5 / 1,000 / 432,000,000 / 5 | the recipients counted into `recipient_count`; the submission's lifetime in ms (5 days), its `expires_at` | 1 | none: the count is whole; past its lifetime the queue's expiry ends the submission | n/a | `statements::a_submission_publishes_its_rows_and_wakes_the_relay` (432,000,000) |
| `recipients_add` | 16 / 16 / 254 / 256 / 1,000 | 256 recipients a call; the rows so far, which must be `first` (`integrity`) | 1 | none: the count is whole | n/a | none |
| `attempt_settle` | 16 / 16 / 16 / 64 / 16 / 16 / 1,000 / 2 / 3 / 7 / 1,001 / 5 / 7 / 1,001 / 2 / 2 / 1,001 / 4 / 5 / 2 | a final phase's count against `recipient_count` (`integrity`); the scans counting the pending and the failed, and the attempt's recipients in flight; two queued messages of one body, each an entry and a row | 1 | none: the count and the scans are whole | n/a | none |
| `submission_expire` | 16 / 16 / 64 / 16 / 100 / 2 / 3 / 7 / 2 / 3 / 2 / 3 / 3 / 7 / 5 / 3 / 4 / 6 / 1,000 / 2 / 3 / 7 / 2 / 1,001 / 5 / 2 | 100 ordinals a call; the count against `recipient_count` (`integrity`); the scan of the attempt's recipients in flight | 1 | as above | n/a | none |
| `submission_cancel` | 16 / 16 / 1,000 / 4 / 3 / 1,001 / 2 / 1,001 / 4 / 5 / 2 | the count against `recipient_count`; the scans of its recipients' states; two queued messages of one body, each an entry and a row | 1 | as above | n/a | `lifecycle::a_cancel_s_guards_refuse_and_apply_nothing` (1,000, 1,001) |
| `release_canceled` | 16 / 64 / 16 / 6 / 1,001 / 6 / 1,001 | the scans for the attempt's canceled recipients and for any not canceled | 1 | as above | n/a | none |
| `recovery_quarantine` | 16 / 16 / 16 / 2 / 3 / 7 / 7 / 4 / 10 / 2 / 3 / 7 / 256 / 1,001 / 2 / 3 / 7 / 1,000 | recipients quarantined a call, the walk's scan by the primary key, the pending count deciding completion | 1 | a call takes 256; td-mta calls on from the last ordinal | n/a | `recovery::the_release_s_reads_continue_past_their_pages` (256, 1,001) |
| `recipients_cancel` | 16 / 16 / 6 / 4 / 7 / 256 | recipients canceled a call from `first` | 1 | td-mta calls from each 256th ordinal | n/a | `lifecycle::a_cancel_s_guards_refuse_and_apply_nothing` (256) |
| `submission_retire` | 16 / 16 / 5 / 3 / 64 / 1,000 / 5 / 3 | final deletes per submission of expiry receipts, then recipients | 2 | Capacity/relay rolls back the whole transaction if any receipt remains | isolate the refused submission by call index and defer it until its receipts, an hour old, are swept; one expiry gives up on 100 recipients, so a submission has ten or so | `lifecycle::retention_skips_a_full_page_of_deferred_submissions` (64) |

### The outbound queue

`attempts_reclaim` takes 64 inactive attempts a call (on the claiming
route at any age, elsewhere an hour after they were prepared; none
with a final reservation) and `attempts_retire` those of a retired
submission. Nothing limits how many an account has. Use
reclaim_candidates in a snapshot before sending attempts_reclaim. The
writer rechecks each named id.

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `attempt_claim` | 16 / 16 / 64 / 16 / 16 / 16 / 16 / 32 / 2 / 100 / 400 / 16 / 18,446,744,073,709,550,590 / 2 / 5 / 2 | 100 ordinals, sequence headroom as publish_begin | 2 | further recipients need another claim, Capacity/relay at sequence exhaustion | nothing for sequence exhaustion | `hard::a_claim_s_guards_refuse_and_apply_nothing` (2); `queue::the_sequence_keeps_headroom_for_final_claims` (2, 18,446,744,073,709,550,590); sustained: n/a |
| `attempt_reserve` | 16 / 16 / 400 / 3,600,000 / 64 | expiry receipt retention in ms and sweep page | 1 | an expiry backlog drains without blocking | n/a | `queue::a_reservation_sweeps_old_receipts_and_is_consumed_as_it_was_made` (3,600,000, 64) |
| `expiry_receipt_stage` | 16 / 16 / 32 / 16 / 10,000 / 5 / 2 / 6 / 101 | cutoff token life in ms, submission update, expiry reason and recipient count plus one | 1 | Clock requires a fresh cutoff | a new cutoff | `lifecycle::an_expiry_s_guards_refuse_and_apply_nothing` (10,000) |
| `expiry_batch_publish` | 16 / 1,000 / 8 / 9 / 9 / 8 / 8 / 17 / 17 / 17 / 6 / 101 / 100 / 3,600,000 / 64 | ms between batches store-wide, account sequences, receipts and changes plus one, receipt cap, batch and three scans of eight index entries and their rows plus end, expiry reason, recipients plus one and cap, retention in ms and sweep page | 2 | rate_limited until the next second, Integrity on excess | next admission for the rest | `lifecycle::an_expiry_s_guards_refuse_and_apply_nothing` (1,000), `lifecycle::expiry_shares_one_clock_admission_across_submissions` (8, 9, 17, 100, 101), `lifecycle::expiry_receipts_are_swept_and_batches_spaced` (3,600,000, 64); sustained: `lifecycle::sustained_expiry_batches_sweep_while_publishing` (8, 64, 1,000) |
| `attempts_reclaim` | 16 / 64 / 16 / 64 / 3,600,000 / 64 / 128 | 64 snapshot ids checked against the hour window and reservations, two visits per primary probe | 1 | the page ends | replan after each full page | `queue::reclamation_deletes_the_oldest_eligible` (64, 3,600,000); `queue::reclamation_rechecks_a_stale_page` (64, 128, 3,600,000) |
| `attempts_retire` | 16 / 16 / 64 | 64 attempts a call | 1 | td-mta calls again | n/a | `lifecycle::retention_passes_a_submission_with_excess_attempt_history` (64) |
| `recovery_account` | 16 / 16 / 64 / 64 / 1,024 | active attempts, remaining leases and reservations, checked after each write | 1 | recovery refuses a partial rewrite | nothing: a route holds one lease and one active attempt, and an account has the routes its configurations named | `recovery::an_account_s_rewrites_refuse_what_they_cannot_finish` (64, 1,024) |

### Routes

A route is a configured relay profile's name. Old names can outlive
their configuration, so ownership has no count guard. The owner
diagnostic samples up to 1,025 names, including idle ones. A claim's
grant is the transaction result. Uncertain commits resolve through
the engine receipt with the same role, nonzero operation, epoch,
expires_ms and canonical calls. To settle without retrying, or past
expiry, use Resolve with the original role, operation, epoch and
expiry. There is no per-account claim receipt ledger.

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `route_claim` | 16 / 64 / 16 / 16 / 16 / 16 / 30,000 / 30,000 | lease length in ms, inserted and updated | - | an expired lease can be claimed | renewal | none |
| `route_renew` | 16 / 64 / 16 / 16 / 16 / 16 / 30,000 | the lease's length in ms | - | refuses nothing: a lease not renewed within it lapses and the route may be claimed | renewal | none |
| `route_health_fail` | 16 / 64 / 16 / 16 / 16 / 3 / 4 / 5 / 8 / 4 / 5 | the reasons a route fails for, and the two that shut it | - | n/a | n/a | `queue::a_failure_names_one_of_td_mta_s_reasons` (3, 4, 5, 8) |
| `route_health_reset` | 16 / 64 / 16 / 16 / 16 / 4 / 1,001 | an accepted recipient, and the walk of a submission's 1,000 | - | n/a | n/a | `queue::route_health_counts_failures_and_resets` (4) |
| `route_health_repair` | 16 / 64 | the arguments' lengths | - | n/a | n/a | none |

### Accounts, devices, configuration, folders, keywords and logs

The commands return `quota` at 256 active devices.
Device management is an owner operation. For folders td-mta decides
`overQuota` in its snapshot, and the guard holds the count at commit.
Mailbox id collisions are `capacity`. Revocations leave an active slot
immediately. Their rows carry receipts for 30 days and are listed
with active devices, with no limit across pages.

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `device_create` | 16 / 16 / 32 / 32 / 128 / 16 / 256 / 256 / 2,592,000,000 / 64 | active count and quota, revoked devices retained in ms (30 days), expiry page | 2 | Quota/owner on a new device | revoke an active device | `accounts::device_creation_counts_only_active_devices` (2,592,000,000, 64, 256); sustained: `accounts::revoked_devices_never_consume_active_slots` (2,592,000,000, 64, 256) |
| `mailbox_create` | 16 / 16 / 1,024 / 16 | ids and a name (JMAP's `maxSizeMailboxName`); td-mta counts the folders, `storage::MAX_MAILBOXES` | 1 | n/a | n/a | `jmap::a_folder_creation_s_guards_refuse_and_apply_nothing` (1,280 folders); td-mta's `an_account_may_have_thousands_of_folders` (10,000) |
| `keywords_add`, `keywords_remove` | 16 / 255 / 16 / 256 / 1,024 / 1,024 / 1,024 / 1,280; 16 / 255 / 16 / 256 / 1,024 / 1,024 / 1,024 / 1,280 | 256 emails a call (`MAX_UPDATES`); the memberships of a `$seen` or `$draft` call's emails counted (a let's 1,024 rows) and the cap; the walk of those turning unread or read, its limit and scan (256 emails' 1,023 memberships and 256 probe ends); td-mta fills a call to `fit::KEYWORD_CALL_MEMBERSHIPS` | 1 | none while td-mta fills calls as fit.rs says; otherwise Capacity/JMAP | a smaller call | `counters::a_keyword_call_of_256_emails_walks_within_its_scan` (keywords_add 256, 1,024; keywords_remove 256, 1,024); `counters::a_keyword_call_s_memberships_are_bounded` (keywords_add 1,024; keywords_remove 1,024) |
| `emails_touch`, `memberships_add`, `memberships_remove` | 16 / 16 / 256 / 3 / 2; 16 / 16 / 16 / 256; 16 / 16 / 16 / 256 | 256 emails a call (`MAX_UPDATES`) | 1 | none: td-mta's batches hold at most 256 | n/a | `statements::the_largest_flag_batch_is_one_txn` (emails_touch 256) |
| `account_folder` | 16 / 16 / 1,024 / 64 / 5 / 257 | the number of a folder, at most 5; the walk over the folders that a new account has so far, for the role: five at most, as the statement makes four beside the Inbox | 1 | none | n/a | `accounts::a_new_account_gets_one_folder_for_a_role` (5) |
| `mailboxes_touch` | 16 / 16 / 256 / 2 | 256 mailboxes a call (`fit::TOUCH_CALL_MAILBOXES`) | 1 | td-mta makes a further call | n/a | `hard::destroy_fit_sizes_are_the_planner_s` (256); `statements::the_largest_flag_batch_is_one_txn` (256) |
| `threads_settle` | 16 / 16 / 64 / 2 / 2 / 2 / 3 | 64 threads a call (`fit::SETTLE_CALL_THREADS`) | 1 | td-mta makes a further call | n/a | `hard::destroy_fit_sizes_are_the_planner_s` (64) |
| `blobs_retire` | 16 / 16 / 16 | 16 blobs a call (`fit::RETIRE_CALL_BLOBS`) | 1 | td-mta makes a further call | n/a | `hard::destroy_fit_sizes_are_the_planner_s` (16); `hard::td_mta_s_largest_destroy_is_one_txn` (16) |
| `draft_attachments` | 16 / 16 / 16 / 64 | 64 attachment blobs a draft (`MAX_ATTACHMENTS`) | 1 | a call past it is refused before anything runs | n/a | none |
| `lease_reclaim` | 16 / 16 / 16 | 16 blobs a call | 1 | td-mta makes a further call | n/a | none |
| `email_destroy` | 16 / 16 / 16 / 16 / 16 / 16 / 3 / 3 | 16 emails a call; an email's memberships, keywords and receipt recipients deleted, 16 each; td-mta takes `email_destroy_wide` past them (`fit::DESTROY_*`), and a row left fails the email's delete on its foreign key | 1 | none while td-mta chooses the call as fit.rs says | n/a | `hard::a_destroy_s_bounds_and_guards_refuse_and_apply_nothing` (16); `hard::destroy_fit_sizes_are_the_planner_s` (16); `hard::td_mta_s_largest_destroy_is_one_txn` (16) |
| `email_destroy_wide` | 16 / 16 / 256 / 1,024 / 1,000 / 3 / 3 | memberships, keywords including both flags and receipt recipients deleted per email | 2 | Capacity/JMAP for an oversized email. A leftover row blocks the delete on its foreign key ("Category 3") | Oversized imported data needs repair | `hard::a_destroy_counts_and_removes_all_keywords_after_both_flags` (1,024); `hard::destroy_fit_sizes_are_the_planner_s` (256, 1,024, 1,000); sustained: n/a |
| `material_bindings_add`, `certificate_bindings_add` | 16 / 64 / 16 / 179; 16 / 64 / 64 / 16 | a login's 179 materials (`inputs::MAX_SLOTS`); its 16 certificates | 1 | none: the configuration holds no more | n/a | none |
| `bindings_clear` | 16 / 16 / 537 / 48 | material and certificate bindings deleted: three logins of 179 materials and 16 certificates; a row left is `integrity` | 1 | Capacity/owner: the configuration's publication fails while more bindings exist | n/a: a configuration holds no more bindings | `service::bindings_are_replaced_whole` (537, 48) |
| `selection_publish` | 16 / 32 / 16 / 30 / 30 / 64 | the texts of this selection and the 31 before it stay, and how many older ones are deleted at once: one becomes too old with each selection, and with it those that were stored for it and never selected | 1 | the rest goes with the next selection | n/a | `accounts::the_last_32_configurations_stay` (30); `accounts::a_configuration_that_was_never_selected_is_told_apart` (30, 64) |
| `recovery_release` | 16 / 16 / 2 / 3 / 7 / 5 | the states of a recipient that still waits, of which none may be left; the signs of the five services that there are | 1 | none: `services` has one row for each name | n/a | `recovery::a_release_forgets_what_the_services_said` (5) |
| `materials_prune` | 16 / 64 / 1,024 | secrets deleted at once and secrets read: a store holds the selected configuration's two and those of commands that did not finish | 1 | the rest goes with the next selection | n/a | `service::a_secret_goes_with_its_last_binding`; sustained: none |
| `acme_claim` | 64 / 32 / 16 / 32,768 / 16 / 180,000 / 180,000 | the ACME lease's length in ms, on insert and on a claim | - | refuses nothing: a lease lapsed past it may be claimed by another owner | n/a | `service::acme_claims_are_exclusive` (180,000) |
| `acme_forget` | 64 / 16 / 49 / 16 / 17 | every set of names but the 16 that can be there, and the walk over the 48 bindings | 1 | the call is whole | n/a | `service::a_certificate_no_service_shows_is_forgotten` (49) |
| `log_sweep` | 60,000 / 60,000 / 2,592,000,000 / 1,024 | the log's minute window in ms, for its restart and its count; retention in ms (30 days); rows past it deleted a sweep | - | refuses nothing: the rest go at the next append | n/a | `service::log_appends_write_their_rows` (60,000); `service::log_retention_deletes_the_oldest` (1,024); sustained: `service::sustained_logs_cross_the_ring_and_drain` (60,000, 2,592,000,000, 1,024) |
| `log_record` | 1,024 / 16 / 60,000 / 60,000 / 600 / 18,446,744,073,709,551,615 / 600 / 18,446,744,073,709,551,615 / 600 | the minute's window in ms twice; events stored a minute; `evicted`'s saturation; the 600 again for `suppressed`, and its saturation; the 600 again for the result | 2 | events past 600 a minute are counted in `suppressed`, not stored | the window restarts each minute | `service::log_appends_write_their_rows` (60,000, 600, 18,446,744,073,709,551,615); sustained: `service::sustained_logs_cross_the_ring_and_drain` (60,000, 600) |
| `service_seen` | 32 / 600,000 / 5 / 5 | the width of what a service says; the ms between two starts that are counted together, and how many are | 1 | cannot be longer: td-mta's own words; more starts say nothing new, and refuse nothing | a start ten minutes after the last one | `service::a_service_says_what_it_does`; `service::starts_soon_after_one_another_are_counted` (600,000, 5) |
| `receive_authentication`, `receive_signature` | 16 / 16 / 16 / 9 / 253 / 9 / 253 / 253 / 10 / 4; 16 / 16 / 16 / 9 / 14 / 253 / 253 | 16 accounts a delivery's call | 1 | none: a configuration holds at most 16 accounts | n/a | none |

### Copying an account

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `copy_open`, `copy_seen`, `copy_close`, `copy_trash`, `copy_trashes`, `copy_report_put`, `copy_report` | 16 / 255 / 255 / 16; 16 / 255 / 32 / 16; 16 / 16; 16; 16 / 16; 16 / 16; 16 | the address, the login and the other server's id of the account, 255 bytes each | 1 | an argument past its width is refused before sending | n/a | none |
| `copies` | 16 / 64 | a page of 64 accounts' copies | 1 | the next page | n/a | none |
| `copy_begin` | 16 / 16 / 18,446,744,073,709,550,590 | sequence headroom as publish_begin | 2 | Capacity at sequence exhaustion: the copy ends | nothing | none |
| `copied_rows`, `copied_page`, `copied_objects` | 16 / 255 / 256 / 256; 16 / 255 / 256; 16 / 16 / 256 / 256 | ids of the other server, 255 bytes (JMAP's own limit for an id), and 256 a call or page | 1 | the next call or page | n/a | none |
| `copied_put`, `copied_drop` | 16 / 255 / 16 / 32 / 32; 16 / 255 / 256 | the same | 1 | a further call | n/a | none |
| `copy_mailbox` | 16 / 16 / 1,024 / 16 / 64 / 5 / 2 / 2 | a folder's name (JMAP's `maxSizeMailboxName`) and role, and the look for the one that has the role | 1 | the copy reports the folder | n/a | `copy::a_role_goes_from_one_folder_to_another_in_one_change` |
| `copy_email` | 16 / 16 / 16 / 16 / 32 / 1,004 / 3 / 2 / 3 / 2 / 2 | a Message-ID, as `thread_anchor`'s | 1 | td-mta names none | n/a | `copy::the_largest_message_is_copied` (256 folders, 240 flags) |
| `copy_unfile` | 16 / 16 / 16 | ids, one message and one folder a call | 1 | n/a | n/a | none |

### Statements whose numbers are widths and codes

These hold no array length and no bound: a row by key, or one row's
write. Each argument is capped by its type's width.

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `account_state`, `device_credential`, `route_owner`, `submission_source`, `account_usage`, `attempt_row`, `mailbox_destroy_state`, `config_version`, `material`, `blob_read`, `blob_lease`, `thread_state`, `submission_row`, `envelope_submission`, `attempt_body`, `route_active_attempt`, `route_health_state`, `cancel_submission`, `acme_profile`, `service_certificate`, `service_material` | 16; 16 / 16; 16 / 64; 16 / 16; 16; 16 / 16; 16 / 16; 16; 16; 16 / 16; 16 / 16; 16 / 16; 16 / 16; 16 / 16 / 64; 16 / 16 / 64; 16 / 64; 16 / 64; 16 / 16; 64; 64; 16 | reads by key: widths only | 1 | an argument past its width is refused before sending | n/a | none |
| `thread_anchor` | 16 / 1,004 | a Message-ID's 1,004 bytes (`text(1004)`), which keeps the anchor key under `td_db_types::KEY_MAX` | 1 | an argument past its width is refused before sending | n/a | none |
| `route_release`, `mailbox_destroy`, `mailbox_edit`, `store_install`, `account_create`, `device_revoke`, `config_version_add`, `material_add`, `draft_create`, `relay_hold`, `attempt_consume`, `recipient_settle`, `route_health_hold`, `upload_publish`, `notice_publish`, `acme_save`, `acme_publish`, `maintenance_enter`, `search_put` | 16 / 64 / 16 / 16 / 16; 16 / 16 / 3; 16 / 16 / 1,024 / 16 / 2; 16; 16 / 16 / 1,024 / 16 / 64 / 16; 16 / 16 / 16; 16 / 32 / 16; 16 / 32 / 16; 16 / 16 / 16 / 16 / 16 / 32 / 1,004 / 3 / 2 / 3 / 2 / 2 / 2 / 2; 16 / 64 / 16 / 16 / 16 / 16; 16 / 16 / 400; 16 / 16 / 16 / 4,096 / 4,096 / 2; 16 / 64; 16 / 16 / 16 / 32 / 3; 16 / 16 / 16 / 16 / 16 / 16 / 32 / 1,004 / 3 / 2 / 3 / 2 / 2 / 2 / 2 / 4 / 3 / 5 / 2; 64 / 16 / 32,768 / 16; 64 / 16 / 32,768 / 1,024 / 16; 16; 16 / 16 / 16 / 32 / 32 | one row's write: widths, and codes compared or written | 1 | an argument past its width is refused before sending | n/a | none |
| `history_cut` | 16 / 16 / 1,024 | rows of changes a Txn deletes, each with its three index entries | 1 | the rest stays below the floor for the next cut | n/a | `hard::a_cut_history_keeps_what_lies_past_its_floor` (1,024) |

### Queries

A query's limit is a page, or one row past a cap (`N + 1`, so td-mta
sees a set past it); a scan bounds a page's walk; an array is a call's
keys. None refuses, so each is category 1 and at it the page ends,
short or partial.

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `mailbox_list`, `mailbox_count_list`, `receive_mailbox_names` | 16 / 16 / 1,024; 16 / 16 / 1,024; 16 / 16 / 1,024 | a page of folders (td-mta's `FOLDER_PAGE`) | 1 | td-mta reads on from the last | n/a | `jmap::a_folder_creation_s_guards_refuse_and_apply_nothing` (1,280) |
| `emails_changed`, `mailbox_rows`, `destroy_rows` | 16 / 16 / 256 / 256; 16 / 16 / 256 / 256; 16 / 16 / 256 / 256 | a batch's 256 emails (`MAX_UPDATES`) or mailboxes, as the key array and the limit | 1 | the batch is whole | n/a | none |
| `flag_keywords` | 16 / 16 / 256 / 512 | a batch's 256 emails, and their `$seen` and `$flagged` rows, two each | 1 | the batch is whole | n/a | none |
| `email_memberships`, `email_keywords` | 16 / 16 / 15 / 257 / 15; 16 / 16 / 3 / 1,025 / 3 | memberships of 15 emails or keywords of three emails, each to one past its bound (256 or 1,024) | 1 | td-mta sees a set past its cap | n/a | `hard::a_destroy_detects_an_oversized_import_before_deletion` (email_keywords 1,025) |
| `email_anchors` | 16 / 16 / 256 / 2 / 256 | 256 emails a call; an email's anchors to two, so td-mta sees a second (Integrity) | 1 | as above | n/a | none |
| `email_page_asc`, `email_page_asc_in`, `email_page_desc`, `email_page_desc_tie`, `email_page_desc_in`, `email_page_desc_tie_in` | 16 / 16 / 256 / 4,096; 16 / 16 / 16 / 256 / 4,096; 16 / 256 / 4,096; 16 / 16 / 256 / 4,096; 16 / 16 / 256 / 4,096; 16 / 16 / 16 / 256 / 4,096 | an Email/query page and its walk | 1 | the page ends | n/a | none |
| `email_mailboxes_after`, `email_keywords_after`, `thread_emails` | 16 / 16 / 16 / 257; 16 / 16 / 255 / 257; 16 / 16 / 16 / 257 | a page of 256 values and one more (a thread's, `MAX_THREAD_EMAILS`) | 1 | the page ends | n/a | `jmap::email_values_continue_past_a_page` (email_mailboxes_after 257; email_keywords_after 257); `jmap::thread_pages_are_in_order` (thread_emails 257) |
| `search_candidate_blobs` | 16 / 4,096 / 4,096 / 4,096 | candidate blobs a page and its walk | 1 | the page ends | n/a | none |
| `search_candidates`, `search_candidates_in` | 16 / 4,096 / 16 / 64 / 4,096 / 256; 16 / 16 / 4,096 / 16 / 64 / 4,096 / 256 | 16 emails a candidate blob and their walk, then candidates a page and the page's walk | 1 | a blob with 16 emails continues by `search_blob_emails` | n/a | none |
| `search_blob_emails`, `search_blob_emails_in`, `search_unprepared`, `search_unprepared_in` | 16 / 16 / 16 / 256 / 4,096; 16 / 16 / 16 / 16 / 256 / 4,096; 16 / 16 / 256 / 4,096; 16 / 16 / 16 / 256 / 4,096 | a page of 256 and its walk | 1 | the page ends | n/a | none |
| `role_mailboxes` | 16 / 64 / 2 | an Inbox or Junk and a second one, which td-mta refuses | 1 | the page ends | n/a | none |
| `submission_due` | 16 / 64 / 2 / 16 / 64 / 64 / 256 / 256 | the claimable states; a submission's due recipient and its walk, the same in the exists, then 256 submissions a page and their walk, over those under way | 1 | the page ends | n/a | none |
| `due_recipients`, `envelope_recipients`, `expiry_recipients`, `notice_recipients` | 16 / 16 / 2 / 100 / 1,001; 16 / 16 / 100 / 100; 16 / 16 / 2 / 3 / 7 / 100; 16 / 16 / 100 | 100 recipients a claim: the first's states, limit and walk over 1,000; the others' 100 ordinals or limit | 1 | a further attempt or call | n/a | `hard::a_claim_writes_its_rows` (due_recipients 2); `lifecycle::an_expiry_writes_its_rows` (expiry_recipients 100); `lifecycle::notice_candidates_and_recipients_are_in_order` (notice_recipients 100) |
| `attempt_recipients` | 16 / 16 / 16 / 2 / 101 / 1,001 | 100 recipients and one more, and the walk over 1,000 | 1 | the page ends | n/a | `queue::the_attempt_s_reads_return_its_rows` (attempt_recipients 1,001) |
| `change_page` | 16 / 128 | a page of 128 changes | 1 | the page ends | n/a | `hard::the_change_log_reads_in_order_and_trims` (change_page 128) |
| `history_excess` | 1,024 | one account whose history is to be cut, and the walk over the accounts | 1 | the page ends | n/a | none |
| `device_list` | 16 / 16 / 257 | 256 devices and the next page's first id | 1 | resume at the extra row in the same snapshot | n/a | `accounts::the_device_list_pages_over_retained_revocations` (257) |
| `email_total`, `email_total_in` | 16 / 16 / 4,096; 16 / 16 / 16 / 4,096 / 4,096 | an audit's or a total's page of 4,096, and its walk | 1 | the page ends | n/a | none |
| `email_metadata`, `email_authentications` | 16 / 16 / 16 / 16; 16 / 16 / 16 / 16 | 16 emails a call, and their rows | 1 | the call is whole | n/a | `jmap::authentication_reads_group_by_email` (email_authentications 16); `jmap::email_metadata_and_bodies_are_the_stored_ones` (email_metadata 16) |
| `email_signatures` | 16 / 16 / 16 / 64 | 16 emails a call, and four signatures each | 1 | the call is whole | n/a | `jmap::authentication_reads_group_by_email` (16, 64) |
| `search_descriptors` | 16 / 16 / 16 / 16 / 32 | 16 blobs a call; 16 descriptors and their walk | 1 | the call is whole | n/a | `jmap::search_descriptors_are_of_the_asked_version` (16) |
| `submission_page_asc`, `submission_page_desc`, `submission_page_desc_tie` | 16 / 16 / 16 / 1,025; 16 / 16 / 1,025; 16 / 16 / 16 / 1,025 | a page of `MAX_SUBMISSION_PAGE` 1,024 and one more | 1 | the page ends | n/a | none |
| `filing_keywords` | 16 / 16 / 2 | two keywords | 1 | the call is whole | n/a | none |
| `reclaim_candidates` | 16 / 64 / 64 / 2,049 | oldest 64 reclaimable attempts, unprotected and older than a given time or on this route | 1 | a scan can cut a page | resume by token | `queue::reclamation_deletes_the_oldest_eligible` (64) |
| `route_health_keys` | 16 / 1,025 | an account's first 1,025 routes that ever failed | 1 | the status leaves out the others | n/a | `queue::route_reads_return_their_rows` |
| `expired_leases` | 16 / 64 | the oldest 64 expired leases | 1 | a later call takes the rest | n/a | `lifecycle::expired_leases_are_the_oldest_64` (64) |
| `expiry_candidates` | 16 / 64 / 2 / 3 / 7 / 65 / 16,384 | 64 submissions and one more, and the walk | 1 | the page ends | n/a | none |
| `queue_oldest` | 16 / 10,001 | one row, and the walk over 10,000 queued submissions | 1 | the page is whole | n/a | none |
| `cancel_recipients` | 16 / 16 / 1,001 | a submission's 1,000 recipients and one more | 1 | the page is whole | n/a | none |
| `retention_candidates` | 16 / 16 / 129 / 65 / 101 | attempt scan, 64 candidates plus one and the source scan | 1 | resume partial pages by token, then use the extra row's completion time and id even if all 64 were deferred | n/a | `lifecycle::retention_candidates_are_the_oldest_retirable` (65) |
| `submission_attempt_ids` | 16 / 16 / 65 | 64 attempts and a lookahead | 1 | the page ends; at 65 defer just this submission | replan after attempts_reclaim | `lifecycle::retention_passes_a_submission_with_excess_attempt_history` (65), including reclamation |
| `notice_candidates` | 16 / 16 / 64 / 10,001 | 64 candidates a page, and the walk over 10,000 queued submissions | 1 | the page ends | n/a | `lifecycle::notice_candidates_and_recipients_are_in_order` (64) |
| `acme_slots`, `service_certificate_generations` | 16; 17 | 16 ACME slots, and 16 generations and one more | 1 | the page is whole | n/a | `service::acme_claims_are_exclusive` (acme_slots 16) |
| `log_page` | 100 | a page of 100 events | 1 | the page ends | n/a | `service::log_pages_are_newest_first` (100) |
| `services` | 5 | the five services | 1 | the page is whole | n/a | `service::a_service_says_what_it_does` |
| `recovery_accounts`, `recovery_pending` | 16 / 4,096; 16 / 16 / 2 / 3 / 7 / 4,096 | a recovery page of 4,096 | 1 | the page ends | n/a | `recovery::the_release_s_reads_continue_past_their_pages` (recovery_pending 4,096) |
| `search_prepare_blobs` | 16 / 16 / 16 / 16 / 17 / 4,096 | 16 blobs and one more, and the walk | 1 | the page ends | n/a | `derived::search_preparation_pages_every_unprepared_body` (17) |

## fit.rs

td-mta refuses a flag batch or a destroy Capacity/JMAP before sending
when its counts, read in the snapshot, pass a Txn's bounds; a batch is
never split over Txns. JMAP's `maxObjectsInSet` (256) does not reveal
this: a batch within it can be refused, and the client cannot know how
much smaller to retry. The fit charges foreign key checks and their
key bytes before deduplication, reserving inserts at full width.

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `fit::TXN_ROW_WRITES` | 8,192 | td-db's row writes a Txn | 1 | Capacity/JMAP on a too-large Email/set or destroy | a smaller batch | `statements::a_flag_batch_fits_one_txn_by_its_memberships` |
| `fit::TXN_FK_CHECKS`, `fit::TXN_FK_BYTES` | 16,384; 524,288 | td-db's queued foreign key checks and their bytes | 1 | as above | a smaller batch | `statements::queued_foreign_keys_fit_both_server_limits` (`TXN_FK_CHECKS`, `TXN_FK_BYTES`) |
| `fit::TXN_CALLS` | 520 | td-db's calls a Txn | 1 | as above | a smaller batch | `statements::the_largest_flag_batch_is_one_txn` |
| `fit::TXN_BLOB_CHANGES` | 1,024 | td-db's blob changes a Txn | 1 | as above | a smaller destroy | `hard::destroy_fit_sizes_are_the_planner_s` |
| `fit::TXN_TREE_OPS` | 32,768 | td-db's tree operations a Txn | 1 | as above | a smaller destroy | `hard::destroy_fit_sizes_are_the_planner_s` |
| `fit::KEYWORD_CALL_MEMBERSHIPS` | 1,023 | memberships a `$seen`/`$draft` call, under `keywords_add`'s 1,024 | 1 | a further call, no refusal | n/a | none |
| `fit::DESTROY_EMAILS` | 256 | Email/destroy's ids (`email_mutation::MAX_UPDATES`, advertised as `maxObjectsInSet`) | 1 | `requestTooLarge` before storage | a smaller batch | `hard::destroy_fit_sizes_are_the_planner_s` |
| `fit::DESTROY_CALL_EMAILS`, `fit::DESTROY_MEMBERSHIPS`, `fit::DESTROY_KEYWORDS`, `fit::DESTROY_RECIPIENTS` | 16; 16; 16; 16 | an `email_destroy` call's emails, and an email's rows past which it takes an `email_destroy_wide` call | 1 | shapes calls, no refusal | n/a | `hard::destroy_fit_sizes_are_the_planner_s` (`DESTROY_CALL_EMAILS`, `DESTROY_MEMBERSHIPS`, `DESTROY_KEYWORDS`, `DESTROY_RECIPIENTS`) |
| `fit::TOUCH_CALL_MAILBOXES` | 256 | mailboxes a `mailboxes_touch` call | 1 | shapes calls | n/a | `hard::destroy_fit_sizes_are_the_planner_s` |
| `fit::SETTLE_CALL_THREADS` | 64 | threads a `threads_settle` call | 1 | shapes calls | n/a | `hard::destroy_fit_sizes_are_the_planner_s` |
| `fit::RETIRE_CALL_BLOBS` | 16 | blobs a `blobs_retire` call | 1 | shapes calls | n/a | `hard::destroy_fit_sizes_are_the_planner_s` |
| `fit::EMAIL_CASCADE_ROWS` | 5 | an email's cascaded rows (1 + 4) | 1 | a count of mail.tdb's cascades, not a cap | n/a | `hard::destroy_fit_sizes_are_the_planner_s` |
| `fit::BLOB_CASCADE_ROWS` | 1 | a retired blob's cascaded rows | 1 | a count, not a cap | n/a | `hard::destroy_fit_sizes_are_the_planner_s` |
| `fit::BLOB_CHANGES` | 3 | blob changes a retired blob | 1 | a count, not a cap | n/a | `hard::destroy_fit_sizes_are_the_planner_s` |

## td-db and td-db-server

The limits of td-db DESIGN.md §18 a td-mta request can reach. A
statement's own bounds (its `limit`, `scan`, row writes and visits)
are planned when the schema is created, so a schema that plans holds
them; they bind at run time only through the accumulating state the
statements above cap ("Category 3").

| Name | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| `td_db_client::wire::CALLS_MAX`, `td_db::receipt::MAX_STATEMENTS` | 520; 520 | calls a Txn, statements its receipt lists | 1 | the client does not encode the Txn | fit.rs keeps td-mta under it | none |
| `td_db_types::KEY_MAX`, `td_db_types::ROW_MAX` | 1,120; 64 KiB | an encoded key's bytes, and a row value's | 1 | the schema does not plan a table whose key or row could pass them; mail.tdb's widths are chosen under them (`thread_anchors`' Message-ID) | n/a | none |
| `td_db::txn::MAX_ROW_WRITES` | 8,192 | row writes a Txn | 1 | Budget, nothing applied | fit.rs keeps flag batches and destroys under it | td-db `every_program_bound_holds_at_and_one_past`; `hard::the_largest_fitting_destroy_commits` |
| `td_db_plan::ROW_WRITES_MAX` | 4,096 | row writes a statement | 1 | the schema does not plan | n/a | none |
| `td_db::txn::MAX_VISITS`, `td_db_plan::VISITS_MAX` | 65,536; 65,536 | row visits a Txn and a statement | 1 | Budget | a smaller batch | none |
| `td_db::engine::MAX_TXN_OPS`, `td_db_plan::TREE_OPS_MAX` | 32,768; 32,768 | tree operations a Txn | 1 | Budget | fit.rs keeps destroys under it | none |
| `td_db::log::MAX_TXN_PAYLOAD`, `td_db_plan::LOG_MAX` | 4 MiB; 4 MiB | log payload a Txn | 1 | Budget | a smaller batch | td-db `every_program_bound_holds_at_and_one_past` (`MAX_TXN_PAYLOAD`) |
| `td_db::log::MAX_PAYLOAD` | 8 MiB | log payload a group | 1 | the writer starts another group; one Txn, at most 4 MiB, always fits | n/a | none |
| `td_db::blob::MAX_BLOB_CHANGES`, `td_db_plan::BLOB_CHANGES_MAX` | 1,024; 1,024 | blob changes a Txn | 1 | Budget | fit.rs keeps destroys under it | td-db `every_program_bound_holds_at_and_one_past` (`MAX_BLOB_CHANGES`) |
| `td_db_server::exec::FK_CHECKS`, `td_db_server::exec::FK_BYTES` | 16,384; 512 KiB | foreign key checks a Txn queues, distinct ones once, and their bytes | 1 | Budget, deterministic | a smaller batch. fit.rs checks flags and destroys. | td-db-server `full_foreign_key_queues_abort_budget_at_the_call` (FK_CHECKS, FK_BYTES) |
| `td_db::txn::MAX_READS` | 256 | storage reads a Txn's send | 3 | ReadBudget, not applied. A send's pins go when it returns, so a resend hits the pages earlier sends loaded that are still cached (td-db DESIGN.md §12). A Txn of P distinct pages, P at most txn_pages (below): with none of its pages evicted between sends it commits by its ceil(P/256)th send; with e < 256 evicted between two sends it still gains 256 - e pages a send and commits, taking more sends; with e >= 256 between every two sends it never progresses, ReadBudget at every send ("Category 3") | resending, while other work evicts fewer than 256 of its pages between sends | td-db `a_program_past_the_frames_is_refused_not_resent_for_ever` (256) |
| Distinct pages a Txn's program reaches (td-db's Cache::txn_pages, sent in Ready's txn_pages) | half the cache frames: 4,096 at 8,192, 512 at 1,024 | pages a run pins, the directory's and overflow pages included | 1 | `Aborted(Footprint, call)` at the page past them, before it is read, at every send that reaches it: deterministic and distinct from ReadBudget, so it ends the resends ("Category 3") | a smaller request, or a larger cache | td-db `a_program_past_the_frames_is_refused_not_resent_for_ever` (the half) |
| `td_db_client::wire::TXN_PAGES_MAX` | 2,097,152 | the most txn_pages a Ready may carry, half the server's most cache frames (4,194,304) | 1 | the client refuses a Ready past it as malformed | n/a | none |
| `td_db::txn::MAX_CURSORS` | 16 | cursors a Txn holds open | 1 | Budget | n/a; td-mta's statements open fewer | none |
| `td_db::log::MAX_RESULT`, `td_db_client::wire::RESULT_MAX` | 16 KiB; 16 KiB | a Txn's result | 1 | Budget | statements return less (`attempt_claim` returns a sequence, not addresses) | none |
| `td_db_client::wire::FRAME_MAX` | 256 KiB | a frame | 1 | the client does not encode the request | td-mta's fit | none |
| `td_db_client::wire::BLOB_DATA_MAX`, `td_db::blob::MAX_READ` | 64 KiB; 256 KiB | blob data an upload frame, and a `BlobRead` | 1 | the client chunks uploads and reads | n/a | none |
| `td_db_client::schema::ARRAY_MAX`, `td_db_client::schema::LET_ROWS`, `td_db_client::schema::LIMIT_MAX`, `td_db_client::schema::SCAN_MAX`, `td_db_client::schema::CASCADE_MAX`, `td_db_client::schema::PARAMS` | 1,024; 1,024; 4,096; 65,536; 4,096; 32 | array elements, `let` rows, `limit`, `scan`, cascade children, parameters | 1 | the schema does not plan; an argument past its array bound is refused before anything runs | n/a | `counters::a_keyword_call_s_memberships_are_bounded` (`LET_ROWS`) |
| `td_db_plan::PROBES_MAX` | 1,024 | probes a lookup | 1 | the schema does not plan | n/a | none |
| `td_db_plan::WORK_MAX` | 256 KiB | a statement's working memory | 1 | the schema does not plan | n/a | none |
| `td_db_plan::QUERY_READS` | 4,096 | storage reads a query page | 1 | the page ends partial with a continuation | the next page | none |
| `td_db::blob::DEFAULT_BLOB_MAX`, `td_db_server::config::Config.blob_max`, `td_db::blob::BLOB_MAX_CEILING`, `td_db_client::wire::BLOB_MAX` | 64 MiB; 64 MiB; 1 GiB; 1 GiB | a blob's size, by default and at most | 1 | the upload is refused | a configured larger `blob_max` | none |
| `td_db::blob::MAX_RUNS` | 64 | extents a blob's upload may take | 2 | Space when this upload would need too many runs | the store grows for it below `max-size`, and the upload fits when sent again; at `max-size`, deletions that join free blocks, or a larger `max-size` | td-db `a_fragmented_upload_fits_exactly_64_runs`; sustained: td-db `scattered_uploads_grow_a_store_by_little_more_than_they_store`, `small_uploads_in_between_do_not_multiply_a_growth` |
| `td_db::freeset::RELEASE_RUNS` | 65,536 | runs the release queue holds | 2 | Footprint for a transaction alone exceeding an empty queue, Busy with earlier releases or group members | a smaller transaction, or checkpoint and retry for Busy | none; sustained: none |
| `td_db::freeset::GROUP_ALLOCS` | 65,536 | blocks one writer group may allocate | 2 | Footprint for a transaction exceeding it alone, Busy after other members | a smaller transaction, or retry in a fresh group for Busy | none; sustained: none |
| `td_db::engine::RESERVE_MAX` | 335,544 | the largest space reserve in blocks, 2% of the grid (2.56 GiB), held back from ordinary writes | 2 | Space for writes while free space is under the reserve | deletes, checkpoints, growth | td-db `space_reserve_breakpoints`; sustained: none |
| `td_db::log::MAX_COUNT`, `td_db_server::server::writer::GROUP` | 64; 64 | Txns a log entry holds, and the writer's group | 1 | the writer starts another group | n/a | none |
| `td_db_client::wire::ROWS_MAX` | 65,536 | rows a query page yields at most | 1 | the page ends | the next page | none |
| `td_db::blob::MAX_UPLOADS`, `td_db_server::config::UPLOADS_PER_CONNECTION`, `td_db_server::config::UPLOADS_PER_ROLE`, `td_db::blob::MAX_RESERVED` | 24; 2; 4; 2 GiB | uploads in progress store-wide, a connection's, a role's by default, their reserved bytes | 2 | Busy for the next upload | an upload's end or its deadline | td-db-server `uploads_are_bounded_by_grant_connection_and_role` (`MAX_UPLOADS`, `UPLOADS_PER_CONNECTION`); sustained: none |
| `td_db::blob::MAX_UPLOAD_MS`, `td_db_client::wire::UPLOAD_TIMEOUT_MAX_MS`, `td_db_server::config::Config.upload_timeout_ms` | 3,600,000; 3,600,000; 300,000 | an upload's deadline in ms: at most, and as served by default | 1 | the upload is abandoned | a new upload | none |
| `write::READ_RETRIES` | 16 | further tries of a Txn aborted because it read pages that were not in memory: the store keeps the 256 pages each try loads, so these cover the 4,096 a Txn may read | 1 | Busy: a mail server gets 451 and sends again, a mail program tries again | the next request; the pages loaded stay while nothing evicts them | `write::tests::cold_retries_end_even_if_busy_intervenes` |
| `td_mta_schema::OPERATION_EXPIRY_MS` | 180,000 | a new mail operation's lifetime in ms on the store clock | 1 | Expired past the operation expiry without a receipt. Resends and Resolve keep the original expiry | a new operation | `statements::a_short_operation_expiry_preserves_the_original_receipt` |
| `td_db::receipt::DAY_MS`, `td_db::receipt::GRACE_MS`, `td_db::receipt::MAINTENANCE_RECEIPTS` | 86,400,000; 3,600,000; 1,024 | maximum expiry ahead of the store clock and lifetime of a Resolve fence in ms, grace in ms after expiry, maximum receipts deleted per step | 2 | committed mail receipts become due three minutes plus one hour after issue, Resolve fences 25 hours after fencing. A full store can refuse writes with Space | maintenance in expiry order, a step a second or back to back while more remain | `statements::a_short_expiry_does_not_shorten_a_resolve_fence` (`DAY_MS`, `GRACE_MS`), `statements::short_receipts_drain_while_new_operations_commit` (`GRACE_MS`, `MAINTENANCE_RECEIPTS`); sustained: `statements::short_receipts_drain_while_new_operations_commit` (`GRACE_MS`, `MAINTENANCE_RECEIPTS`) |
| `td_db_plan::TRIGRAM_MERGE_ABOVE`, `td_db_plan::TRIGRAM_PENDING_CAP` | 256; 1,024 | pending trigram rows past which merges run, and at which inserts refuse | 2 | Busy for `search_put`; mail without a search row stays a candidate that td-mta reads itself until merges catch up ("Category 3") | merge steps between client groups | td-db-server `the_cap_refuses_at_1024_until_a_merge` (`TRIGRAM_MERGE_ABOVE`, `TRIGRAM_PENDING_CAP`), `a_stuck_merge_keeps_a_full_index_busy` (`TRIGRAM_PENDING_CAP`); sustained: `sustained_inserts_cross_the_pending_cap_and_drain` (`TRIGRAM_PENDING_CAP`) |
| `td_db_server::exec::write::TRIGRAMS_MAX` | 65,536 | trigrams indexed a row | 1 | the row is `overflow`, found by scan rather than its postings | n/a | td-db-server `an_empty_body_a_full_set_and_an_overflow` |
| `td_db_server::config::Config.statement_deadline_ms`, `td_db_client::wire::STATEMENT_DEADLINE_MAX_MS`, `td_db_client::wire::TXN_DEADLINE_MAX_MS`, `td_db_client::wire::WAIT_MAX_MS` | 5,000; 30,000; 10,000; 30,000 | a statement's deadline by default and at most, a Txn's at most, a `Wait`'s at most, in ms | 1 | a page or Txn ends Deadline (a Txn's is unknown, resolved by its receipt) | a retry | none |
| `td_db::db::DEFAULT_SNAPSHOT_MAX_MS`, `td_db_server::config::Config.snapshot_max_ms`, `td_db_client::wire::SNAPSHOT_AGE_MAX_MS`, `td_db_server::server::SNAPSHOT_IDLE` | 30,000; 30,000; 300,000; 30,000 | a snapshot's age in ms, by default and at most; ms a connection may idle inside one | 1 | past its age Busy `snapshot expired`; idle past 30 s the server closes the connection. td-mta reads the limit when it connects, and a JMAP request goes on in a new snapshot at two thirds of it | a new snapshot, or a new connection | td-mta `a_reading_goes_on_past_the_age_of_a_snapshot` (`snapshot_max_ms`) |
| `td_db_server::server::HANDLES` | 1,024 | distinct blob handles a connection's snapshot remembers for `BlobRead` | 1 | `Handles` at the query, no grants from the refused page | a new snapshot, rechecking account state | td-db-server `a_snapshot_refuses_a_page_beyond_its_handle_limit` (1,024) |
| `td_db_server::config::Config.connections`, `td_db_server::config::CONNECTIONS_MAX`, `td_db_server::server::serve::READERS_PER_SLOT`, `td_db::db::MAX_READERS` | 128; 508; 2; 1,024 | connections by default and at most; readers, two a connection slot and four more, 1,024 in all | 2 | Busy at connect at a role's quota or when its reserve is used and the shared pool is full. The server reserves enough readers for every admitted slot | a connection closing; idle ones close after the role's idle time | none; sustained: none |
| how long a change of the store to a new version may stand still | 1,800,000 | td-mta's `schema_step::STILL`: ms without a step after which `status` and `restore` call for a person. The change itself has no limit in time. The longest wait that is in order is the 1,600 s in which a system has to find itself well. A build step reads at most 256 pages, which take 256 s even at a second each, seven times less | - | `status` and `restore` answer `stuck`; the change goes on if it can | the next step that moves | td-mta `a_step_is_left_to_a_person_only_when_nothing_else_helps` |
| `td_db_server::config::Role.idle_ms`, `td_db_server::config::Config.write_timeout_ms` | 60,000; 10,000 | ms a role's connection may idle, and a write to a client may take | 1 | the server closes the connection; td-mta connects again | a new connection | none |
| `td_db_server::server::conn::HELD_WRITE` | 1,000 | ms per Rows frame sent while holding an executor, or the configured write timeout if shorter | 1 | the server closes the connection | a new connection | none |
| `td_db_server::config::EXECUTORS_DEFAULT`, `td_db_server::server::EXEC_WAIT` | 16; 100 | executors the connections' queries share; ms a query waits for one | 2 | a query finding none free waits at most 100 ms, within its deadline, then Busy: shared, so one client's queries refuse another's | an executor given back | none; sustained: none |
| `td_db::cache::MIN_FRAMES`, `td_db::cache::DEFAULT_FRAMES`, `td_db_server::config::Config.cache_frames` | 1,024; 8,192; 8,192 | minimum and default frames, half for reads and half for unsealed writes | 2 | Footprint for excessive reads or a transaction alone exceeding the write limit, Busy for write pressure after other group members | a larger cache or a smaller transaction, fresh group for Busy | none; sustained: none |
| `td_db::layout::DEFAULT_STORE`, `td_db_server::config::MAX_SIZE_DEFAULT`, `td_db_server::config::GROW_STEP_DEFAULT`, `td_db::layout::MAX_STORE`, `td_db::layout::DEFAULT_LOG` | 8 GiB; 64 GiB; 1 GiB; 1,024 GiB; 256 MiB | a store file's size by default, grown to `max-size` in steps, never past 1 TiB however `max-size` is raised; its log area, the ring half of it | 2 | Space, or a full log refusing a Txn unrun | checkpoints free the ring; growth or an operator frees space | none; sustained: none |

## td-mta's own caps

These bound what td-mta sends, outside any statement. Their numbers are
td-mta's own constants, which this ratchet does not read and the
mutation check does not change.

| Cap | Value | Meaning, where | Cat | At it | What clears it | Test |
| --- | --- | --- | --- | --- | --- | --- |
| Email/set and Email/destroy objects | 256 | `email_mutation::MAX_UPDATES`; advertised `maxObjectsInSet` | 1 | the method refuses before storage | a smaller request | not mutated here |
| Recipients a submission | 1,000 | `format::row::MAX_RECIPIENTS`; `receive_deliver` takes 1,000 a delivery | 1 | `tooManyRecipients` with `maxRecipients` | fewer recipients | not mutated here |
| Recipients a claim | 100 | `attempt_claim`'s `ordinals` | 1 | a further attempt, no refusal | n/a | not mutated here |
| Queue submissions an account | 10,000 | the configured `queue_submissions`' ceiling (`limits.rs`), which `notice_candidates`' `scan 10001` relies on | 2 | `overQuota` on EmailSubmission/set create | the end of a queued message: delivery, a stored report or cancellation | not mutated here |
| Application log | 65,536 / 600 / 30 days | ring slots, events a minute, retention | 2 | events past 600 a minute are counted in `suppressed`, not stored | the ring overwrites; the window restarts each minute | not mutated here; sustained: `service::sustained_logs_cross_the_ring_and_drain` |
| A copy's messages to the Trash without the owner's word | 20, or one in 20 of those copied that were still there before, if that is more | `copy/gone.rs`, `FEW` and `SHARE`, over all runs since the last word was used; the store counts, `copies.gone` and `copies.agreed`. Nothing is lost by it, so this is about surprise and work: 20 are looked through in the Trash in a minute, and who tidies up between two runs seldom deletes a twentieth of all mail, while a source that was emptied lacks nearly all | 2 | none goes there; the state is `asks before moving to the Trash`, and the report names the number and the folders | `account-copy` with `--trash` and the number | not mutated here; `following::the_brake_counts_over_all_runs_until_the_owner_agrees` |

## What can fill

A count that only rises, or a table that only fills, must never be what ends
the mail. Bookkeeping refuses and repeats nothing: it goes in the transaction
that adds more of it, or its number follows from something that has a limit of
its own. The table lists everything the store keeps. `src/tests/limits.rs`
compares it with `mail.tdb` and with every guard of `statements.tdb` that
refuses for room (`quota`, `capacity`, `busy`, `rate_limited`), so that nothing
new can come without a row here. `tddb/tests/lasting.rs` in td-mta runs mail
through a store whose every number of 1,024 and 256 is 4, with failures and
repairs and without the network's time, and shows that nothing is refused or
sent twice and that what is over leaves no row behind.

Only giving up on a message that could not be sent waits for the network's
time. Everything else here that goes by age goes by the store's own clock.

| What is kept | Its room, and what refuses past it | What adds | What removes, and when that does not run | When it is full |
| --- | --- | --- | --- | --- |
| accounts | 64-bit sequence: `publish_begin`, `receive_deliver`, `receive_notice`, `attempt_claim`, `relay_begin`, `copy_begin`; as many as the configuration names | every change counts up; `account-create` | nothing; a million changes a second last 500,000 years | - |
| blobs, account_usage, blob_search | the account's bytes and bodies: `receive_deliver`, `receive_notice`, `draft_create`, `submission_publish`, `upload_publish`, `notice_publish` | a message in, a draft, an upload, a sent copy | the person's deleting; what is sent, 30 days after its end; an upload, below. The copy in a folder and the one sent are one body | receiving answers 452, writing `overQuota`; before that `status` says `account-nearly-full` |
| emails, memberships, keywords, threads, thread_anchors, mailbox_threads, mailbox_counts, smtp_receipt_recipients, email_authentication, email_dkim_signatures | none of their own: a message has a bounded number of each, and one request `keywords_add`, `keywords_remove` | a message | the message's deleting | - |
| mailboxes | 10,000 an account, counted by td-mta; `mailbox_create` and `account_folder` for an id that was used | a folder made; an account made | the person's deleting; those with a role stay | `overQuota`; mail comes as before |
| leases | the account's bytes of uploads a day: `upload_publish` | an upload | a day later, by the store's clock: each upload removes some, one that finds no room all, and the relay every ten minutes | an upload answers 507 until the first is a day old |
| submissions, recipients, submission_routes | the account's queue, messages and bytes that wait: `submission_publish` | a message handed in | the queue is left when the smart host has taken it for all, when it is taken back, or when the report to its sender is stored, at the latest after five days, which waits for the network's time; the rows go 30 days after the end | `overQuota` on handing in; before that `unsent-mail`, and `no-network-time` |
| submission_attempts, attempt_final_reservations | one under way for a route: `attempt_claim` | a try | the relay: an hour after the end, 64 a time, and all with the message; a relay that starts settles what another left | the relay waits for its own try |
| submission_expiry_receipts | none; `submission_retire` waits for those of its message | a message given up | the next message given up or sent, 64 at a time, after an hour | a message is forgotten an hour later |
| queue_expiry_progress | one row, one batch a second: `expiry_batch_publish` | giving up | - | the relay sends meanwhile, and goes on giving up a second later |
| route_owners | one row a route, one relay at a time: `route_claim` | the relay's start | the lease ends after 30 seconds without its relay | another relay waits |
| route_health | one row a route | the first failure | a success clears it; its count stops at its type's end | the longest wait, an hour, stays the longest |
| changes | none | every change | upkeep, every 30 seconds, down to the last 50,000 of an account | the store grows while upkeep is away, which `services` shows |
| devices | 256 that may be used, an account: `device_create` | `device-create` | `device-revoke`; the row goes with the next one made after 30 days | the command says so |
| config_materials, material_bindings, certificate_bindings | none: what one configuration names | a password or certificate set | the next selection | - |
| config_versions, config_selection | none: the texts of the last 32 selections, at most 192 KiB each | an operator's change | the next selection, 64 at a time | - |
| acme_profiles | 16: the server's certificate and those of 15 hosts that serve a policy | `accept-terms` for a new name, `mta-sts-set` for one more domain | `accept-terms` and every change of the configuration first forget those that nothing needs; `mta-sts-set DOMAIN off` makes room | - |
| application_logs, application_log_state | a ring of 65,536, and 600 a minute | an event | the oldest is written over; 30 days | events past 600 a minute are counted, not kept |
| copies | one row an account, with one report; one of them open, in the store: `copy_open` | `account-copy` | nothing; the copy that is open ends, or `account-copy-stop` | the command names the account whose copy is open |
| copied | none: a row for each folder, thread and message there | the copy | one of a folder whose place another took; else none | the store grows by the row and its index, about 400 bytes a message |
| store_identity, runtime_barrier, services | one row, one row, one a service | setting up | - | - |

What td-db keeps for it all:

| What is kept | Its room | What adds | What removes | When it is full |
| --- | --- | --- | --- | --- |
| The store's file | `max-size`, and the disk | everything | what is removed gives its room back to the store | receiving answers 451 and the sender tries again; before that `status` says `store-nearly-full` |
| Commit, log and object numbers | 64 bits | every change | nothing | - |
| Operation receipts | none | every write | td-db-server's writer, 1,024 a step, after an hour | the store grows by about 100 bytes a write |
| The trigram index's document numbers and its total | 32 bits | a message | document numbers are not used again; the total falls when parts are merged | past 2^32 word parts, three to four million messages, the merges stop: mail still comes, searching slows |

## What holds each scan

A command that reaches a `scan` before it is through fails, now and every time
after, so each needs a reason why it cannot. `src/tests/limits.rs` compares this
table with the scans of every command. A query needs none: at its `scan` it ends
the page and goes on with the next.

| Command | Its scans | What holds them |
| --- | --- | --- |
| release_canceled | 1,001 / 1,001 | a message's recipients, numbered 0 to 999 by the check of `recipients`, and the end |
| route_health_reset | 1,001 | the same |
| submission_expire | 1,001 | the same |
| recovery_quarantine | 1,001 | the same |
| attempt_settle | 1,001 / 1,001 / 1,001 / 4 | the same; the last is as `notice_publish`'s |
| submission_cancel | 1,001 / 1,001 / 4 | the same; the last is as `notice_publish`'s |
| notice_publish | 4 | two queued messages of one body, each an entry and a row, of which one is enough |
| account_folder | 257 | the few folders that a new account has so far |
| copy_mailbox | 5 | two folders of one role, each an entry and a row, and the end: td-mta gives no role to a second one |
| keywords_add | 1,280 | 1,024 memberships, which the statement has counted before, and the ends of its 256 messages |
| keywords_remove | 1,280 | the same |
| attempts_reclaim | 128 | the 64 attempts it is given, and their ends |
| expiry_batch_publish | 17 / 17 / 17 | the eight messages, two visits each, that the same transaction gave up on, which the statement has counted before |
| acme_forget | 49 / 17 | three logins with 16 certificates each, which `bindings_clear` holds; the 16 slots of `acme_profiles` |
| materials_prune | 1,024 | the two secrets of the configuration in use, and one or two for each operator command that ended between storing them and using them: 64 of those go with each selection |

## Category 3

- **Pages evicted between sends.** td-db pins every page a run reaches
  and refuses the page past half the frames `Aborted(Footprint, call)`
  (td-db DESIGN.md §12, the resend contract), so a Txn commits within
  ceil(P/256) sends or is refused deterministically, 16 sends at most
  at the default cache. What remains is load: pages are unpinned
  between sends, and a Txn whose pages other work evicts faster than
  256 a send does not progress; td-db does not pin across sends.
  `Writer::publish` sends such a Txn at most `write::READ_RETRIES` more
  times and takes Footprint as final.
- **Budget that is not about reads.** Visits, row writes, tree
  operations, log payload, a result past 16 KiB (`MAX_RESULT`), cursors,
  blob changes and queued foreign key checks (16,384 checks or 512 KiB)
  past their bounds answer `Aborted(Budget, call)`,
  deterministically. These are final for that request.
- **Trigram merges that cannot finish.** Search-row inserts answer Busy
  while 1,024 rows pend and only merge steps drain them; a merge step
  that cannot commit leaves search preparation Busy. Even a one-unit
  merge cannot pass a damaged pending part. A checkpoint leaves it
  blocked. `Writer::publish` asks a busy store again until its caller's
  time is over, not a number of times.
- **A snapshot's blob handles.** `search_descriptors` can return more
  than 1,024 distinct blob ids across calls. `Handles` ends the page.
  td-mta must discard the incomplete page and recheck account state in a
  new snapshot before continuing. An operation requiring one snapshot
  must refuse if it cannot stay within the limit.
- **Scans.** A command walking past its `scan` aborts Budget at every
  send, so no command's scan may rest on a cap the configuration sets or
  on how many rows an account happens to keep: what a scan walks is held
  by a key's own check, by the length of an argument, or by the same
  transaction. "What holds each scan" names it for each command.
- **Deletes whose bound rests on a cap.** A capped delete with a check
  or a foreign key after it fails when rows pass its `limit`, from an
  import, a restore or a raised configuration ceiling, and then at every
  publication of its kind: `bindings_clear`'s 537 and 48
  (on three logins' slots, `require none`); and the deletes before
  `delete from emails` in `email_destroy_wide` (256 memberships,
  1,024 keywords, one anchor, 1,000 receipt recipients), whose
  leftovers keep the email's foreign
  keys (memberships, keywords, thread_anchors and
  smtp_receipt_recipients reference emails without a cascade).

  The `scan 1001` walks over a submission's recipients
  (`submission_cancel`, `attempt_settle`, `release_canceled`,
  `submission_expire`, `recovery_quarantine`) are
  not of this list: mail.tdb's `check (ordinal <= 999)` and primary
  key hold every submission, an imported or restored one included, to
  1,000 recipients, so the walks are whole while the check stands.

  The query `notice_candidates` (10,001) rests on the queue's 10,000
  submissions; a query past its scan ends its page partial and
  continues, so it slows rather than fails.

## Parent deletion

Each capped receipt delete that retires a parent checks for remaining
rows in the same transaction. `submission_retire` returns Capacity so
the caller can retire it once its receipts have aged an hour and been
swept.
