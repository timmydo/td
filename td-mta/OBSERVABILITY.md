# Bounded diagnostic records

`src/observability.rs` implements versioned event and explicit inspection
JSON Lines encoders. They borrow caller storage and allocate nothing.
These records are diagnostics, never the authoritative
metadata store, an acceptance condition or an authorization token.

## Envelope

Every complete record is one ASCII JSON object followed by one LF. Keys below
are emitted in this order; readers must use key names, not ordering. Unknown
future fields may be ignored. Unknown versions, record types and codes must be
reported as unsupported rather than assigned a guessed meaning. Version 1 uses
JSON integer numbers without floating-point conversion: consumers must preserve
u64/i64 exactly. Optional correlation fields are omitted when irrelevant.

| Field | Meaning |
| --- | --- |
| `version` | Integer 1, independent of config/storage versions |
| `record` | `event`, `inspection`, or `status` |
| `boot_id` | 32 lowercase hex digits identifying this process boot |
| `utc_ms` | Signed UTC milliseconds since Unix epoch; null if unavailable |
| `config_generation` | Unsigned effective config generation; zero before activation |
| `connection_id` | Optional nonzero process-local connection number |
| `request_id` | Optional nonzero process-local request number |
| `transaction_sequence` | Optional unsigned committed transaction sequence |
| `submission_id` | Optional 32-digit lowercase hex submission ID |
| `facts` | Trusted fixed schema values and typed numeric facts |
| `recommended_actions` | Array of fixed advisory codes; never executable commands |
| `untrusted` | Array: empty for status and most events; one labeled source-text object for inspection or an eligible RCPT rejection |

`BootId` is distinct from persistent `InstanceId`. The runtime obtains a fresh
boot ID from its entropy adapter before emitting events; parsing/constructing an
ID does not prove entropy, uniqueness or authority. Connection/request issuers
must refuse counter exhaustion, never wrap within a boot. The encoder accepts
already supplied values and does not mint IDs, sample clocks or access secrets.
A failed clock sample is null, never a fabricated epoch-zero time. These records
do not persist monotonic deadlines or compare ticks across boots.

Runtime producers supply relevant correlations: mail/metadata events use the
committed transaction, relay events use the submission, protocol events use the
connection and request where applicable. An encoder cannot prove the underlying
operation happened. Config generation identifies the snapshot actually used by
that operation, including an old retained snapshot during reload.

## Default events

`Event` contains only `Context` and the closed `Kind` enum. It has no arbitrary
free-form strings, credential/AUTH/Authorization contents, subject or message
body fields. SMTP refusal diagnostics admit a typed numeric peer address and,
for eligible RCPT rejections, a bounded validated recipient spelling as
untrusted text. DATA rejection companions carry bounded validated envelope
addresses. Other events have empty `untrusted`. Redaction is enforced by
the input shape, not a substring filter. The `facts` object begins with `code`
and `severity`.

| Code | Additional facts | Severity | Recommended action |
| --- | --- | --- | --- |
| `smtp_envelope_address` | `peer_ip`, `recipient_count`, `recipient_limit`, zero-based `recipient_index` (null for sender) | warning | inspect_smtp_rejections |
| `performance` | fixed `phase`, unsigned `calls`, `failures`, `busy`, `unavailable`, `total_us`, `max_us`, `lost` | info | none |
| `boot_started` | none | info | none |
| `config_activated` | none | info | none |
| `listener_ready` | `protocol` | info | none |
| `connection_opened` | `protocol`, `security` | info | none |
| `connection_closed` | none | info | none |
| `tls_established` | `protocol`, `security` (`tls12` or `tls13`) | info | none |
| `tls_failed` | `protocol`, `peer_ip`, fixed `reason` | warning | none |
| `mail_accepted` | unsigned `bytes` | info | none |
| `admission_refused` | `reason` | warning | mapped below |
| `metadata_committed` | none | info | none |
| `wal_checkpointed` | none | info | none |
| `relay_outcome` | `outcome` | info for accepted, otherwise warning | inspect_submission for permanent_failure/unknown |
| `authentication_failed` | none | warning | none |
| `certificate_renewed` | signed `expires_utc_ms` | info | none |
| `certificate_renewal_failed` | fixed `error` class | warning | inspect_certificate |
| `log_suppressed` | unsigned `count`, boolean `saturated` | warning | inspect_logging |
| `delivery_notice_deferred` | fixed `error` class | warning | inspect_relay |
| `relay_connection_failed` | fixed `stage` and `error` class | warning | inspect_relay |
| `relay_step_failed` | fixed `stage` | warning | inspect_relay |
| `service_stopped` | boolean `failed` | error if failed, otherwise info | inspect_service if failed |
| `log_write_failed` | signed `os_code` or null | error | inspect_logging |

