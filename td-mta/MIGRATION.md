# Provisional JMAP migration

The owner decided that td-mail is the only client whose flows migration
preserves: IMAP, POP and SMTP client submission compatibility are not
migration requirements, and open connections seen on a source do not widen
that scope.

`td-mta migration export` creates a resumable archive from an authenticated
HTTPS JMAP account. `migration verify` checks that archive offline. These
commands do not modify the source, freeze delivery, or approve a domain
cutover. No command here writes into a store: SERVER.md, "Moving an account
in", says how an account reaches this server.

Create an empty mode-0700 archive directory under a private, stable parent.
The password file must be mode 0400 or 0600 in a mode-0700 directory owned by
the invoking non-root operator. One final LF or CRLF is removed. Credentials
are never accepted as command arguments or printed in diagnostics.

```text
td-mta migration export --archive /home/operator/mail-archive \
  --max-bytes 10737418240 \
  --session https://mail.example.test/.well-known/jmap \
  --account SOURCE_ACCOUNT_ID --username user@example.test \
  --password-file /home/operator/private/source.password

td-mta migration verify --archive /home/operator/mail-archive \
  --max-bytes 10737418240
```

Use the source JMAP Session's account ID, not an email address unless that
server uses the address as its ID. An optional `--ca-file PATH` supplies PEM
roots for this command only. Otherwise it uses the normal public roots.
Session, API and expanded download URLs must all use the original HTTPS
origin. Redirects, plaintext HTTP and cross-origin credential forwarding are
refused. TLS hostname and chain verification remain enabled.

HTTP 429 and 503 temporary admission/service refusals are retried at most
four times after one, two, four and eight seconds. Each attempt consumes the original request
count and 24-hour operation deadline. Redirects, other HTTP statuses, TLS,
framing and transport failures are not retried. Status is checked after
bounded headers and before invoking any JSON or body sink, so a retry
cannot retain an error body or append it to message bytes. Each refused
connection is discarded. Backoff never renews an operation's deadline.
The command logs each refused HTTP status number to stderr, without URLs,
credentials, response headers or response bodies.

Repeat the identical export command after an interruption. The archive binds
its generated source-instance identifier to the session URL, account and
username. Reusing it for another account or source is refused. The operator
must start a new archive if the same endpoint/account is replaced with a
new server database; JMAP has no universally available server-instance ID.

The exporter re-enumerates metadata and reuses a completed body's retained
source email ID/blob ID/size mapping only after checking its byte count and
SHA-256. It preserves identical messages with distinct source IDs as separate
manifest objects, even when they share the same physical body file. Folder
hierarchy, full memberships, received-date strings and keywords are retained.
Raw files are streamed without MIME rewriting. No settings, identities,
passwords, rules, contacts or calendars are exported.

Enumeration uses Mailbox/query and per-mailbox Email/query, with source-ID
deduplication. A correctly correlated Mailbox/query `unknownMethod` response
permits bounded Mailbox/get with `ids: null` instead. This supports td-mta
rollback exports. Other errors never trigger that fallback. The get-all result
must match the original Mailbox state, contain unique IDs within the folder
ceiling, and have no missing objects. It deliberately does not treat an empty unfiltered Email/query
as proof that the account is empty. This is per-mailbox coverage, not an
independent proof that the server has no orphaned or inaccessible messages.
The manifest and successful JSON report explicitly say `provisional` and
`cutoverReady: false`. Account Email and Mailbox states must match before,
during and after enumeration; changes cause failure and require a rerun.
There is no live changes-feed convergence. An export grants no
authority to delete anything.

# Account-wide inventory check

After exporting a quiet source, compare its retained message IDs with a
separate account-wide query:

```text
td-mta migration inventory --archive /home/operator/mail-archive \
  --max-bytes 10737418240 \
  --session https://mail.example.test/.well-known/jmap \
  --account SOURCE_ACCOUNT_ID --username user@example.test \
  --password-file /home/operator/private/source.password
```

The URL, account and username must match the retained source binding before
any network request. The command checks both retained Email and Mailbox
states before and after a paged Email/query with `minSize: 0`. RFC 8621's
nonnegative minimum includes every valid Email size, including zero. This
avoids relying on an empty unfiltered query; an unsupported filter fails the
check without falling back to a narrower enumeration. Every page must have
the same query state and total, the expected position, and unique IDs within
the existing limits. The final ID set must exactly equal the manifest's.
Omitted, additional or duplicated IDs and changed source states refuse.

The JSON report binds the result to the manifest digest, source and retained
states. Coverage is the authenticated account view, not proof of access to
hidden accounts or inaccessible messages. Confirm source access separately
before a cutover. It does not rewrite the manifest or delete mail.
`bodyDigestsVerified: false` means this command does not rehash archive bodies;
use `migration verify` for that. `cutoverReady: false` remains explicit.
A failed check grants no deletion authority. Refresh the export after source
changes, and resolve an ID-set mismatch before using it as a final inventory.

