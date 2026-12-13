# td-forge

td-forge is a self-hosted Git forge for Linux. A developer can publish a
repository, accept private contributions, review them from a phone or a
workstation and authorize individual landings. A coding agent is one
kind of contributor. An ordinary Git client is sufficient to contribute.

This is the target contract for td-forge and its native Git library,
td-git. The **available surface** below is the implementation boundary.
The rest describes the constraints on services as they are added.

## Available surface

`td-forge upload-pack FILE|DIR` serves one already published snapshot over
standard input and output. It implements the stateful Git v0 discovery
and fetch exchange in Rust. A client can list refs, clone or update an
existing clone. The server requires neither a Git installation nor a
working copy. It opens no listener and has no push, login, repository
management or web endpoint yet.

Build from this checkout with stable Rust and Cargo on Linux. The
repository's test runner needs td-builder for tests. A release build and
the resulting executable work independently of that runner.

```text
cargo build --release --locked --manifest-path td-forge/Cargo.toml
```

For a local round trip, from the root of a repository with a public
`main` branch, choose a fresh directory outside the repository. Set
`forge` to the absolute executable path and `out` to that directory.
Use paths without shell metacharacters or spaces for this example.

```sh
git bundle create "$out/public.bundle" refs/heads/main
"$forge" import-bundle "$out/public.bundle" "$out/snapshot"
"$forge" cat-object "$out/snapshot" "$(git rev-parse refs/heads/main)"
git ls-remote --symref --upload-pack="$forge upload-pack" "file://$out/snapshot"
git clone --no-local --upload-pack="$forge upload-pack" "file://$out/snapshot" "$out/client"
```