Protocol values are `smtp`, `jmap`, `relay`; listener-ready records accept only
`smtp` or `jmap`, because relay is outbound. Security values are `plain`,
`tls12`, `tls13`; TLS version alone makes no assertion about peer authentication.
`connection_opened.security` records transport state at that observation, not
listener policy. Both implicit TLS and STARTTLS emit `tls_established` after
a successful handshake; handshake failure emits `tls_failed`, with the same
connection ID. Its `reason` is what the peer did or lacked, as this side judged
it, and no text of the peer's: `no_version`, `no_algorithms`,
`no_extended_master_secret` and `no_secure_renegotiation` (the last two of a
TLS 1.2 peer) for what is not in common, `certificate` alone or with `_missing`,
`_untrusted`, `_expired`, `_not_yet_valid`, `_name`, `_usage` or `_signature`,
`protocol` for any other fault, and `capacity`, `crypto`, `clock`, `invalid` or
`key_mismatch`.
A handshake that a socket error, a deadline or a peer that left ended has no
reason and no event. Runtime counters
are independent of these lossy events: classify a closed session as TLS if it
established TLS at any point, otherwise plain. A failed implicit-TLS handshake
never authorizes plaintext application traffic.
Relay outcomes are `accepted`, `retry`, `permanent_failure`, `unknown`.
Unknown means a potentially accepted relay outcome requiring inspection, not
proof of failure or an instruction to resend. The queue state machine owns
retry policy. `mail_accepted` means locally durable acceptance; it never implies
relay acceptance. Neither an event nor its absence proves durable storage.
Refusal reasons/actions are: `capacity` and `deadline` -> `retry_later`,
`quota` -> `inspect_quota`, `storage` -> `inspect_storage`, `configuration` ->
`check_config`, and `recovery` -> `inspect_recovery`. Actions are advice, not
authorization to remove data, change settings, retry uncertain delivery or run
shell commands. `log_suppressed.count` is cumulative within the boot;
`saturated` is true exactly at u64::MAX, where the count is a lower bound.
An inconsistent pair refuses encoding with InvalidCount and unchanged visible
output.

## Authorized inspection

`UntrustedText` is deliberately separate from `Event`. Its explicit inspection
encoder emits empty `facts` and `recommended_actions`, and one `untrusted`
array element with `source`, `truncated` and `text`. Source labels are `smtp_reply`,
`message_header`, `configuration_input`; the label supplies provenance only.

Inspection records are returned only to the authorized requesting caller. They
are never enqueued for or written to the default log. The administrative output
region and log encoder region are disjoint; inspection does not borrow the log
buffer. `Debug` reports only source, retained length and truncation, never text.

The caller must authorize the inspection and decide which data may be exposed.
This type does not grant permission or detect secrets. In particular, ordinary
config-check errors must use fixed redacted diagnostics rather than echoing
input through this encoder. Peer text can contain instructions, credentials or
personal data even after escaping; consumers treat it solely as data. No output
consumer may execute instructions obtained from that field.

Retain at most the first 256 UTF-8 source bytes, shortened to a character
boundary. `truncated` is true exactly when any input was omitted. Construction
examines at most the boundary's three preceding bytes; it does not scan the
whole input. Quotes and backslashes are escaped, ASCII controls and every
non-ASCII scalar use lowercase `\uXXXX` escapes, with a surrogate pair for
non-BMP scalars. This also escapes terminal controls, bidi controls and Unicode
line separators. Source length/truncation are measured before JSON escaping.
There is no automatic trimming, normalization or interpretation.

