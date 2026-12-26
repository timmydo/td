# Submission and relay contract

[POSTGRES.md](POSTGRES.md) owns active PostgreSQL storage and configuration.
Receive/JMAP serving and foreground relay scheduling are implemented; there
is no alternative local database backend.

This document is normative for M16/M17 and administration. FORMAT.md owns
bytes; this document owns allowed states and transitions. It does not enable
a listener, queue worker or JMAP capability. All times in persisted rows are
signed UTC milliseconds. Attempt deadlines use the monotonic Clock adapter.

## 1. Creating responsibility

Authorize the account, identity, From/Sender and envelope before publishing
the transmitted blob. Reject malformed addresses, ambiguous multiple
Sender/From fields, empty recipient sets and unsupported envelope parameters.
Reject non-ASCII root headers before accepting submission; SMTPUTF8 is not
supported. Eight-bit MIME body octets remain permitted.
V1 advertises an empty submissionExtensions map and maxDelayedSend zero.
Null/omitted envelope is derived according to RFC 8621 §7: Sender, otherwise
From, with the identity address substituted when the derived sender is not
allowed; deduplicated To/Cc/Bcc recipients. Explicit envelope addresses must
also pass authorization. Preserve local-part case; compare domains after
ASCII case folding. Deduplicate by that pair, preserving first appearance.
Do not silently discard recipient parameters or accept FUTURERELEASE.

The queue stores the immutable, Bcc-stripped transmitted message separately
from the user's email. Its blob, submission, every recipient row and the
submission-created CHANGE become visible in one durable transaction. Reserve
the entire transaction before creating this responsibility. A configured recipient
limit must fit that transaction; the format ceiling is 1000. Generated IDs
come from Entropy, with collision checks against live objects and retained
history. Do not deliberately reuse IDs; random 128-bit identifiers are not
a mathematical proof against collisions over unbounded deleted history.

sendAt is the creation time and expiresAt is exactly five days later by
checked addition. Reject an unrepresentable timestamp before publication.
Durable creation or a successful update (including cancellation) qualifies
for onSuccessUpdateEmail and onSuccessDestroyEmail. Apply these hooks to
every successful create/update/destroy item, never only to creation; v1
refuses client destroys, so none of those items qualify. Process their combined implicit Email/set once after
all EmailSubmission/set operations, with its separate response under the same
call ID. Its failure does not roll back a successfully created submission.
Deleting the visible Email never cancels delivery or changes historical
emailId/threadId in the submission.

## 2. Recipient state invariants

The row codec checks field widths and basic combinations. The transaction
validator additionally enforces this table. Reply fields hold actual SMTP
replies from the latest attempt that produced an applicable reply, normalized
by RFC 8621 §7; they are not local error messages. The replies of one attempt
share 128 KiB of a transaction to the td-db store: with more than 16 recipients
only the beginning of a long reply is kept, 655 bytes of it for 100. Keep
previous replies while a new attempt has not produced an applicable reply. A
new RCPT reply replaces rcptReply and clears dataReply; a new final DATA reply
then fills dataReply.
A MAIL refusal clears rcptReply and fills dataReply for its attempted batch;
a DATA-command refusal fills dataReply for its accepted RCPT subset. Only
negative MAIL/DATA-command replies use that message-level fallback, never a
positive MAIL reply or interim 354. Reset the local
diagnostic on dispatch. These historical strings alone never prove a current
attempt succeeded: the worker must collect and fence its own RCPT/DATA result.
attempt, attemptCount and lastAttemptAt are either all absent/zero or all present/nonzero.

| State | Phase | Next attempt | Meaning |
| --- | --- | --- | --- |
| Queued | None | Present | Never attempted; no replies, uncertainty or failure reason |
| InFlight | Prepared, Body or AcceptancePossible | Absent | One fenced worker owns this attempt |
| RetryWait | Final | Present | No attempt may have accepted; uncertainty false |
| Accepted | Final | Absent | Genuine final positive DATA reply durably recorded for this recipient |
| Failed | None if never attempted, otherwise Final | Absent | Definitive failure/expiry, with no earlier uncertainty |
| Canceled | None if never attempted, otherwise Final | Absent | Guaranteed no delivery, uncertainty false, reason Canceled |
| OutcomeUnknown | AcceptancePossible or Final; None for never-attempted Restored | Present while retry eligible, otherwise absent | Acceptance may have occurred; uncertainty true |