The first command is an example of preparing input with an existing
client. The executable consumes the Git interchange format directly.
See [bundle format](https://git-scm.com/docs/gitformat-bundle) and
[pack transfer](https://git-scm.com/docs/gitprotocol-pack).

### Offline snapshot verification

`td-forge verify-bundle FILE` reads one operator-selected snapshot and
prints the object format, tip, branch, object count and delta count on
success. It writes no repository state. Run it once before installing
the immutable file. Fetch sessions skip this work.

td-git checks the [pack format](https://git-scm.com/docs/gitformat-pack),
trailer digest, entry count, declared sizes and each zlib stream with
its Adler-32. It requires a 32 KiB window and no preset dictionary. It
groups deltas by base offset or object ID, then walks from whole objects
through their descendants. This resolves forward references and keeps
only the active chain of reconstructed bodies. Every entry must resolve
inside the pack. The verifier hashes the canonical type, size, NUL and
body of each object, rejects duplicate IDs and requires the advertised
tip to identify a commit. The resulting in-memory index lists object
IDs, types, pack offsets, sizes and delta depths in ID order.

The verifier admits packs up to 256 MiB with at most 500,000 entries.
Inflated entries, including delta programs, may total 512 MiB.
Verification and individual lookups each share a limit of 1,048,576
DEFLATE blocks across the entries they decode. Each entry and each
reconstructed object is limited to 64 MiB. Delta depth
is capped at 64 with at most 256 MiB of results along one active path.
All final object bodies together may total 8 GiB. These are data limits.
Allow additional memory for allocator capacity, indexes and hash scratch.

The snapshot must contain exactly the objects reachable from its tip.
td-git records typed links while each reconstructed body is available.
After resolving all deltas it walks the graph iteratively, rejecting
cycles, missing objects, mismatched types and unreachable objects.
The graph may have at most 8,388,608 local links. A shared subtree or
merge ancestor needs just one visit. A delta base does not become
reachable merely because the pack compressor chose it.

The structural checks cover a subset of [Git objects](https://git-scm.com/book/en/v2/Git-Internals-Git-Objects).

- A commit starts with a tree, zero or more parents, an author and a
  committer. Each identity has a name field, angle-bracketed email,
  decimal nonnegative timestamp and signed four-digit time zone.
  Headers may include continuation lines on extension fields, as for
  signatures. A blank line separates headers from the message. Text
  object IDs use the repository's full lowercase hexadecimal width.
- Trees use Git byte ordering with a slash suffix for directories.
  Names are unique, nonempty components other than dot, dot-dot or
  ASCII case variants of `.git`. A directory points to a tree. Regular
  files (100644 and 100755) and symlinks point to blobs. Gitlinks
  (160000) name commits in another repository and add no local link.
  Paths and messages do not require UTF-8.
- The tag reader recognizes the target ID and type, name and optional
  tagger. A branch-only snapshot has no tag roots, so even well-formed
  annotated tags are unreachable here.

These checks do not replace [git fsck](https://git-scm.com/docs/git-fsck).
They do not check checkout safety on every filesystem, interpret
submodule configuration, verify signatures, detect SHA-1 collision
attacks or authorize publication. A reachable object can still contain
private data. The lower-level `verify_pack` API checks pack integrity
and tip type only. Use `verify_snapshot` for a complete branch.

### Immutable snapshot directories

`td-forge import-bundle FILE DIR` runs snapshot verification and creates a
fresh directory for one snapshot. It preserves the compressed pack and
builds a [Git v2 pack index](https://git-scm.com/docs/gitformat-pack).
It never checks out files. The source bundle may be removed afterwards.
Use a real regular input file, an existing trusted parent directory and
a new destination name. Keep the parent and its paths stable during
import. Linux must have procfs mounted at `/proc` for descriptor-relative
access. The directory and files are private to the service account
(0700 and 0600 before umask).

Import creates DIR exclusively and syncs its parent where supported.
It installs `snapshot.pack`, `snapshot.idx`, then `snapshot.head` through
td-fs's synced file replacement. Readers require the head and pin the directory
and pack by descriptor. The head contains the original bundle header
followed by a 32-byte SHA-256 digest of that header, the pack length
as a big-endian u64 and the pack trailer in order. This catches a
mismatched header, size or trailer. It authenticates no publisher.
An interruption can leave an incomplete directory, and a final sync
failure can leave a visible head of uncertain durability. Keep a failed
destination offline and retry under a fresh name. The importer never
updates an existing snapshot or switches a live ref.

`td-forge cat-object DIR ID` writes the raw object body to stdout for a
full lowercase hexadecimal ID. It accepts no ref, path or shorthand.
Use this only as a local operator command. It can read every indexed
object. On open td-git checks the index checksum and pack binding,
fanout, ID order and offset bounds, then builds an in-memory offset
order for this pack. The pack limit keeps every offset within 31 bits.
Lookup reads only the named entry and its bases, checking each entry's
CRC before inflation, then checking zlib streams, delta bounds and each
canonical ID before returning any bytes. It does not check unrelated
pack entries. The serving path uses only the head and pack. It never
needs the derived index.

### Publication boundary

Keep operator paths stable during open. Read-only commands follow
operator-selected symlinks to a bundle or directory. Import requires a
regular bundle without a final symlink. Snapshot members are always
regular files without final symlinks. Offline readers check for growth
after reading a measured bundle, head or index. These checks cannot
protect against concurrent in-place edits.

The operator selects a **trusted, immutable, wholly public** bundle
file or snapshot directory. Every byte of its pack, including extra or unreachable
objects, can reach any client. Never point this command at a submission,
a private store or a file chosen by a remote caller. A publisher must
verify the object graph and pack integrity before installation. The
upload-pack reader checks envelope syntax and pack framing only. It cannot
establish reachability, object identity, checksum validity or completeness. Replace
bundle files by atomic rename. Select a new snapshot directory for later
sessions. Each session uses one open pack throughout. Reimport older
snapshots from their original bundles to apply the graph checks.

The accepted subset is a v2 SHA-1 bundle or a v3 bundle declaring
`@object-format=sha1` or `@object-format=sha256`, one nonzero lowercase
object ID and one `refs/heads/` branch. The branch is 1–200 ASCII bytes,
using letters, digits, dash, underscore, dot and slash. Empty components,
leading dots or dashes, trailing dots or `.lock`, double dots and a first
component of `HEAD` are refused. There are no prerequisites, filters or other
refs. The pack has version 2 or 3, a nonzero count and room for a
payload and its format's trailer. The bundle header fits in 512 bytes.

The server advertises HEAD as a symbolic ref and its one target.
Only that exact tip can be requested. A fetch needs an offset-delta
capable client because the pack is precomputed. The server selects no
common base and streams the full pack unchanged after negotiation.
Stock Git can warn about no common commits on an update. There is no
shallow, partial, sideband or incremental transfer. The request allows
up to 1,048,576 packets of at most 1024 payload bytes each. A malformed
request or I/O failure ends the session. Supervisors must impose session
deadlines and concurrency limits before exposing this transport.

## Components and deployment

- **td-git** owns wire formats, typed object identities, object and
  graph operations and reference transactions. It has no knowledge of
  accounts, check policy, td's filesystem layout or process management.
  Production Git operations are native Rust. Stock Git is an
  interoperability oracle and a peer.
- **td-forge** maps a repository name to a stable repository ID and a
  visibility domain. It owns access policy, review state, publication,
  and the operator, HTTP and SSH interfaces. No user name, URL, ref or
  object path becomes a host path or a command line. Repository queries
  run against pinned revisions without a checkout.
- **Workers** accept bounded tasks and report results. Review, building
  and running contributor code take place outside the forge's service
  accounts. No worker receives a key that can publish protected refs.

The first deployment uses a cloud VM booted from the persistent td
server disk image, supervised by td-svc. Keep repository data, durable
jobs, audit records and host identity across image replacement. Support
a standard Linux host with an ordinary service account, explicit paths,
a supervisor of the operator's choice and OpenSSH. No td service,
builder, agent, cloud provider, remote mirror or specific repository is
required to run the forge. Select optional integrations per repository.
A deployment must work with every developer workstation powered off.

## Repository and transfer contract

A repository fixes its object format at creation. Names resolve to a
typed hash plus its algorithm. Object bytes are immutable. Durable pack
storage and mutable reference metadata have separate interfaces. Start
on local disk. Keep storage locations opaque so workers can later share
packs through object storage without changing the Git protocol or
review model. A fetch pins a consistent ref snapshot and the packs it
needs until the response finishes. History, blame, path and reachability
indexes are derived state and can be rebuilt.

An authenticated push has three stages.

1. Admit the identity, repository and bounded ref commands. Reserve
   space and stream new data into quarantine. Enforce byte, object,
   decompression, delta depth, CPU and time budgets. Verify pack and
   object digests, object structure, graph connectivity and base
   availability within the same visibility domain. Treat SHA-1 as an
   interoperability identifier. Require collision checks before
   accepting untrusted SHA-1 writes.
2. Make validated objects durable. Recheck authorization and compare
   every affected ref with its expected old value in one transaction.
   Commit all updates and their durable event together or none. A
   rejected transaction can leave unreferenced data for collection.
   Independent branch writes need no global repository lock.
3. Acknowledge after commit. A client recovering from a lost reply can
   fetch the authoritative refs. Workers consume events idempotently.
   Collection protects live snapshots, pending publications and pinned
   review revisions, including revisions displaced by a force push.

Serve public browsing and smart HTTPS clone/fetch only from a separate
published object store. It contains the closure of approved public refs.
No alternates, object caches, search indexes or credentials cross from
private storage. Hiding refs alone cannot isolate objects
([Git namespaces](https://git-scm.com/docs/gitnamespaces#_security)).
Escape untrusted names, messages and file bytes in every rendering.
Serve repository content as inert data. Bound work and output for
expensive queries and anonymous transfers.

Private SSH uses a Git-only forced command with a fixed identity and
repository lookup. The SSH server authenticates the key. The forge owns
ref authorization. An agent may update only its assigned branches,
including leased rebases. It cannot delete them, update protected refs
or address another task's reservations. Reject symbolic aliases and
mixed-authority transactions. Reuse the branch ownership rules in
[td-vm](../td-vm/DESIGN.md) when adding receive. Provision a dedicated
Git account independently of the server administrator.

## Review and landing

The authenticated web inbox groups work requiring a decision separately
from running or blocked work. Each submission retains the original task,
author, branch, revision history, diff, per-commit records, check results
and comments. Show what changed since the last review, overlapping work
and the actual proposed landing diff. Restrict private views and actions
by repository role. Use authenticated, expiring sessions over HTTPS,
protect mutations against cross-site requests and audit the actor and
revision for every decision.

A push supersedes the previous proposal for that branch. An independent
worker prepares a replay onto the current base. The integrator may
request changes, defer, reject or approve a single prepared landing.
Bind approval to the repository, submitted tip, selected commits, base
and resulting tree. Compare the inputs again when advancing the protected
ref. If they moved, refresh the preview and require a fresh decision.
Never silently resolve a conflict. Reuse eligible check evidence
independently of approval. Preserve commit boundaries and messages.

The forge's protected ref is authoritative. Its update also records
publication work for the public store and each configured destination.
Push the exact approved history in order. Record per-destination progress,
retry transient failures after restart and reconcile uncertain replies
with the destination's actual tip. Divergence stops that destination for
operator action. Never force a mirror or roll back a successful landing
to conceal a partial outage. Clean up a landed branch by its expected
tip only after required publication succeeds. Back up private refs,
objects, task and review state, policy and publication records together.
Exercise restore on an isolated host. A public mirror alone cannot
restore pending work.

### Optional td policy

- Preserve the existing branch-as-submission workflow and per-commit
  records in [DEVELOPMENT.md](../DEVELOPMENT.md). Keep rolling branches
  and allow an explicitly selected prefix to land.
- Distinguish valid review trailers, a contributor's check claims and
  results independently reported by a trusted runner. Record the tested
  tree, base, toolchain, policy, selected checks and any deferrals.
  Reuse a passing ready result for unchanged work after a clean replay
  under the repository's rebase rules. Display its original revision.
  Substantive changes need new checks and review. Main's KVM integration
  remains separate and runs after landing.
- An optional read-only td-agent briefing flags design tradeoffs, scope
  drift, missing evidence and conflicts with pending submissions. It
  cites the pinned code and stays advisory. The human approves each
  landing. GitHub main remains a source for trusted td updates. Its
  publication status must be visible independently of backup mirrors.

## Task workers

A task binds an operator's instructions, repository and starting revision
to a worker, isolated workspace, branch and resumable session. The
operator can start an interactive CLI and attach over SSH to the same
persistent terminal, for example with tmux on a development host.
A review comment can be sent back to that session by an explicit action.
Show the worker and attachment command without exposing secrets. A
lost worker leaves its submitted revisions reviewable.

Use the provider's unmodified client and its own login flow on the
worker. The forge never collects subscription tokens. Unattended jobs
require a separately configured automation mode permitted by that
provider, with a budget, concurrency cap and cancellation. Terminal
attachment conveys no permission to automate a subscription.

## Qualification

Exercise both Git hash formats against stock clients. Test malformed
packets, truncation, output failures and resource limits. Before enabling
writes, test concurrent ref updates, revoked credentials, interrupted
ingestion and restart after each durability boundary. Before public
network deployment, prove isolation from private objects and logs, and
test slow readers and exhausted worker capacity. Track push-to-fetch
latency, clone throughput, pack reuse, queue delay and replication lag
before choosing distributed storage or additional indexes.