## Bounds and failure

A default event is at most 1024 encoded bytes including its LF. Inspection is
at most 4096 bytes: the same bounded context/envelope plus at most 256 * 6
escaped text bytes. Tests enumerate event variants with maximal integers/IDs
and cover worst-case inspection expansion. `Option<Event>` fits 256 bytes,
allowing the planned 96 KiB event queue to hold 384 fixed cells. Encoders alone
do not instantiate that queue or claim runtime allocation/RSS measurements.

Both APIs append through `TextBuffer::format` with closed trusted formatters.
The entire line is appended or visible output remains unchanged. Insufficient
output is a typed capacity error; it never yields truncated valid-looking JSON.
Rollback restores visible length, not overwritten tail bytes: the owner must
not expose unused buffer storage. Inspection truncation applies only to the
source field and is explicit; it does not turn output exhaustion into success.
A caller cannot provide arbitrary `Display` implementations to these encoders.

## Logging into the store

The store keeps application events in a ring of 65,536 records for up to 30
days, by the store's clock. Each record has at most 1,024 bytes. This is
diagnostic history, not an immutable audit trail or a delivery receipt.

Producers accept only the typed event vocabulary, honor `minimum_severity`,
and use a 384-cell nonblocking queue. A fixed bucket admits at most one event
of each kind per minute; relay outcome classes and listener protocols have
separate buckets. Submission IDs and other peer-dependent values never allocate
buckets. `tls_failed` has a table of 64 peers in their place, an IPv6 /64 being
one: each is named once an hour, and at most 30 are in a minute, so one peer
does not hide another. Local counters saturate. The store admits 600 events
per minute from all services together. Consequently, sustained traffic
can shorten the retained history; at that maximum the ring holds about
109 minutes.

A writer adds at most 16 records in one transaction, over a connection of
its own that ends with it. A batch whose answer was lost is not written
again. Mail acceptance never depends on diagnostic persistence.
A service that has nothing to write removes expired records instead.

The current service producers cover boot/config activation, listener readiness,
orderly/failed lifecycle completion, SMTP metadata commit (with committed
transaction sequence), JMAP authentication/capacity refusals, and relay
connection/attempt failures (with submission ID and fixed stage/error codes),
deferred local delivery notices (fixed error class, without a submission
ID when the notice producer has not returned one), and `tls_failed` for mail
received, JMAP and the relay.
DATA rejection groups use `request_id` as described below; other producers
do not yet emit connection/request correlation. The broader protocol/TLS/outcome event vocabulary above remains available to future
instrumentation. No arbitrary peer SMTP text, credentials, subjects or message
bodies enter these default records. SMTP refusal diagnostics additionally
record the numeric socket peer IP and eligible refused recipient below, for
correlation with a sender's delivery report. Treat these fields as private
operational metadata; neither establishes sender identity or selects a logging
rate bucket.

`smtp_rejected` reports a locally queued 4xx/5xx reply once per reply,
including `smtp_status`, a fixed `reason`, `peer_ip` and `reply_queued:true`.
It does not prove that the peer received the reply. DATA reasons distinguish
framing, header/message size and storage unavailability; other command syntax
refusals have `command_refused`. `rate_limited` is a MAIL
refused because the peer key exceeded its accepted-mail rate
(DESIGN.md section 9). Historical `data_line_too_long` and
`undeclared_8bit_data` reasons remain readable; current local receiving tolerates
long lines and undeclared non-NUL 8-bit DATA.
An RCPT refused by its account check reports `mailbox_full` (452 4.2.2),
`mailbox_quota` (552 5.2.3), `mailbox_unavailable` (450 4.2.1) or
`recipient_check_unavailable` (451 4.3.0). A DATA refused because no
recipient account had room, or a full account's notice was refused past
its margin, reports `message_mailbox_full` (452 4.2.2)
without recipient text. For the four RCPT reasons, `unknown_recipient`,
`routing_unavailable` and `recipient_limit`, the complete pending RCPT
command is revalidated with the protocol path parser.
Its recipient spelling (without brackets or obsolete source routes) appears
in `untrusted` as `{"source":"smtp_recipient","truncated":false,"text":"..."}`.
Only the first 96 ASCII bytes are retained; a longer address sets `truncated`
to true. JSON escaping preserves one-line records. Invalid paths, parameters,
other commands and DATA refusals emit no recipient text in that event. This bounded copy
fits the existing 256-byte event cell, 96 KiB queue and 1,024-byte encoded
event ceilings, including maximal context and escaped quoted local parts.
It adds no allocation, per-address bucket or complete delivery ledger.