InFlight/Body and InFlight/AcceptancePossible require a positive RCPT reply
and absent dataReply: the new RCPT clears earlier DATA history before body
transmission, and interim 354 is not stored. Prepared may retain earlier
replies. After an attempt durably reaches Body, preserve its recorded RCPT
reply through all remaining phases and outcomes. A subsequent attempt may
record a new RCPT reply after its own Prepared commit.
Accepted requires positive RCPT and positive final DATA replies, reason None.
Failed requires a permanent SMTP refusal or Expired; route/authentication
failures cannot directly produce it. RetryWait requires at least one attempt
and a temporary/network/TLS/authentication/protocol reason, with uncertainty
false. Unknown uses Uncertain, or the later failure/expiry reason. It has a next
attempt exactly when the reason is neither Expired nor SmtpPermanent; a
permanent refusal stops retries while the uncertainty latch remains visible.
Restored is terminal with no next attempt: after backup recovery even a
never-attempted snapshot may omit later delivery. It uses None phase when
no attempt is recorded, otherwise Final, and never invents attempt history.
Only explicit owner recovery publishes this reason.
Other failure reasons preserve a retry until expiry, including route pauses. Any unsuccessful attempt with an earlier uncertainty latch
returns OutcomeUnknown, never RetryWait/Failed. InFlight
starts with reason None. The uncertainty bit is latched once any attempt may
have accepted; later definitive failures cannot clear it. Accepted may retain
that bit to expose an earlier duplicate risk. All state changes produce an
EmailSubmission-updated CHANGE in the same transaction, even when only local
diagnostics change. Mailbox/Email/Thread changes are added only when their
objects actually change (for example a local failure notice).

Explicit restored-store release instead renews the store epoch and advances
all history floors to their current sequence in the quarantine transaction;
old incremental states cannot cross this boundary.

Recovery's `recipient_sweep::Sweep` enforces the current-state combinations
above after local row-codec checks, along with exact ordinal coverage and the
completedAt/notification/whole-submission cancellation rules below. It checks
required reply codes and separators, not full JMAP normalization. This is a
final-view consistency check: retained replies do not establish transition
history, worker identity or a valid fence. Those remain transaction/dispatcher
obligations. Queue errors identify the submission and optional recipient ordinal.

PostgreSQL publication reuses that state validator for every submission affected by
submission or recipient PUT/DELETE, checking exact final ordinal coverage
with indexed reads before COMMIT. A group inconsistency rolls back the entire
transaction. The core also preserves existing immutable
submission/envelope identity, the uncertainty latch, retained attempt history
and one-way failure-notice state, plus an already-present completedAt, as
specified in POSTGRES.md. For an existing submission, None cannot advance
directly to Stored: Pending must commit first. An already completed
submission with None must retain None. With an initially consistent group,
first cancellation cannot introduce Pending: a final Canceled recipient
PUT for an existing None-to-Pending submission causes Conflict. The core
also preserves RCPT replies from existing InFlight/Body or
InFlight/AcceptancePossible rows until a later attempt commits Prepared. A
final Canceled row preserves both original replies, including from an
active Prepared or Body attempt. The core refuses revival or a new attempt
on terminal recipients, preserves Accepted/Canceled state, allows Failed
only to remain Failed or join whole-group cancellation, and keeps terminal
OutcomeUnknown terminal and uncertain. Terminal phase, uncertainty and
actual replies are fixed, with a reason change only for Failed becoming
Canceled; diagnostic text can still change.
A final DELETE of an existing Submission also requires completedAt in the
original row: completion must commit separately before removal. This
protects existing unfinished consistent groups, not retention age or
permission to destroy a completed record. Storing a Pending notice before
deletion remains a service obligation. The core compares final PUTs and
final Submission DELETEs with original rows before writing, so repeated
keys cannot reset history within a transaction. Full transition checks,
creation and deletion authorization, and attempt fences remain service
obligations.