# Comparing independently exported accounts

Export and verify both quiet endpoints, then compare their private archives:

```text
td-mta migration compare --archive /home/operator/source-archive \
  --against-archive /home/operator/target-archive --max-bytes 10737418240
```

The two directories must be distinct; the command holds both cooperative
archive locks and applies `--max-bytes` independently to each. It contacts no
server and writes no mail. Both source bindings and manifests must validate.
A successful result also rehashes every distinct referenced body in both archives.
Missing, corrupt, public or linked body files refuse success.

Comparison ignores server-assigned object IDs. It matches folders by their
exact name and complete parent hierarchy, then compares roles, sort orders
and subscription flags, including empty folders. Separate path components
are encoded unambiguously; a slash inside a name is not a hierarchy separator.
Duplicate sibling paths are ambiguous and refused. Bounded SHA-256 parent
fingerprints avoid materializing every full path for deep hierarchies.

Messages compare by raw-body SHA-256, byte length, received time, full folder
membership and keywords. Counts are retained for identical messages, so a
missing duplicate cannot be hidden by set deduplication. Received times use
an exact millisecond representation; submillisecond information
is refused. Keywords are compared after ASCII case normalization, with
case-fold collisions refused. Message order and JSON property order do not
matter. Derived thread IDs, blob IDs and MIME part IDs are not portable
source metadata and are not compared.

`archives-match` binds both manifest digests and source bindings in its report,
with message/folder counts and `bodyDigestsVerified: true`. A mismatch exits
unsuccessfully with a fixed diagnostic; it never repairs either side or grants
deletion authority. An archive comparison is historical: run the separate
`migration inventory` check against each endpoint while it remains quiet.
It does not cover accounts outside those authenticated views, provider routes,
credentials, rules or server settings. `cutoverReady: false` remains explicit.

# Archive and bounds

Version 1 uses `source.json`, `manifest.json`, SHA-256-named `.eml` body files
and SHA-256-of-source-email-ID `.json` resume records. Remote identifiers are
never used directly as filenames. `manifest.json` contains the complete
source binding, baseline states, selected JMAP metadata and body digests.
Verification checks source binding, unique object IDs, folder references and
cycles, memberships, sizes and raw-body digests. During one locked verification,
each physical body file is hashed once; every repeated reference must declare
the same size, and message counts and logical bytes still include duplicates.
No successful-body cache survives the command. Digests detect accidental
corruption; an operator who can rewrite an archive can rewrite its digests.

A cooperative exclusive `LOCK` protects export and verification. Files are
private regular files, never symlinks, under the existing trusted stable-path
contract. The same owner must not concurrently replace directory components.
New files are synced before rename and the directory is synced afterward.
A completed body precedes its resume record. A new manifest replaces the old
one only after successful enumeration and unchanged final source states.
An abandoned `partial` file is removed under the lock on the next invocation.
A failed run can leave reusable bodies and the previous completed manifest;
verification always describes that retained snapshot, not the current server.

`--max-bytes` is required and bounds all retained archive file bytes plus a
new temporary file, up to 1 TiB. It includes old bodies and resume records;
there is no automatic deletion of historical bodies. Filesystem metadata and
allocation rounding are outside this logical-byte budget. Leave disk space
for those overheads. Replacing a manifest temporarily needs room for both
versions. There are at most 210,000 archive entries, 100,000 distinct source
messages and 4,096 folders. An archived message is at most 64 MiB; JSON responses are
at most 8 MiB, accumulated source metadata 16 MiB, and a serialized manifest
32 MiB. Oversize or unrepresentable objects fail the command, never disappear
silently from a successful snapshot. Message metadata, including the archive
size ceiling, is validated during enumeration before any bodies are downloaded.
Incoming SMTP, uploads and newly composed submissions have a ceiling of their
own, 50 MiB.

Requests have a 60-second deadline, bounded DNS and connect attempts, a
24-hour invocation network deadline and a 200,000-request ceiling. Successive
requests wait at least 200 ms after the preceding response, within the same
invocation deadline, to stay below td-mta's per-peer authentication ceiling.
Other traffic can still exhaust that shared allowance: HTTP 429 and 503 use the
bounded retry policy above; other non-200 responses stop export. Retained
bodies can be resumed. HTTP headers are
limited to 16 KiB and 100 fields. Bodies accept Content-Length,
chunked framing without extensions/trailers (at most 65,536 chunks), or clean
TLS EOF. Compression, ambiguous framing and truncated bodies are refused.
Sink bytes are provisional until the entire response succeeds. ACME uses
the same transport with its existing shorter deadline and smaller body cap.

Compatibility checks against an independently run Stalwart instance are
manual operator evidence. Stalwart is not a repository build or test input.