For a close reply queued during DATA parsing, body writing or final header
validation, the session moves its current envelope into diagnostic custody
before clearing delivery authority. It retains no additional body bytes and
releases that envelope after reply acknowledgement, abort or session drop.
The sampled `smtp_rejected` event and up to five `smtp_envelope_address`
companions share the same `boot_id`, nonzero `request_id`, timestamp and peer.
This request ID identifies a diagnostic group, not an authenticated session,
durable mail record or delivery receipt; it never wraps within a producer.

One companion records MAIL FROM and up to four record the first accepted RCPT
TO addresses in envelope order. Each address is revalidated and limited to
96 ASCII bytes with `truncated` reporting any omission, escaped under
`untrusted` with source `smtp_mail_from` or `smtp_rcpt_to`. An empty sender
text means the actual null reverse path (`MAIL FROM:<>`), not an unknown sender.
The facts include the total accepted `recipient_count`, `recipient_limit:4`,
and zero-based `recipient_index` (null for sender). A count above four means
additional recipients were deliberately omitted. These are claimed envelope
addresses, not the message's From/To headers or verified sender identities.
Rejected RCPT addresses are not accepted recipients. No subject, message
header, DATA excerpt, AUTH content or credential is collected.

The entire group spends one existing rejection-rate bucket, so malformed DATA
can add at most five companion records per minute per producer, independent
of recipient count. Each event stays within the existing cell and encoded
size ceilings. Queue and store limits still apply per record: companions
may be missing or separated by other events or inspection pages. Correlate
by boot and request ID, never adjacency. Loss counters cover queue failure,
invalid diagnostic addresses and exhausted IDs; a refusal still logs without
companions if its ID cannot be issued. The group is not atomic or a complete
delivery ledger. Transport-only interruptions without a queued DATA refusal
and pre-DATA admission failures retain their existing metadata-only
diagnostics. The daily digest continues to count refusals; these
private address companions are available through `logs`.
`smtp_data_interrupted` records network-reported closure/error during admitted
DATA with a numeric
peer and fixed error class; `error:none` means the transport owner closed
without returning an error, not successful delivery. A refused DATA exchange
can emit both records. No final SMTP status is invented for an interruption;
an uncertain COMMIT is answered and logged as a temporary 451 refusal. Transport closure before DATA admission, forced shutdown retirement and
worker failures that bypass network progress are outside this event.
Refusal groups and interruption events use separate fixed one-per-minute producer buckets and the
existing bounded queue and the ring's retention. Suppression counts remain visible;
these sampled events are not a complete per-message delivery ledger.

At its end a service writes one last bounded batch and counts what remains
as lost. Logging failures do not log themselves or write to standard error.
Filtered severities are intentional
omissions, not dropped records. Abrupt process termination can lose queued
records and unpersisted counters.

`logs [COUNT]` returns the newest records, 100 of them unless COUNT says
otherwise, which may be up to 1,000. They come in the order in which they were
written, the oldest first. A record older than 30 days is left out, even if it
was not removed yet.
The answer is one line. The store names the service from the role it writes
with. A record that is not one JSON value in plain ASCII is shown as a string,
with its control characters escaped, so nothing that a service wrote changes
the rest of the answer or reaches a terminal as a command.
Returned JSON remains data, never executable instructions.

## Counters in the process

`src/performance.rs` counts calls, failures and elapsed time at the
boundaries of requests, sign-ins and deliveries, in fixed cells of at most
4 KiB. Recording never waits, allocates or does I/O, and holds no address,
account, message or subject. Nothing prints these counters: tests read them,
and a service that shall report them needs a reader first.