## 3. Attempt and restart transitions

Each account/route pair dispatches at most one SMTP transaction at a time
across database instances. Each foreground process additionally retains one
outbound worker shared by its configured accounts. Different processes may
therefore deliver different accounts concurrently, including through the same
smart host. Route health and backoff are shared within each account/route pair.
Select
at most 100 eligible recipients for one attempt, in ascending ordinal order;
a submission with more recipients is dispatched in batches. All recipients
in that batch receive the same new random AttemptId and checked increment
of their individual attemptCount. Exhaustion pauses dispatch and requires
operator intervention; it cannot wrap or discard responsibility.

| Event | Required durable transition / restart interpretation |
| --- | --- |
| Dispatch due Queued/RetryWait/retryable OutcomeUnknown | Persist InFlight/Prepared, timestamp and attempt ID before connecting or issuing SMTP |
| RCPT 4xx/5xx | Save actual reply; temporary becomes RetryWait, permanent becomes Failed, except uncertainty keeps OutcomeUnknown; exclude from DATA |
| Positive RCPT then 354 | Persist InFlight/Body for exactly the accepted recipient subset before writing message body |
| Before terminator | Persist InFlight/AcceptancePossible before handing any DATA terminator bytes to a TLS/plaintext transport buffer |
| Positive final DATA | Atomically persist Accepted for every recipient covered by DATA before reporting local relay success |
| Final DATA 4xx/5xx | Save reply for that subset; RetryWait/Failed respectively, or OutcomeUnknown if an earlier attempt was uncertain |
| Disconnect/protocol failure before AcceptancePossible | Current attempt is safe to retry; abort/fence before RetryWait if certain, otherwise OutcomeUnknown |
| Disconnect/protocol failure after AcceptancePossible | OutcomeUnknown, uncertainty true, retry policy applies |
| Restart in Prepared/Body | No terminator could have been emitted; end attempt and schedule RetryWait (or OutcomeUnknown if already uncertain) |
| Restart in AcceptancePossible | OutcomeUnknown, uncertainty true, schedule retry |
| Restart in Accepted | Never dispatch this recipient again |
| Expiry before any further dispatch | Failed/Expired if certainty permits; otherwise OutcomeUnknown/Expired with no next attempt |

A MAIL/DATA-command 4xx/5xx that definitively refuses this message follows
temporary/permanent refusal for the attempted/accepted subset respectively;
retain its actual reply in dataReply as specified above, so a pre-body
message refusal can be projected without inventing an SMTP response.
Authentication refusal, bad certificates and DNS failures instead pause/back
off the route, retaining every pending recipient. No SMTP command is sent on
a failed TLS channel. Never send a DATA body to a subset not recorded in its
attempt. Close the connection after a partial/invalid reply that cannot be
classified safely. SMTP parser limits must refuse overlong replies, not turn
a truncated prefix into a successful status.

The shared SMTP wire reader also provides complete-reply normalization for
persisted RCPT/DATA reply cells. It reuses the strict CRLF, same-code multiline,
512-byte line and 16 KiB aggregate wire limits. After changing a continuation
separator to a space, it removes each later line's longest byte prefix shared
with the first normalized line and joins lines with one space, following
RFC 8621 section 7. The terminal CRLF is omitted; text whitespace is otherwise
preserved. The first line remains the reference throughout the reply.

The caller supplies a 512-byte line cell and one 4096-byte reply cell. Overflow,
malformed framing, mismatched codes and EOF before completion are sticky
failures. Neither a status code nor normalized text is exposed until the whole
reply fits and completes. Bytes beyond its final CRLF remain with the caller.
The reader grants no SMTP command/transport authority and does not activate a
relay loop; the driver must still bind the reply to its current transaction.

The prepared relay command exchange consumes an authenticated session and
sends exactly one MAIL FROM, RCPT TO or DATA command, without pipelining or
body bytes. Its explicit eight-bit MAIL variant adds BODY=8BITMIME only if
the retained verified TLS EHLO advertised 8BITMIME; otherwise refuse before
writing. No other extensions are supported. This capability permits eight-bit
MIME body octets, not UTF-8 envelope addresses or headers. The runtime must
admit a compatible immutable message before transmission; the command neither
converts content nor authorizes a queue phase. MAIL permits the empty reverse path; nonempty paths
use the existing bounded ASCII mailbox grammar. RCPT requires a nonempty
mailbox. Preserve the supplied local-part quoting/case and domain spelling;
validation supplies neither identity nor recipient authority.

A complete reply retains that same connection and exposes actual normalized
code/text, including negative statuses. The worker must classify status in
its current command/attempt phase and retain reply text before extracting the
session to advance; this syntax owner performs no queue mutation. Malformed,
oversized, incomplete or current-cell-tailed replies destroy the connection.
A positive DATA-command reply alone never permits body bytes: the Body subset
must be durably fenced first. Queue fences and scheduling belong to the relay
worker.

The prepared DATA transparency encoder consumes one declared immutable source
extent under the original work meter. It preserves source octets and doubles
a dot only at a line start, including the first source octet. Require strict
CRLF, at most 998 source content bytes per line, no NUL, and a final CRLF for
nonempty sources. The extra transparency dot does not count against the line
limit. Seven-bit mode refuses high-bit octets; eight-bit mode is only a caller
policy choice and grants no EHLO/MAIL negotiation evidence. It does not
repair line endings, re-encode MIME, validate headers, or acquire source
custody. `EmailSubmission/set` refuses a message that the encoder would refuse
even as an eight-bit body.

The encoder never emits a DATA terminator, even on completion. Its output is
provisional until consuming finish; any framing/work refusal requires discard
and transport abort. Only a later runtime owner may hand terminator bytes to
TLS after the exact AcceptancePossible subset and final-outcome reservation
are durable. This codec does not activate body transmission or queue workers.

The prepared body-transfer owner borrows an already admitted immutable
BlobReader and its original deadline/work meter, and retains the authenticated
TLS session. Its caller must first bind the source to the selected attempt,
choose a compatible MAIL/body mode, observe the actual 354, and durably fence
the exact Body recipient subset. An eight-bit request additionally requires
the retained TLS EHLO capability; this does not prove which MAIL command was
sent. These are trusted runtime obligations, not capabilities minted by a
body-reader implementation or the body-transfer constructor.

Encoded output accumulates in one 16384-byte caller cell, matching the TLS
plaintext write ceiling. Each turn reads at most one 4096-byte source cell,
performs one bounded DATA codec poll, or attempts one TLS operation. Source
implementations must bound their own I/O by the original deadline. Short
nonzero reads continue from the exact returned offset; early EOF, oversized
reads, length drift, malformed framing and work/time refusal abort the
transport. Completion consumes the codec and flushes all declared body output.
The retained BodySent has no terminator API: durable AcceptancePossible and
final-outcome capacity precede the terminator handoff, which only the
FinalResult owner performs.

Transaction and WAL reservations cover the whole selected batch and its CHANGE. The
maximum encoded recipient row is 9019 bytes; a PUT adds 12 operation-header
bytes and a 20-byte key. A 100-row update is 905100 bytes before transaction and
submission/CHANGE overhead, below the 1 MiB transaction ceiling. RESOURCES.md
accounts separately for retaining distinct replies while the remote peer
is slow; the shared writer staging cannot be held across a network round trip.
Before committing AcceptancePossible, hold both its transaction reservation and
a separate worst-case final-outcome reservation for the selected DATA subset,
including submission/CHANGE overhead. Only the phase reservation is consumed
by that commit. Keep the final reservation and refresh expected sequence under
the writer until result commit; Conflict cannot release this reservation.
Its deadline covers the remaining bounded SMTP attempt and commit allowance.
If these reservations cannot be obtained, abort before handing off terminator
bytes; do not create an uncertain outcome merely because admission is full.
Sync/I/O failure after handoff remains inherently uncertain despite capacity.

The relay publisher's durable logical final-result reservation is
specified in POSTGRES.md, [Durable final-result reservations (schema
27)](POSTGRES.md#durable-final-result-reservations-schema-27).
AcceptancePossible reserves the selected DATA subset's sequence and
alternative receipt capacity against every competing writer. Recovery or
expiry consumes the same durable claim atomically with its outcome. The
final DATA handoff also needs the local connection/work allowance and
preallocated reply evidence specified in POSTGRES.md, [Final-result capacity
reservation](POSTGRES.md#final-result-capacity-reservation).

If PostgreSQL COMMIT has an indeterminate result, retain the pending
operation and settle its durable receipt before retry, as POSTGRES.md specifies;
the worker must not append an alternative result or continue transmitting
after losing its durable phase fence. A crash between remote acceptance and
local durability is inherently ambiguous. Retries use identical transmitted
bytes/Message-ID, without assuming provider deduplication.

## 4. Retry, cancellation and retention

The minimum retry interval F is 300000 milliseconds unless the serving
process is started with `--minimum-retry-seconds` 1..300, which sets it
for that process alone. After failed attempt n (n starts at 1), nominal
delay is min(F * 2^(min(n-1, 4)), 3600000) milliseconds. Sample uniformly
from the integer interval [max(F, nominal * 9 / 10),
min(3600000, nominal * 11 / 10)] using Entropy; rejection sampling has a
limit of 32 entropy samples and failure pauses dispatch. Clipping the interval
before sampling avoids concentrating probability at either bound. Use checked
arithmetic. Entropy failure pauses dispatch; it does not discard or immediately retry a recipient. No free-text
SMTP retry hints are interpreted in v1. The persisted next-attempt UTC time
is bounded by expiry. If no eligible time precedes expiry, persist exactly
expires_at as a nonterminal expiry-wait marker, preserving actual replies and
uncertainty while retiring the active attempt. Dispatch requires both
next_attempt_at <= now and now < expires_at, so that equality can never send,
even after a backward clock change. Clock-guarded expiry later makes the
terminal transition. The marker is not a retry that bypasses minimum delay.

Route backoff uses the same bounds, shared across recipients. Bad credentials (a
530, 534, 535 or 538 to AUTH) require another configuration or an explicit
repair before dispatch resumes. So does a failed certificate verification, but
as long as something is due the route is also opened once an hour for one
attempt, since no password is sent before the certificate is verified.
Reconstruct a conservative
route delay from retained attempt/retry rows during the bounded startup
scan; configuration repair releases the pause but not the minimum interval.
After restart or a wall-clock discontinuity, require F monotonic
milliseconds before redispatching an attempted recipient. Newly queued messages may be
sent immediately on a healthy route. Evaluate expiry before dispatch; once
expired, a clock moving backward cannot revive a terminal row. M02c3 owns
scan/scheduler work ceilings. Persisting/rebuilding an index cannot itself
change these authoritative times.

A UTC discontinuity exceeding five minutes, whatever F, relative to
monotonic elapsed time pauses new dispatch and expiry before any more
terminal transitions. At startup terminal expiry waits for F of stable
samples and continuity with a clean relay checkpoint (POSTGRES.md, [Queue
clock checkpoint and
confirmation](POSTGRES.md#queue-clock-checkpoint-and-confirmation)). If the
clock cannot be established across restarts, verify database UTC and request
`queue-clock-confirm` after F. A detected discontinuity in a running relay
needs the same explicit confirmation. Every new process observes F again
before retrying attempted deliveries or publishing expiry. Process at most
one 100-recipient expiry batch per monotonic second, yielding to interactive
work; expiry is not one unbounded catch-up sweep.

Manual retry may move an eligible pending recipient earlier only after the
route and recipient minimum intervals; it cannot resend Accepted, bypass
expiry, resume a permanent refusal, or erase uncertainty. A new deliberate
submission is required to resend a terminal failure. Terminal OutcomeUnknown
keeps its duplicate risk visible until ordinary retention retires it 30 days
after completion; it is not silently retried after expiry.

Cancellation is submission-wide and atomic. Serialize against the worker
through the PostgreSQL account/attempt fence and retire every Prepared/Body
attempt before committing cancellation. The route-owner API closes its local
transport before commit. A separate JMAP process uses the durable fence:
the relay closes on its next refused admission and cannot acquire
AcceptancePossible after cancellation. Already buffered partial body bytes
cannot complete SMTP delivery without that terminator authority.
Refuse if any recipient is Accepted, has uncertainty, or is currently in
AcceptancePossible. An already wholly Canceled submission is an idempotent
success. Before fencing or changing rows, compute and reserve the complete
cancellation transaction, retaining durably committed replies. A reply
received but not yet committed by a worker enters retained history only if
that worker commits it before the cancellation fence. Refuse with
cannotUnsend (CLI limit reason) if the transaction cannot fit the
byte/operation ceiling or obtain capacity;
never split cancellation or discard replies to fit it. Thus up to 1000 fresh
queued recipients can cancel together, but a large attempted submission with
long reply history may require explicit refusal. Failed recipients with no
uncertainty can become Canceled together
with all remaining recipients: the guarantee is that no recipient received
the message. This also permits canceling an already completed, wholly Failed
submission; the record keeps its completedAt and retires on the same
schedule, and the cancellation does not itself authorize record deletion or
a rewritten retention timestamp. Cancellation preserves an existing Pending or Stored failure
notice and its historical Email ID. It does not create a new notice merely
because a recipient became Canceled; recovery therefore permits all three
notification states on a completed, wholly Canceled submission.
Neither CLI nor JMAP offers partial cancellation in v1. A later
worker result with an old attempt/fence is rejected before writing state.

completedAt is set once every recipient has no future dispatch obligation;
it is a wall-clock observation and can precede sendAt after a clock step.
Once present, preserve that exact timestamp in every subsequent submission
update, including cancellation and failure-notice updates. Retain completed
submission records and their blobs for at least 30 days after completion by
default, whatever their recipients' outcomes; the relay then retires them,
with their attempts and receipts (POSTGRES.md, [Retention of settled
submissions](POSTGRES.md#retention-of-settled-submissions)). A submission
counts against its account's 1,000 submission slots and 256 MiB of distinct
transmitted blobs until it is completed and no failure notice is owed for
it; while it is only retained it counts for neither. (The PostgreSQL store
counts it until it is retired.) The first exhausted limit blocks new
submissions until one of them is completed.
Retired delivery attempts and their receipts of any
submission are reclaimed sooner, at a later attempt publication
(POSTGRES.md, [Reclamation of retired
attempts](POSTGRES.md#reclamation-of-retired-attempts)); each recipient
keeps its own attempt count, replies and uncertainty. Failed and terminal
OutcomeUnknown records retire once their failure notice is stored, so an
outcome-unknown record's evidence is kept for that window only. Ordinary
retention never deletes pending responsibility: an uncompleted record, a
pending notice, an active attempt or a final reservation. Manual JMAP
destruction is forbidden for all submission records; record destruction does
not mean cancellation (RFC 8621 §7.5).

When a submission becomes terminal with any Failed/OutcomeUnknown recipient,
set notification Pending in the same transaction. A local account-only
failure email and notification Stored + notificationEmail are committed in
one later transaction; retry Pending on local storage failure. Its Email ID
is historical after user deletion, so a deleted notice is not generated
again. The foreground PostgreSQL publisher implements these notices as
unread Inbox mail, with bounded publication and restart semantics in
POSTGRES.md, [Local terminal-delivery
notices](POSTGRES.md#local-terminal-delivery-notices). It never schedules a
notice for SMTP delivery. Never notify an external inbound reverse path.
Retention retires a Failed or OutcomeUnknown record only after its notice is
stored. A full account still stores it as a compact report, charged within a
fixed margin past the quota (POSTGRES.md, [Compact failure notices and the
quota margin](POSTGRES.md#compact-failure-notices-and-the-quota-margin)), so
while that margin lasts the notice does not hold the record and its quota
back.

## 5. Standard JMAP projection

Expose precisely RFC 8621 §7 fields; internal states/reasons belong to CLI
and logs. identityId/emailId/threadId and sendAt never change with retries.
Envelope addresses preserve the committed order; parameters are null.

| Property | V1 projection |
| --- | --- |
| undoStatus | final if any recipient is Accepted; canceled if all are Canceled; pending otherwise (a cancellation attempt can return cannotUnsend) |
| deliveryStatus | A map for recipients with actual applicable SMTP replies; empty object before any are known (v1 supports this property) |
| smtpReply | Latest applicable RCPT reply, except a later message refusal (MAIL, DATA command or final DATA) uses dataReply; no invented reply for local/DNS/TLS/expiry errors |
| delivered | Accepted -> unknown; any uncertain recipient -> unknown; retryable/active certain recipient -> queued; certain Failed/Canceled -> no, when a reply entry exists |
| displayed | unknown for every entry |
| dsnBlobIds, mdnBlobIds | Empty arrays; v1 does not correlate received reports, which remain ordinary email |

An accepted smart-host transfer never proves final mailbox delivery and
never yields delivered=yes. A retry before RCPT preserves the last actual
reply and its map entry; attempt state still advances through CHANGE. A
positive RCPT reply only permitted a DATA attempt: it can remain the last
actual reply when a later local expiry makes delivered=no.
For local expiry/cancellation with a previous actual reply, preserve that
reply and project the terminal status; local cause remains in diagnostics.

RFC 8621 §7 permits undoStatus to remain pending even when cancellation can
be refused; final is evidence of relay to at least one recipient. Its
deliveryStatus definition covers known recipient status, and smtpReply is a
non-nullable String. A local failure with no applicable SMTP reply is visible
through the retained queue record/notice, without synthesizing an SMTP reply.

Only pending -> canceled is a client-writeable undoStatus transition (and
idempotent canceled -> canceled succeeds). Unsupported updates receive
invalidProperties; a refused pending cancellation receives cannotUnsend.
Known destroy IDs receive forbidden; unknown IDs receive notFound. Standard
ifInState processing precedes object operations. Creation errors use the
standard missing Email/Identity invalidProperties, invalidEmail with all
identified invalid Email properties (including ambiguous From/Sender),
tooLarge with maxSize,
tooManyRecipients with maxRecipients, noRecipients, invalidRecipients with
its address list, forbiddenMailFrom, forbiddenFrom and forbiddenToSend where
applicable; storage/admission errors follow API.md.

Queries implement identityIds/emailIds/threadIds/undoStatus, after inclusive
and before exclusive against immutable sendAt. Support both sentAt (the
comparator spelling printed in RFC 8621 §7.3) and sendAt as aliases for that
timestamp, plus required emailId/threadId sorts; ascending raw SubmissionId
breaks ties. Do not invent a sentAt object property.

## 6. Required implementation evidence

M16/M17 fixtures must cover every transition and crash row above, partial
RCPT subsets, distinct long replies, all-1000-recipient batch progress,
cancellation-frame fit/refusal, retained final-outcome reservations, clock
validation and bounded expiry catch-up, successful cancellation filing hooks,
earlier uncertainty followed by refusal/expiry/acceptance, writer sync failure,
lost final replies, cancel-versus-terminator fencing, old worker results,
clock steps, route repair, retained replies after pre-RCPT failure, lost JMAP
replies and separate filing failure.
Each test observes recovered rows, transmitted bytes and the exact JMAP
projection. M22 uses td-mail for creation and paginated lost-response lookup.
These are acceptance requirements, not claims of passing protocol tests today.

Source: [JMAP Mail, RFC 8621 §§7–7.5](https://www.rfc-editor.org/rfc/rfc8621.html#section-7).
