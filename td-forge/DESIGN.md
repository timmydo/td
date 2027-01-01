# td-forge

td-forge is a self-hosted Git forge for Linux. A developer can publish a
repository, accept private contributions, review them from a phone or a
workstation and authorize what lands. A coding agent is one
kind of contributor. An ordinary Git client is sufficient to contribute.

This is the contract of td-forge and its native Git library, td-git. The
**available surface** below is what exists today.

## Available surface

`td-forge upload-pack FILE|DIR` serves one already published snapshot over
standard input and output. It implements the stateful Git v0 discovery
and fetch exchange in Rust. A client can list refs, clone or update an
existing clone. The server requires neither a Git installation nor a
working copy. A local operator can also create a repository, update
branches together, accept [private pushes over SSH](#private-git-over-ssh) and
serve a selected branch. The [operator walkthrough](OPERATOR.md) covers
preparing a private submission, having builders check it, approving and
landing on protected main and publishing to independent Git destinations.
The native publisher speaks receive-pack over an operator-supplied
transport. Those destinations distribute public history. The forge
serves no anonymous HTTP. The [td-https gateway](../td-https/DESIGN.md)
supplies automatic certificate management for
[paired private review](#paired-private-review). A persistent handler
or private CGI adapter shows the queue, checks and proposed changes.
The integrator
can approve and land a PR there and see mirror progress. A queue
command prepares submissions. [Builders](#connected-pool) connect outbound
to request a job and send its verdict. A separate
command can publish a page of landings to a bound destination.
The optional [td server image](#td-server-profile) supplies supervised
services and SSH access. The optional td runner uses a trusted
td-builder and local Git on the worker.
A [ready pool](#shared-ready-reports) can retain its check reports
on the forge, deliver a prior pass to another machine for a clean
replay and show the log in private review.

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
only active chains of reconstructed bodies. Every entry must resolve
inside the pack. The verifier hashes the canonical type, size, NUL and
body of each object. For a delta it writes the result directly after
its canonical header. Only the body counts toward reconstruction
limits and serves as the base for child deltas. The verifier rejects
duplicate IDs and requires the advertised tip to identify a commit.
The resulting in-memory index lists object
IDs, types, pack offsets, sizes and delta depths in ID order.

Limits hold for one operation, not for what a repository has become.
A pack a sender supplies, an exported candidate and a thin completion
hold at most 256 MiB in at most 500,000 entries, which bounds what one
push may add and what it holds in memory. A stored snapshot, or a
bundle the operator chose, may hold up to 4 GiB less one byte, and its
bytes bound its entries. The private verified index and checkpoint cuts
store byte offsets as unsigned 32-bit words.
Below that the forge keeps main within what its machine can verify
([How large main may grow](#how-large-main-may-grow)).
Work limits apply to one
operation, charged for the bytes it decodes. Inflated entries,
including delta programs, may total 512 MiB in one operation, across
at most 1,048,576 DEFLATE blocks. All object bodies the operation
reconstructs, including old bases decoded again, may total 32 GiB.
Each entry and each reconstructed object is limited to 64 MiB. Delta
depth is capped at 64 with at most 256 MiB of results along one active
path. The verifier scans the entries once to check their streams and
delta sizes, keeps none of their data, and inflates each again when
its turn comes, so only the active chain of bodies and one delta
program stay resident. An entry reached twice, which takes a duplicate
ID, fails before it is inflated again.
The per-operation totals bound CPU time, not memory, and the entry,
object and chain limits bound every operation on a sender's objects
however large the history is. These are data limits.
Allow additional memory for allocator capacity, indexes and hash scratch.

Operations are the bounded kind by default. A push's verification is
charged only its incoming entries and the old bases they reach ("Local
branch pushes"). Each reader or repack commit has its own budget
("Inspecting submitted files"). A complete verification of a sender's
snapshot, as an initial push, also takes the per-operation totals, so
a small pack cannot buy unbounded work. A complete verification of a
snapshot this repository stored, each part of which passed bounded
admission, or of a bundle the operator chose, is time-bounded instead
(`Tip::time_bounded`). It reconstructs every body in the closure, in
time proportional to the history, so no fixed byte total fits a branch
that keeps growing. The forge time-bounds an index rebuild on a cache
miss, a reader's verification on a cache miss, fsck, a mirror's full
send, a landed bundle, repack-main, `install`, `import` and
`verify-bundle`. Those an SSH exchange runs go on while they verify
objects ("Private Git over SSH"). The operator's supervision bounds the
rest. A reader that misses the cache publishes the index it rebuilds
("Inspecting submitted files"), so each snapshot pays once.
The per-entry limits still hold.

`Tip::verify_with` and `Tip::snapshot_index_with` accept a caller's
scheduler. Both verify the same closure. Only the former generates
per-entry CRCs for Git's v2 index. Packs contain no such field and
the private snapshot index stores none. In a full pack with
only offset deltas, each whole blob and all its descendants form an
independent job unit. The verifier reads the delta sizes first and
balances these units across at most eight workers by total body bytes.
It reduces concurrency so the sum of peak active delta bodies, each
with the inflated program being applied, fits 256 MiB, and whole-blob
bodies with their hash input hold at most 64 MiB in total. All workers
share the caller's allocation policy and the operation's body
allowance. Packs with reference deltas resolve serially. The caller
must finish every job before returning success. Missing results or a
failed job abort verification. The verifier checks duplicates and
reachability across all workers together.

For initial pushes and complete bundle verification or installation,
td-forge uses the available parallelism capped
at eight threads including the caller. Packs smaller than 1 MiB run on
the caller alone.
If the OS refuses to start a thread the caller takes the remaining work.
Incremental verification keeps its serial walk over selected bases.
Full verification of a stored snapshot walks the pinned files serially.
Before rebuilding an index or checking or exporting a snapshot, check
the raw SHA-256 of each pack and, for a standalone pack, its Git trailer.
Read the logical entry stream by offset over the same descriptors,
skipping intermediate headers and trailers even on DEFLATE read-ahead.
The scan and the resolver inflate one entry at a time. A full export also
checks the files as it sends them, as a clone does.

The snapshot must contain exactly the objects reachable from its tip.
td-git records typed links while each reconstructed body is available.
After resolving all deltas it walks the graph iteratively, rejecting
cycles, missing objects, mismatched types and unreachable objects.
For graphs of 4,096 nodes or more a 16-bit prefix table narrows the
binary search within the sorted ID array. Always match the complete
ID and expected type, including when IDs share a prefix.
One operation on a sender's objects may record at most 8,388,608 local
links. An index counts its snapshot's links in 32 bits. A shared subtree or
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
order for this pack. Search the original ID table directly. Use one
64-bit sort key per object for its pack offset and index row. The
high bit of an offset word selects a row of the following 8-byte
big-endian table. Emit those rows for offsets at or above 2 GiB, in
ID order. Git can also force smaller offsets through that table.
Require exactly one pointer per slot, distinct offsets and a first
entry at byte 12.
Lookup reads only the named entry and its bases, checking each entry's
CRC before inflation, then checking zlib streams, delta bounds and each
canonical ID before returning any bytes. It does not check unrelated
pack entries. The serving path uses only the head and pack. It never
needs the derived index.

### Local branch transactions

One repository represents one visibility domain. Only the trusted
operator may choose a repository, ref or bundle. Never expose these
commands directly to a contributor. Keep public repositories physically
separate and fill them only with approved public bundles. Only an
explicitly protected main has a landing policy. Other
branches have no ownership or approval checks.

Each repository uses a dedicated td-db store with [forge.tdb](forge.tdb)
and one directory of immutable packs and check reports. The standalone
bundle and snapshot commands
need no database. For branches, build td-db-server from the same checkout
on x86-64 Linux. No td installation is required. Use a private local
filesystem with hard links and directory sync. Keep the paths stable.

For a local trial, set `src` to this checkout and `out` to a private
directory holding the public bundle above. The absolute socket path
`$TD_FORGE_RUN/forge/socket` must fit in 107 bytes. Use a short path
under trusted ancestors as described in [td-db's guide](../td-db/README.md).

```sh
cargo build --release --locked --manifest-path "$src/td-db-server/Cargo.toml"
db="$src/td-db-server/target/release/td-db-server"
export TD_FORGE_RUN="$out/run"
mkdir -m 700 "$TD_FORGE_RUN"
printf 'connections 16\ncache-frames 2048\nmax-size 256M\nrole forge group %s quota 16\n' "$(id -g)" > "$out/db.conf"
"$db" create --store "$out/db" --size 64M --schema "$src/td-forge/forge.tdb"
"$db" serve --store "$out/db" --run "$TD_FORGE_RUN" --config "$out/db.conf" &
```

Wait for the server's ready message. In the repository that produced
the bundle, with the same environment, run the following commands.

```sh
"$forge" init "$out/repo" "$(git rev-parse --show-object-format)"
"$forge" update-refs "$out/repo" refs/heads/main - "$out/public.bundle"
"$forge" show-ref "$out/repo"
"$forge" ref-log "$out/repo"
git clone --no-local --upload-pack="$forge upload-ref refs/heads/main" "file://$out/repo" "$out/live"
```

- `init REPO sha1|sha256` creates an exclusive directory with a fixed
  object format. Keep the parent stable and complete initialization
  before use. After an initialization error, inspect both the database
  and destination before retrying.
- `fork-ref REPO SOURCE EXPECTED BRANCH` creates an absent branch at an
  existing branch's exact tip. Supply full branch names and the full
  expected commit ID. The destination follows the same naming rules
  as `receive-pack`. Source and destination must be in the same
  repository. A stale source, existing branch or namespace conflict
  fails the transaction. This records a branch creation in `ref-log`.
  It grants no access to the branch.
- `update-refs REPO REF OLD BUNDLE [REF OLD BUNDLE ...]` takes one to
  sixteen changes. REF is a full branch name under the same rules as
  the bundle header. OLD is the exact current object ID or `-` for an
  absent branch. BUNDLE is a complete verified snapshot for that ref
  and format, or `-` to delete an existing branch. Use an explicit path
  such as `./-` for a file named dash. Replacement can change ancestry.
  All old IDs must match one state. Reject no-ops, repeated names and
  final file/directory conflicts such as `work` and `work/topic`.
  A batch may delete one and create the other in either order.
- `show-ref REPO` lists the current `ID REF` pairs in name order.
  `ref-log REPO` emits one `NUMBER REF OLD NEW` line per change in
  commit order. A shared number groups one atomic event. Use `-` for
  absence. Discard incomplete output on error. After losing an update
  reply, inspect both views before deciding whether to retry.
- `cat-path REPO REF EXPECTED PATH` reads one file at an exact branch
  tip. Supply a full branch name and the full commit ID from `show-ref`.
  A missing branch or changed tip fails without output. Only the
  selected branch's pinned snapshot participates. No checkout or host
  path resolution is involved.
- `cat-paths REPO REF EXPECTED PATH...` reads 1–64 paths from that
  same snapshot in argument order. It uses the blob framing of
  `git cat-file --batch`. Each header contains the full blob ID,
  `blob` and the decimal byte count, separated by spaces, then LF.
  Read exactly that many bytes followed by LF. Discard the entire
  batch on error, even if some records have already arrived.
- `diff-paths REPO REF EXPECTED BASE` lists changed paths from a
  reachable base commit to the expected branch tip. Supply both full
  commit IDs. The comparison uses only the selected snapshot. It
  cannot compare divergent branches or preview a replay onto new main.
- `review-base REPO BRANCH EXPECTED TARGET AGAINST` prints the full
  commit ID of the first ancestor of the branch (including itself)
  reachable from the target. Pin both full branch names to their
  respective full IDs, EXPECTED and AGAINST. Use the result as BASE
  for `series`, `diff-series` and `diff-paths` on the same branch tip.
- `review-overlap REPO BRANCH EXPECTED TARGET AGAINST` uses the same
  pinned pair and common base. It lists the branch's changed paths
  that also changed on the target or intersect a change from a file
  to a directory or vice versa. Each raw path ends in NUL.
- `series REPO REF EXPECTED BASE` reads the commits after BASE through
  EXPECTED in replay order. Use full commit IDs. The range must be
  linear. Equal endpoints yield an empty series.
- `diff-commit REPO REF EXPECTED COMMIT` lists paths changed by one
  commit reachable from the pinned tip. Use a full ID from `series`
  for a per-commit view.
- `diff-series REPO REF EXPECTED BASE` lists the paths changed by each
  commit in the same linear range as `series`, with one index lookup
  session for the submission.
- `cat-blobs REPO REF EXPECTED ID...` reads 1–64 blobs by full ID
  from the verified history of that tip. Use the same framing, limits
  and error handling as `cat-paths`. This gives the trusted operator
  access to earlier versions, including deleted files.
- `fsck REPO REF EXPECTED` checks the current tip against the given ID,
  authenticates all raw files, reconstructs the pack and verifies the
  complete Git closure without consulting the index. Success is silent.
  For periodic scrubbing run it for each pair from `show-ref`, refreshing
  the pair if the branch moved. This covers live snapshots only. Use
  the inventory checks below for retained files outside those snapshots.
- `upload-ref REF REPO` serves just the selected branch at the version
  pinned before discovery. Discovery checks framing and size only.
  A concurrent replacement or deletion cannot switch an
  open fetch to another pack. The example uses a fixed operator command.
  Never interpolate client input into it.

The database stores one algorithm and generation, current branches,
ordered changes and the immutable object inventory. Only the operator
running td-forge may use the forge role. It can issue the component
commands independently, bypassing application checks. Keep the store
and its `REPO/objects-<store id>` directory together. Never switch a
running store between copies of that directory. The name detects
accidental pairing with another store, but a restored copy retains the
same ID.

The client requires the exact `forge.tdb` compiled into it. A deployed
store keeps its data across a schema change: give `forge.tdb` the next
version and keep every change online (td-db's "Changing the schema":
statements, removed indexes and checks, new tables and trailing
columns). td-db activates only the next version, so each build carries
the text of every earlier deployed schema, from version 1, as
`schema/forge-vN.tdb`, listed oldest first in `EARLIER`
(`src/appliance/migration.rs`). The tests create and migrate stores
from the same files. A new version moves the schema it replaces to
`schema/` and appends that file to the list. The next version that changes
a table drops with it what no command of the forge uses any more:
`start_check` and `finish_check`, and, as every running job has a builder
since `free-checks` last ran, that command with `free_job` and
`unheld_job`.

The server profile's `forge-db` readiness probe, `td-forge appliance
database-ready`, reads the served version from `td-db-server stats`
and steps the store one version at a time to the packaged one: for
each version it prepares that version's carried schema, given to
`td-db-server prepare` on its standard input, begins any builds and
activates it. Each step starts again from `stats`, so a probe that
fails while builds run, or a server restarted after any prepare, begin
or activation, resumes at the version the store holds and redoes only
the step it lost. The probe reports ready only once the versions
match, after deriving td-git's delegated keys ("Delegated SSH keys").
td-db-server runs the builds itself. td-svc cuts each probe off at
five seconds. At the 300-second readiness deadline a slow migration
fails the boot readiness check. While the daemon keeps running,
td-svc retries every five seconds. Once the probe succeeds, services
waiting solely for this migration can start. The earlier boot health
decision stands.
The forge client speaks only the packaged schema, so nothing runs at
an intermediate version: a change whose data needs a one-time
conversion keeps its own marker in the store, as the key import does.
The probe refuses a failed migration, and, with one message naming the
range it migrates, a store older than version 1 or newer than the
packaged schema. Activation makes the previous build's clients fail
with `SchemaChanged`, and no migration runs backward: after activation
a bad build is repaired by a later one, not by rolling the deployment
back (OPERATOR.md, "Update the forge"). Column renames are not online:
the agents' grant and the candidates' branch
keep their stored column name `topic`, and the stored branch scope
keeps the value `topic`.

Writers check names, leases and the proposed namespace against a
consistent snapshot of at most 1,024 live branches. They disconnect
while checking each complete graph. Store each raw Git pack
under its lowercase SHA-256 in either Git format. Identical packs share
one file. Writers sync the file before linking it without replacement,
verify an existing file before reuse and sync the directory before
committing any reference. Keep installed packs immutable.
Packs and reports use `td_fs::replace_stream_strict`. One successful
directory sync suffices after publication. Unsupported directory sync
fails the operation. Only an existing destination at the hard link
allows the race loser to verify the winner and sync the directory.
An earlier failure with the same error code cannot establish reuse.

For a complete pack of at least 1 MiB, a writer with spare parallelism
can stage a private temporary file and sync it during verification.
Reserve one thread from that bounded pool for the writer. Abandon
pending writes on observing verifier rejection. Before linking the
file at its digest, require the verifier to finish successfully.
Reusing an existing file requires the same verification. A failed
check leaves no new pack under its digest. Interrupted staging can
leave a temporary file, which is never used for lookup.

After reconnecting, require the same store and epoch, reload the
branches and recheck the batch. In one td-db transaction, compare and
advance the generation, register the packs, change the branches and
record the ordered event. Only a generation conflict causes an automatic
retry, with fresh checks and at most 32 attempts. Branch reads need no
history replay. A fetch reads the tip and ordered pack digests together,
releases its database snapshot, pins each file and verifies the files
selected for transfer. There is no collection yet. Budget for every distinct
pack, even after branch deletion, and for unregistered files left by
failed writes.

The `publish` and `land` commands can register one additional immutable
pack segment before registering the new root. A segment size of zero
omits that step. Require the registered size to match on reuse. Commit
both inventory entries with the ref event so a logical export either
includes all files for that event or excludes the event.

### Pack storage

A branch starts with one complete pack. Each fast-forward normally
stores only the incoming Git pack, which may be thin. All files,
including these increments, have rows in `external_objects` so the
same export and copy procedure covers every revision.

`branches.pack` and `events.pack` name a standalone pack or a checkpoint
manifest by SHA-256. Series zero uses that root alone. The first
increment starts a series identified by its generation. A fork of a branch with increments starts an independent
series identified by the fork generation. In one database transaction
copy at most 64 increment references, preserving their
original generations. Inherited increments therefore predate their
series. Advancing or deleting either branch leaves the other intact.
Forking trusts the existing metadata and neither copies nor revalidates
pack files. Damage blocks a fetch that includes the file and fails
a scrub of the affected snapshot.

A single-branch push or a protected landing can extend a series. Require the
advertised root and series as well as the tip at commit so a replacement
that restores the same commit cannot attach an update to different
pack bytes. Read `increments` in generation order for that series,
stopping at the event generation for a historical view.

The ordered raw pack digests identify the snapshot. Derive the combined
entry count from the pinned files. A full transfer is one version 2
pack: a header with that count, each file's compressed entries in
order, and a Git trailer. Read, hash and send it in steps of 64 KiB, so
that neither the snapshot's size nor a slow client costs memory. Check
each file against its SHA-256 before sending any pack bytes, since Git
keeps remains of a pack that breaks off during a fetch, and once more on
the way. Damage found only then ends the transfer before the trailer.

After 64 increments the next advance resets the series with a
checkpoint. Keep the original standalone pack and group 65 advances
into one thin segment. Store segments in descending powers of two
groups. To append a group, combine it with the trailing run of smaller
segments as in binary addition. For example, after seven groups the
root has the seed plus segments of four, two and one groups. The eighth
group folds all three segments into one. Write only the resulting
segment and a new manifest. Stream each segment to a staged file and
hash it in steps before publication. Preserve entry order and compressed bytes
so delta references and offsets still resolve. A replacement through
`update-refs` starts over with a standalone pack.

Encode the manifest as `tdcp`, NUL, byte 1, the number of groups as
a big-endian u16, the seed SHA-256 and one raw segment SHA-256 per
set bit from high to low. Require a positive count, the
exact length and a matching manifest digest before opening any named
file. All members are raw packs. Never recurse into another manifest.
The count allows 65,535 groups, over four million advances, and a
repack starts it again.
Pin at most 81 raw files including the seed and 64 later increments, and one
more for each PR that a result that has not landed goes on and for each
branch of a group.
The manifest itself is at most 552 bytes.

Historical events keep their original packs. In one linear history
the seed is stored once. Each subsequent entry can occur once as an
increment and at most once at each segment level. Forks share immutable
files by digest and can compact independently. This bounds duplication
along one line of development. Provision for new data, divergent
histories, reports and interrupted writes separately. The operator
can [repack main](#repack-main) into one standalone pack when its
stored bytes outgrow its history.

### Inspecting submitted files

For `series`, `diff-series`, `diff-commit`, `diff-paths`, `cat-path`,
`cat-paths` and `cat-blobs`, EXPECTED can also be `REVISION:TIP` from
the submission log. Use a positive decimal generation without leading
zeros and the full lowercase commit ID. This selects the received
event for that exact ref, generation and tip even after the branch
moves or disappears. Include only increments through that event.
Later files and objects stay outside the view. A bare ID still pins
the live branch. Commands that act on a live ref, including `fsck`
and the two-ref comparisons, accept only bare IDs.

Use `cat-path`, `cat-paths` and `cat-blobs` locally as the operator.
They write raw, potentially hostile blob bytes. Redirect to a file
or a viewer that escapes them before displaying them on a terminal.
For path lookups, use a literal
repository-relative byte path of at most 4,096 bytes and 64 components.
Reject empty components, `.`, `..`, any ASCII case variant of `.git`
and embedded NUL bytes. Read regular files,
executables and the link text of symlinks. Never follow a symlink or
gitlink. A directory itself has no file contents.

Pin the raw files and search the trusted index in place. Read the
compressed extent of each requested entry and delta base directly
from one file. No entry can span files. A cache miss requires full
assembly and verification, after which the reader reads from the
index it built and publishes it. A single pack's slot is named by its
digest, so its index is always published. A branch's slot holds one
snapshot's index, so a rebuild publishes it only when the database
still names that snapshot as the branch's and the slot's file has not
changed since the rebuild began: a read of an earlier revision, or one
an advance overtook, never replaces the current index. One rebuild
runs at a time per repository: a miss takes an exclusive lock on the
pack directory, then looks again, so concurrent misses of one
snapshot verify it once. A push or a landing whose base has no index
takes the same lock, so that however many come at once, one of them
holds a whole snapshot. The review handler cannot wait, since its
gateway allows 30 seconds for a response head, and a complete
verification of a long history on a small machine takes longer. On a
miss it takes the lock without waiting and looks again; holding it,
it starts the rebuild on another thread, and otherwise another
rebuild is running. Either way the read answers 503 with
`Retry-After` and a page that reloads itself. The handler logs each
rebuild's start and outcome, a failure to publish included. After a
snapshot's rebuild failed, its next miss answers 500 once before
trying again. A failed
object read is fatal. Damage to unrelated bytes may remain undetected
until a scrub.
For a path, walk from the commit through the selected trees to a blob.
For an ID, look it up directly in the snapshot index. Verify each
object ID and type before use. Share the packed byte, inflation, block
and reconstructed byte limits across these lookups, charging repeated
delta bases each time they are decoded. During an indexed delta walk,
alternate two buffers for the base and next hash input. Verify every
intermediate ID before using its body and copy out only the requested
body so that the caller retains no ancestor buffers.
Within one reader, retain at most one verified tree per level for
the first eight levels, each
with at most 256 KiB of buffer capacity. Match by object ID and
charge the tree size against reconstructed bytes on every reuse.
Write each file only after its lookup succeeds. A batch validates
all path arguments before opening
the repository. A batch of IDs checks every spelling against the
repository format before loading the pack. Both share one verification,
index and work budget across all lookups. Limit total blob output
to 256 MiB.

### Commit series

To find the range when the target has moved, take both branch
descriptions in one database snapshot. Release it before opening the
two pack readers. Each reader has its own work limits and can require
an entire assembled pack on a cache miss. Each verified index holds
exactly the closure of its tip, so a commit ID in the target index
is reachable there. Follow the branch's sole parents until the first
such ID, with the series limits below. Require matching verified
commit bodies on both sides. Reject unrelated histories, a merge
before the common commit, stale tips and read errors without output.
Merges on the target are fine. A branch already in the target yields
its own tip. This identifies the submitted range only. A replay onto
the target still needs its own preview and approval.

For a linear submission, start at the expected tip and follow each
commit's sole parent to the selected base in the same pinned snapshot.
The base may itself be a merge. Reject a merge inside the range so
reviewers cannot miss a second parent. Require a verified commit at
both ends. Share the reader's lookup limits and retain at most 1,024
commits with at most 16 MiB of commit bodies in total. Verify the
entire range before writing any records.

Output matches feeding `git rev-list --reverse BASE..EXPECTED` to
`git cat-file --batch` for that range. Each header gives the commit ID,
`commit` and the decimal body length separated by spaces, then LF.
Read exactly that many bytes followed by LF. This preserves the original
headers, messages and trailers. Treat them as untrusted bytes.
Escape them before display and discard the whole result on failure.
Reading a trailer establishes no check result or approval.

### Local landing preview

`landing-trees REPO BRANCH REV:TIP TARGET AGAINST THROUGH` previews
a nonempty prefix of an active submission. Pin the inbox entry and
target ID in one database snapshot. Use full IDs throughout. THROUGH
is the last submitted commit to include, often TIP. Find the review
base and require a linear series through TIP, even if selecting a
prefix. Reject a stale pin, an already integrated branch or a selection
outside that range. Each line gives the source commit ID and resulting
tree ID in replay order, including empty steps. No ref or review state
changes. The preview is local, private and advisory. Refresh it before
making a decision.

A replay onto protected main can change every commit ID. Store the
last integrated source ID on the branch when advancing main. On the
next preview against main, stop at the first Git common commit or
this integrated prefix, whichever comes first walking back from TIP.
Use that source tree as the old tree even when its commit is absent
from main. Raw Git review-base and overlap keep their Git meaning.
Forward pushes (including checkpoints) retain the marker. A fork
copies it with the source history. Operator replacement clears it.
Protected main only advances by landing, so its history always
contains the results that justify these markers.

For each step, compare its original parent tree, submitted tree and
the previous result (initially the target tree). Keep untouched target
entries. Take the submitted entry when the target kept the parent
entry or both made identical changes. Match names as literal bytes
and compare both mode and ID. Recurse when both sides have directories
and the parent had a directory or no entry. Drop a merged subdirectory
when no entries remain. Encode trees in Git order, including the slash
sort key for directories. Treat renames as deletion and addition.
When both sides edited a regular file and all three versions have one
mode, merge it by lines ("Merging by lines"). Stop on every other
concurrent change, including delete/modify, adds of two contents, mode
changes and file/directory conflicts. There is no rename detection.
Report the first conflicting commit and escaped path on stderr. A later
revert cannot hide a conflict.

Reuse equal tree IDs without traversal. Limit recursive merges to
64 levels and 4,096-byte paths. Across steps charge 128 MiB for
input and generated tree bodies, including repeated reads, and
1,048,576 parsed entries. Hold at most 8,192 distinct generated
trees in memory and enforce the object size limit on each. The
series and reader limits also apply. Complete the replay before
writing results and discard partial output if a write fails.

#### Merging by lines

A line ends with its LF; a last line without one is another line than
the same text with it. Find a shortest edit from the common version to
each side, as runs of replaced lines. Runs of the two sides that neither
overlap nor adjoin are both applied, and a run that both sides made
alike is applied once. Any other pair is a conflict: at least one
unchanged line must part two edits. Nothing else is read into the text,
so two edits that contradict each other in different places combine.
The checks on the result, and never this merge, say whether it works.

A text with a NUL byte, over 2 MiB or over 65,536 lines on any side or
in the result is a conflict, as is a blob past the reader's limits.
Across a series, keep at most 8,192 merged texts and charge 256 MiB for
texts read, 64 MiB for merged texts kept and 268,435,456 steps for
comparing lines, one a comparison and one more for each 64 bytes of the
line. A merge that would pass one of them
is a conflict too, which the queue remembers, where a limit would be
tried again on every pass.

A merged file is a blob like any other: it is hashed, reviewed and
exported in the result's commits, and the next step of the series
merges onto it.

With the same arguments, `landing-diff` compares the target tree to
the final replayed tree. `landing-diff-series` compares each step
with the preceding result, starting at the target. It prefixes each
step with its original submitted commit ID and NUL, even if that
step leaves the replayed tree unchanged. The raw records and limits
match `diff-paths` and `diff-series`. A merged file's record names the
blob of the merged text, which no pack holds before it lands. Read
generated directories from
memory and other directories from the pinned closures. The diff
has its own tree budget and shares both reader budgets with replay.
Neither preview writes Git objects.

### Candidate commits

`landing-series REPO BRANCH REV:TIP TARGET AGAINST THROUGH COMMITTER`
writes the exact candidate commits in the same batch format as
`series`. Pass the committer as one argument, for example
`Integrator <integrator@example.org> 1760000000 +0230`. Supply the
timestamp explicitly for reproducible candidate IDs. Use at most
1,024 bytes with no ASCII controls and a nonempty name and address.
This field states authorship of the replay and cannot grant authority.

If the target is the common base, preserve the original commit objects
and IDs including any signatures. Otherwise use the specified committer
for every selected commit, starting the parent chain at AGAINST. Keep
the original author line, exact message bytes and commit boundaries,
including commits made empty by replay. Reject extra headers on
rewrite, including signatures that would no longer verify. Limit the
resulting commit bodies to 16 MiB in aggregate. The final ID identifies
the proposed tip. The command writes no refs or objects.

### Exporting a candidate for checks

`landing-bundle REPO BRANCH REV:TIP TARGET AGAINST THROUGH COMMITTER CANDIDATE`
takes the same inputs as `landing-series` plus its final commit ID.
Recompute and compare the candidate before export. Write a private
Git v3 bundle to stdout with AGAINST as its only prerequisite and
`refs/heads/candidate` as its only advertised ref. Discard output on
failure. This artifact includes unapproved source. Keep it out of
public storage. It grants no approval and makes no check claim.

A disposable worker repository with the target history in the same
object format can verify and fetch a successfully exported file.

```sh
git bundle verify "$bundle"
git fetch --no-tags "$bundle" refs/heads/candidate
git rev-parse FETCH_HEAD
```

Match FETCH_HEAD to CANDIDATE before using the checkout. Treat all
source and build instructions as untrusted. Do not run them as the
forge operator. The forge never starts a worker in these commands.

Include every selected step, its new trees and blobs, skipping
objects already reachable from the target. Do not follow gitlinks.
For a full-tip fast-forward from an exact boundary in the current
series or the [last checkpoint](#verified-snapshot-indexes), verify
the linear review base and reuse the exact thin fetch pack from that
boundary. Before writing the bundle header, verify the SHA-256 of every
included increment and, for a boundary inside the checkpoint, the
whole newest segment. The target supplies any omitted delta bases.
For a prefix selection, a rewrite or a missing boundary, build a
pack from the candidate objects instead: each commit whole, then
every tree and blob its root tree reaches that neither its first
parent's tree, the target nor an earlier entry holds, at most 64
directory levels deep and 8,388,608 tree entries in all. A gitlink
names no object and is not followed. Write each such object as a
delta of the object at the same path and kind in the first parent's
tree when the program is at most half the object, and smaller than
the stream of a whole entry the submission stored it in, and the
chain it ends stays within 32 deltas (half the verifier's depth cap,
leaving a client's thin push room for its own) and within the chain
size cap. The base is in the target or earlier in the pack, so its
depth and chain size are known: a target object reports them as its
read walks the chain. Otherwise the object travels whole: as the
submission stored it when that entry is whole and its stream is
shorter than the object, keeping the client's compression, else
compressed afresh, so no stored-block entry is copied forward. A
copied stream is first inflated and checked against the object.
Fresh entries and every delta program are zlib streams of
td-inflate's encoder at level 6 (td-inflate/DESIGN.md, "The
encoder"), which compresses about as zlib's level 6 does; its 320
KiB of scratch is held once per pack written. The delta encoder
indexes the base at 16-byte blocks, a run of equal blocks at its
start only, tries up to 64 candidates per target offset and extends
the longest match both ways. Bodies written for one commit stay in
memory, up to 64 MiB and 4,096 objects, as the next commit's bases.
Each new object's stored entry is read once, within the reader's
budget. Limit the pack to 256 MiB and 500,000 objects. This
incremental artifact requires the target and cannot serve as a
self-contained import.

### Changed paths

For `review-overlap`, compare the net changes from the common base
to each tip. Report a branch path once, in raw diff order, when the
target also changed that path, a parent path or a path below it.
For example, if the branch adds `a/file` and the target adds a file
`a`, report `a/file`. A target change at `a.c` alone does not count.
Include identical edits. Changes undone before a tip do not count.
This helps prioritize review. It cannot establish mergeability.

When either tip is the common base, there is no overlap. Otherwise
apply the diff limits independently to both readers. Keep the two
bounded diffs, a sorted list of borrowed target paths and the result,
which fits within the branch diff. Share each reader's lookup budget
with the base search. Complete both walks before writing any output.

`diff-commit` compares the selected commit with its sole parent, using
an empty tree for a root commit. Reject merges. Output matches
`git diff-tree --root --no-commit-id --raw --no-abbrev -r -z
--no-renames COMMIT`. This command can read any commit in the selected
closure. It does not require a prior series request. All diff commands
use the same path, work and output bounds.

`diff-series` keeps only the commit and tree IDs from the range walk.
In replay order, write each full commit ID followed by NUL, then its
raw changes. A commit with an unchanged tree still has an ID record.
This matches feeding the ordered IDs to `git diff-tree --stdin --root
--always --raw --no-abbrev -r -z --no-renames`. All comparisons in the
batch share one tree budget and one output limit including ID records.

`diff-paths` compares the base and tip trees in Git byte order, descending
only into changed directories. The verified closure contains exactly the commits
reachable from the pinned tip. Look up the base there and require a
commit. A missing, malformed or non-commit base fails. No other branch
can supply it. Treat symlinks and gitlinks as leaves.

Output matches `git diff-tree --no-commit-id --raw --no-abbrev -r -z
--no-renames BASE EXPECTED`. Each record contains a colon, old and new
octal modes, old and new IDs and a status, followed by NUL, literal
path bytes and NUL. Use zero fields for an absent side. Report additions
(`A`), deletions (`D`), modifications including executable bit changes
(`M`) and changes of file type (`T`). A file replacing a directory or
vice versa yields separate additions and deletions. Escape paths for
display. No line-level patch or similarity detection is implied.

For a before-and-after view, pass the old and new blob IDs from a
record to `cat-blobs` with the same ref and expected tip. Omit absent
sides and gitlinks. The command checks membership and type for each ID.
It cannot establish that the caller obtained an ID from a particular
diff. Never delegate it to a viewer with only path-level access.

Apply the path bounds above to changed entries. Require room for a
child component before descending into a directory. Share lookup limits
across the walk and charge at most 128 MiB of decoded tree bodies,
including repeated visits. Buffer up to 16 MiB of records and write
only after the whole comparison succeeds.

### Verified snapshot indexes

An advance can reuse the typed closure of the exact snapshot it
extends. Keep these derived files in the operator-only repository
directory alongside `objects-<store id>`. Protect them as trusted
verifier output. Never accept an index from a client. Its checksum
detects damage but anyone who can rewrite the file can forge it.
Fetch needs only the database, manifests and raw packs. Back up and restore
the retained check reports with them.

- `verified-root-<pack SHA-256>` covers a complete pack, shared by
  forks that still point to it.
- `verified-ref-<SHA-256 of full ref name>` is one replaceable file
  per extended branch name, covering the combined pack including at
  a checkpoint. A fork of an extended branch normally starts cold.
- `verified-past-<SHA-256 of main's ref name>` is one replaceable file
  for the past state of main that was verified last, when its index could
  not be cut from main's (below). It is as large as that state's index, and
  there is never a second. The next push on the same old main finds it.
- `verified-on-<SHA-256 of full ref name>` covers what a branch's PR comes
  to before it lands, for the PRs on top of it (["Stacks"](#stacks)), and
  under main's name the trees of a group. Such a snapshot is no branch's
  current one: whoever reads it publishes its index, and it takes any number
  of increments without a checkpoint, which would write main's packs anew.
  Under `refs/heads/draft/past-push` it covers the old push whose
  [changes](#what-a-push-changes) were read last; a draft has no PR, so
  nothing else is stored under a draft's name.
  The snapshot itself says that it has not landed. No branch name does, so
  none is reserved, and a branch of any name is stored like every other.
- `verified-cuts-<manifest SHA-256>` covers the newest segment. In
  order of advance, store 65 records, each the raw ID of the prior
  tip, the first offset after its entries in this segment and the
  count of those entries. Use big-endian u32s for offset and count.
  The first boundary can be offset 12 and count zero. Finish with
  SHA-256 over `td-forge checkpoint 2`, NUL, the raw manifest SHA-256,
  the raw checkpoint tip ID and the records. Require this binding,
  exact length and strictly increasing offsets and counts within the
  segment. Compute records only from verified fast-forwards. A fork
  sharing the root may use the same cuts.
  Missing or damaged records, including after logical restore, leave
  only the current series' suffixes to reuse; negotiation still finds
  held commits in the snapshot index.

Write the private cache by atomic rename without a durability barrier.
Concurrent readers keep their open inode. A crash may lose or tear
the cache, so check the binding and checksum before trusting its data.
Use this path only for derived indexes. Packs, reports and database
commits retain their required syncs. Replace a branch index only after
a confirmed database commit. Propagate allocation failures before committing.
A failed or racing cache write, a restore,
a missing file or a stale or damaged index can cost a full rebuild on
the next advance. None can authorize a ref update. These files may be
removed, including those left after deletion or checkpointing. The
cache has no collection policy yet.

Bind the index to the exact ordered list of immutable packs. Start
with 32 zero bytes. For the seed, each segment and each increment in
order, take SHA-256 of the previous value, the raw pack SHA-256,
the file size as a big-endian u64, the 12-byte header and the raw
Git trailer. Check these lengths and framing bytes on open. A hit
does not authenticate unread entry bytes against storage decay.

Main's file covers its current state only, while a branch can start at a
[past one](#where-a-branch-meets-main). The entries of that state are the
first ones of main's pack, so cut its index out of main's, in memory:
keep the objects whose entries lie before the end of the past pack. Do so
only if main's pack begins with the past one, and only if no index is kept
for the past state, as `verified-root-` for a single pack or as
`verified-past-`. Skip the packs at the start of both that have the same
digest. Without one nothing can be cut, since a checkpoint keeps the seed,
and nothing is read. A checkpoint copies the other entries in order, so
read the rest of the past packs and compare it byte for byte with main's at
the same offset. Within main's current series nothing is left to read. Across
checkpoints it is what the packs that both share do not hold: at most
what landed since the seed, read twice, which has no limit of its own as a
verification reads as much and unpacks it too. Then the length and the
entry count that the past packs themselves give must meet the start of an
entry in main's index. The result carries the past state's own binding, tip
and checksum. Without main's index, or in any doubt, the past state is a
miss like any other, which costs one verification, and its index is kept as
`verified-past-`. That is so for the states before a
[repack](#repack-main), which orders all entries after the seed anew, and
for those before main was set to a branch that does not extend it.
The count of links stays main's: it is not known which of them came later,
and an upper bound is what the
[estimate of memory](#how-large-main-may-grow) needs. So such a branch is
judged as large as one on the current main.

Version 4 begins with `tdgit`, two zero bytes and byte 4. Store the
final binding, the branch tip in its Git format and the links its
graph uses as a big-endian u32: the only total an advance carries.
For each pack entry in ascending object ID order store its raw ID,
resolved Git type byte (1 through 4) and big-endian u32 offset in the
complete pack. Append one big-endian u32 per entry in physical order,
giving its zero-based position in the ID table. Finish with SHA-256
of all preceding bytes. Derive
the exact length from the verified pack header and hash format.

Version 3 is read too. It has 8 more bytes before the count of links and
8 after it, work totals that nothing reads. An index of the previous
version serves every read, and an advance from it writes the current
one, so that an update which changes the format leaves main and every
other branch readable. A branch whose packs main takes over as they are
gives main its index in the current format too: check the old index's
binding, tip and checksum, then drop the totals, set the version and
take the checksum anew, which reads no pack. The review handler, whose
process lives on, also
starts the rebuild of such an index in the background when it reads one,
and answers from the old one meanwhile. A renewal gives way to a rebuild
that runs, and one that failed is not tried again while the process
remembers the failure. A `verified-past-` index is not renewed: it is read
until the next one replaces it. An index of any other version is a miss.

A change of the format raises the version by one, reads the version
before it and drops the one before that. If that version lacks something
the new one needs, main gets no index from it when it takes a branch
over, and rebuilds its own. When new verification rules
invalidate prior results instead, read no previous version: every
branch is then a miss until it is rebuilt.

### How large main may grow

Rebuilding a missing, damaged or old index reads the whole snapshot
in steps. The object and link tables must fit in memory even on a
cache miss. The forge refuses to grow a snapshot whose complete
verification would take more than half of the machine's memory,
or 1 GiB if that is more. The
machine's memory is MemTotal, lowered to any finite cgroup `memory.max`
above the process. The other half is for the database, the other
services, and requests that hold a snapshot at the same time.

The estimate is 300 bytes for each object and
64 for each link, from its verified index, and 320 MiB, the most the
verifier's workers keep of bodies. Measured rebuilds take less. A push
or a landing is judged after its pack is verified and before anything is
stored. A first local push to a branch without a base also counts
its incoming pack bytes, held in memory for that verification.
A landing that gives main the packs as pushed is judged too, as
the machine may have been made smaller since the push. A refusal
(`Failure::Full`) names the pack size, the memory needed and allowed,
and what the operator can do. The pusher reads it on stderr beside
`repository full` as the branch's status, and it has a line in
`push-refusals.log`. The review page answers a landing with 507 and what
to do. What would pass the 4 GiB boundary is refused with the
same statuses, and no candidate is noted as too large for it: that too says
nothing of the branch. An automatic landing stays approved and is tried
again, and a [group](#a-group) that passed stays open for it.

Only the process that lands knows of such a refusal. For the pages and
`checks` it leaves the empty file `no-room-ID` in the repository's directory,
ID being the candidate's ticket or the group's key. `repack-main` removes all
of them, and so does the next try that ends otherwise its own: with more
memory that is the first after the restart. While it is there, the
approved PR, or each of the group, says that the repository is full and what
the operator can do, and so does what waits behind them in the line. Such
files go after 30 days, when another is written.

A landing that fails because the disk is full leaves `no-disk-ID` in the same
way, and the pages say that instead. The full disk may refuse this file too;
then only the log of `prepare-live` tells. Once there is space, the next try,
within five minutes, removes it.

Reading, `fsck`, `repack-main`, exports and restores are never refused
for this: a forge moved to a smaller machine still serves what it has.
An unlanded result a stacked PR goes on is not judged either, as main
grows only when it lands.

`main-size REPO` prints main's `pack_bytes`, `objects` and `links`,
`memory_needed_bytes`, `memory_allowed_bytes` and `full_percent`. The
last is the share taken of the nearer limit: the memory, or the 4 GiB
boundary on a snapshot. The [monitor](../td-infra/MONITOR.md) alerts
at 75.

### Local branch pushes

`td-forge receive-pack REF REPO` accepts creation or fast-forward of one
branch from a trusted local sender over standard input and output.
The operator fixes the full
reference before starting the process. Use a private repository for
pending work. For a local trial with the database running as above, run
from a checkout in the same object format with a commit to submit.
To share the approved base, the operator can first run this command
once, using the exact commit assigned to the task.

```sh
"$forge" fork-ref "$out/repo" refs/heads/main "$base" refs/heads/work/topic
```

The sender sees the assigned commit on the branch and can push just
the additional objects. Without this step, creating a branch by push
requires sending a complete snapshot.

```sh
git push --receive-pack="$forge receive-pack refs/heads/work/topic" \
    "file://$out/repo" HEAD:refs/heads/work/topic
"$forge" ref-log "$out/repo"
git clone --no-local --upload-pack="$forge upload-ref refs/heads/work/topic" \
    "file://$out/repo" "$out/branch"
```

Repeat the push after committing further changes. The receiver checks
the target namespace before discovery. It refuses names conflicting with
other branches and first components `main`, `HEAD` and `refs`. Discovery
advertises only the chosen branch if it exists. The tip and pack digests
come from one database snapshot. A flush alone ends discovery, a dry run
or an up-to-date push. Otherwise require one v0 command naming the
advertised old ID (zero for a new branch), a different nonzero new ID,
the exact destination and `report-status`, followed by a flush.
An explicit object format must match and is required for SHA-256.
Deletions, shallow boundaries and multiple commands fail.

The sender must close its write end after the pack, before waiting for
status. An update may leave out objects the advertised pack holds, and
may be a thin pack, whose reference deltas name them. No other branch
supplies bases. Check the incoming
header and trailer before reading the stored pack. Enforce both
counts and entry boundaries separately.
Offset deltas must point inside their own input. The entry, pack, link
and work limits are the advance's own; the result must also stay within
the snapshot limit. Verification refuses duplicate IDs,
whether twice in the pack or once there and once in the old snapshot:
a stored increment repeats nothing its base holds.

Require the old commit in the stored input and the new commit in the
incoming one. Exact closure from the new commit must include every old
object. A commit can reach another commit only through parents, so even
a forced push cannot replace history. Keep the compressed entries in
order and append new entries after old ones to preserve delta offsets.

Pin and size the components before allocating the pack. A matching
trusted index establishes that this immutable series already passed
verification. On a miss release the cache, check the raw SHA-256
digests and verify the full old closure from the header and entries.
Only a checkpoint needs a new Git trailer on push. Verify the raw
digest of each file copied into the new segment. Bind the index to
the unchanged prefix followed by that segment. An indexed push can
advance over damage to unrelated bytes in retained packs. Schedule
`fsck` to detect such damage.
Resolve new entries with
just the old bases needed by reference deltas, following both kinds
of delta and decoding each shared ancestor once per resolution.
The advance pays for these bases and its new objects from one
per-operation budget ("Offline snapshot verification"), however much
the old snapshot used. Apply the usual depth and chain byte limits
through the old and new entries together. Match links into the old
closure by ID and type. Reaching the old tip proves reachability of
the entire old closure. Walk every new object from the new tip.
Merge the two ID lists, remap old positions and sort only new entries
by offset. The receiver still reads and rewrites a complete index.
With a matching index even a checkpoint can skip reading the seed body.

A client may still send an object the branch stores. It leaves out only
what the commits it builds on hold in their own trees, so reverting an
older change, or restoring a directory, sends the old blobs and trees
again. Such a pack is completed against the branch's snapshot as an agent
push is ("Private Git over SSH"). The ID of every sent copy is computed
from its bytes, and each copy counts against the entry, object,
inflation, depth and memory limits. What the snapshot holds then stays
behind: the stored copy remains the only one, the increment kept has no
entry for it, and a delta that names the sent copy, by ID or by offset,
travels whole. A pack that carries one object twice is refused.

Thin pushes can extend a delta chain across revisions. A pack whose
deltas would carry a stored chain past the depth (64) or chain size
cap is completed against the branch's snapshot as an agent push is
("Private Git over SSH"): each object whose delta base the snapshot
stores travels whole, so no stored chain grows, and every other entry
keeps its compression. The client needs no retry. The other limits
still apply.

The receiver holds no database session while waiting for the sender or
verifying the pack. Publication uses the same store identity, epoch and
branch checks as `update-refs` with the advertised tip or absence as the
lease. Only a confirmed commit gets a positive status.
An unknown outcome closes the exchange without a verdict. After a lost
reply, inspect `show-ref` and `ref-log` before retrying.

Keep this command local. A caller who controls its arguments can choose
the target. It provides no identity, durable reservation, revocation,
session deadline or SHA-1 collision detection. Do not install it as
an SSH forced command or give it to sandboxed contributors.

### Private Git over SSH

`td-forge ssh REPO PROJECT NAME` serves one stateful v0 Git
exchange, one [task](#task-workers) or [feedback](#review-feedback)
read or one [issue](#issues) or [check](#shared-ready-reports) request
under an operator-installed forced command. See the
[operator steps](OPERATOR.md#grant-an-agent-workspace). The server supplies
SSH_ORIGINAL_COMMAND. For Git accept exactly git-upload-pack or git-receive-pack,
one space and the single-quoted project path with at most one leading
slash, and nothing after it. PROJECT and NAME use builder name syntax.
No shell evaluation or client filesystem paths. Each exchange is
pinned at admission to one database snapshot of main and every branch.
Revocation prevents new sessions and pending writes.
Enforce storage, process, memory and connection limits at the host.

An exchange has no limit on its length: a clone or a push that moves
goes on, however large the repository and slow the line. One that stands
still ends, with the reason on stderr and exit status 1:

- when the forge has waited 600 seconds for the client, to read from it
  or to write to it, while less than 4 MiB moved. Each 4 MiB begins the
  count again, and time the forge itself works does not count. That is
  7 KB a second, a modem's rate. While it waits an exchange holds no lock
  and no database session. A clone keeps the pack files it sends open, so
  one that a repack replaced still takes its disk space. A push holds what
  has come of its pack in memory, at most 256 MiB, and so for no more than
  eleven hours of waiting. A small request has the 600 seconds for all of
  its waiting;
- when the forge's own work takes 600 seconds without a step: a database
  answer, an object verified, a body inflated or 64 KiB of a pack file
  hashed ("Work checks"), so reading from a slow disk ends nothing. It ends
  a session whose database does not answer. The outcome of a push may
  then be unknown.

The second does not count while the exchange rebuilds an index, which
serves every later reader, each of whom would start it again, or waits
its turn for one, as the steps are then another process's.

The forge is the one remote a trusted agent uses, named `origin`, with
plain Git: `git fetch` reads main and every branch, and `git push origin
HEAD:refs/heads/NAME` writes the branches the grant covers. A grant
names one branch, or a prefix ending in `/` under `refs/heads/`:
`refs/heads/` covers every branch, and `refs/heads/work/` covers
`refs/heads/work/x` but not `refs/heads/workx`. No grant covers main.
Grants are permissions, not reservations: two keys may share one, and an
operator's branch under a prefix is writable through it. Give each
machine its own name and each account on it its own key.

`set-agent REPO NAME PREVIOUS BRANCH|PREFIX/ MODE` requires main
protection. Zero enrolls a new name. Each change checks the prior
version and advances it; it may change the grant. The modes are write
for SHA-256, trusted-sha1 for explicitly trusted SHA-1 writers and off
to suspend. Keep the local operator commands private. `agents REPO`
prints NAME GRANT BRANCH MODE, where BRANCH is the grant's branch or
prefix. GRANT combines version and store epoch, so a restore marks
every grant restored and refuses it until set-agent runs again. A
session reads NAME's grant at admission: an enabled mode matching the
store's format and the current epoch, else it refuses, so `off`
refuses reads too. The session then pins the version it read, and
the write transaction requires that version to be current. A grant
change thus refuses the running session's next write, and the next
session uses the new grant; the forced command never names a grant.
`agent-pushes REPO [AFTER]` pages up to 128
entries of ref generation, actor and version in ascending order,
exclusive of AFTER. Join the generation with ref-log for the submitted
edit.

Reads advertise HEAD as a symref to main, main, then every branch, to
every enabled grant. Negotiation acknowledges every commit of main's
snapshot the client offers, and main travels as nothing, a stored
suffix, the objects the client lacks or whole, as "Publication
boundary" states. Each other wanted branch adds, as whole objects and
at most once, every object of its snapshot that main's snapshot lacks.

A push advertises the same refs with their current tips, so the
client's own lease check works, and capabilities report-status,
delete-refs, ofs-delta and the object format. A push carries at most 64
commands and one pack. Each command is its own transaction and gets its
own `ok` or `ng` line, so some may land while others are refused; the
unpack line reports `ok` unless the pack itself was refused. A command
is refused as "not a branch" for a tag or any other name outside
branch syntax, "main is protected" for main, "branch not granted"
outside the grant, "stale old tip" unless its old ID equals the
advertised tip, and "named twice" for a second command on one name.

- A fast-forward extends the branch's own snapshot.
- A creation, or any other update, which replaces the branch (a forced
  push or a passing `--force-with-lease`), seeds the branch from main
  and extends that. The seed is main as it stood at the newest main
  tip the pushed history contains: "Where a branch meets main" says
  how it is found. A branch need not contain the current main, and
  landing rebases it ("Local landing"). The seed and the submission occupy
  consecutive ref generations in one transaction with attribution, and
  a replaced branch's preparation, checks and approval start over.
- A deletion removes the branch with attribution and closes its
  submission. Its history, preparations and decisions stay readable.
- Landing all of a branch's submission deletes the branch in the
  landing's transaction, as a ref event at the landing's generation.
  Pushing that name again starts a new branch. Landing a prefix keeps
  the branch.

Each of these ends the branch's submission, so the transaction also
cancels the submission's running check attempts ("Check override" says
what their endpoints and workers then do): no check of a revision that
is no longer the branch's can complete.

A client omits every object reachable from any advertised ref it holds
and may send deltas against them. A pack that does not extend the
chosen snapshot alone, such as one that repeats objects the snapshot
stores, is completed in memory: delta bases and missing
objects are taken from the snapshots of the branch's previous tip,
main and then each other branch, and the completed pack is verified
again like any other. Each object outside the base travels as its
entry was sent or stored by the donor, a delta naming its base by ID,
while that base travels too and the chain stays within the depth and
chain size caps; otherwise it travels whole. The completion is thus
about the size of the compressed push and what it borrowed, however
far the branch drifted from main, and no delta reaches into the base,
so no stored chain grows. Every object held in memory, sent or
copied, and every borrowed entry counts against one budget of the
256 MiB pack limit, so the uncompressed closure a push needs beyond
its base snapshot is bounded by it. A dry run, disconnect before submission or stale lease
publishes nothing. The same inbox and decision rules apply.

A refused pack names the verification cap it crossed (td-git's
`Bound`: pack size, snapshot size, object count, object size, inflated
data, DEFLATE blocks, chain size, chain depth, reconstructed data, links
or completion memory) on the pusher's stderr. Only the client's own
chains can reach the depth or chain size cap, so its message adds the
remedy, `git -c pack.depth=50 push`. A line naming the cap, with the
time, branch and agent, how the pack failed as an increment of the
branch or of main, and the sizes of the pushed pack, the completed
pack and the stored snapshot it did not fit, is appended to
`push-refusals.log` in the repository directory. It is formatted in
stack storage, so a refused reservation is described too. Past 1 MiB
the log is renamed to `push-refusals.log.1` and started over. It is a
diagnostic only: no export or backup includes it, and a refusal stands
whether or not its line is written.

#### Where a branch meets main

Main's states are its ref events: each landing, set-main or import
leaves main at
one tip, generation and snapshot, and every past state stays readable.
A partial index on main's event tips finds the generation that left
main at a given commit. Only an event that names main first in its
transaction, as a landing does, is such a state; a tip a multi-ref
import set after another ref seeds nothing, so a push based on it
seeds from the state before. The forge first tries the pack as an
extension of the branch's own snapshot, then of main's current one,
if that is a state. Otherwise it
completes the pack from the donors, takes the commits of main's
snapshot where the pushed history first leaves the pack, and follows
each one's first parents, at most 64 steps in all, to a commit that
was main's tip. The newest such state is the seed. A state already
holding the most increments of a snapshot gives way to the one before
it, so seeding never checkpoints a past main. With no main tip in
reach the command is refused as "history meets no tip of main". A
branch seeded from a past state is still an exact snapshot of its tip,
so verification, checkpoints and caches treat it like any other.
Main's current snapshot remains a donor, which limits how far behind a
branch may start only by the pack budget.

### Delegated SSH keys

The store holds every delegated key in `delegated_keys`: the Ed25519
point (unique), its role, an optional label, who added it and when.
An agent's role is `agent NAME` and names no grant. The other roles are
`builder NAME`, `worker NAME`, `reviewer NAME`, `reader`, `backup` and
`retry NAME TICKET JOB running|fail|canceled`, with builder name syntax.

- `add-key REPO ROLE... [ssh-ed25519] KEY [LABEL]` adds one key in one
  transaction. It refuses a key that is not a canonical Ed25519 wire
  blob, an unknown role, a label outside 64 bytes of letters, digits
  and `._-@:+`, a key already delegated to any role and, checked in the
  transaction itself, a table of 512 keys.
- `remove-key REPO KEY|SHA256:FINGERPRINT` removes one key in one
  transaction.
- `list-keys REPO` prints FINGERPRINT ROLE LABEL ADDED_BY ADDED_AT per
  key in key order, `-` for no label and ADDED_AT in UTC.
- `sync-keys REPO FILE` replaces the absolute FILE whole, mode 0600 in
  a private directory, with one `restrict,command="ROLE" ssh-ed25519
  KEY` line per row and nothing else. It holds an exclusive lock on
  FILE's directory from before it reads the store until the file is
  replaced, so concurrent syncs finish in order and an earlier snapshot
  never replaces a later one.

Keys belong to the store, not to one repository, so these work before
`init`. The table is the only source of truth: SSH servers that cannot
ask a program for keys read the derived file. Since such a server
exports no key identity to the session, the file's forced role is what
binds a key to its role, and only `sync-keys` writes it.

The first `sync-keys` against a store without the `key_import` marker
imports FILE once, in the marker's transaction. It takes each line in
the format above, keeps every role but rewrites `agent NAME GRANT` as
`agent NAME`, and skips with a log line any malformed or repeated line,
a key already in the table (added before this first sync) and any line
past the room left under 512. A key that `add-key` delegates between
the import's read of the table and its transaction keeps its row; the
import's insert of it does nothing. The transaction counts the table
once, in its last call, and refuses more than 512 keys; the import then
reads the table again, at most three times in all. FILE stays as it was
until the marker is committed and the derived file replaces it, so a
failed import keeps the old keys serving. Once the marker exists FILE
is never read again.

### Local submission inbox

`td-forge inbox REPO` lists one active submission per branch in branch
name order. Each line holds `REVISION BRANCH TIP`. A successful
`receive-pack` that changes a ref makes its ref transaction generation
the new submission revision in the same commit, including at a pack
checkpoint. A no-op push has no effect. Operator imports and forks
do not submit anything. Replacing or deleting a branch with
`update-refs` removes it from the inbox.

`td-forge submission-log REPO BRANCH` lists all received revisions
under that full ref name, oldest first, as `REVISION OLD TIP`.
BRANCH follows the `receive-pack` naming rules. A new
branch has `-` for OLD. Gaps are normal. Deletion preserves history,
and resubmitting even the same tip creates a distinct revision.
Both commands read one database snapshot. Discard partial output on
error. Revision numbers are local to one repository history. Re-read
after restoring a backup. These commands are private operator tools
and make no assertion about authorship or readiness to land.

### Draft branches

A branch under `refs/heads/draft/` is a draft: unfinished work kept on
the forge. It is pushed, fetched, replaced, deleted, listed by `inbox`
and backed up like any other branch, under the same grants. It is never
prepared, by a queue pass or by `prepare`, so it has no ticket and with
that no checks, approval, standing approval or landing. The name alone
decides this; no command or page changes it, and the store records
nothing more. A pushed commit becomes a pull request when it is pushed
under a name outside `draft/`; the draft stays until it is deleted.

`queue` gives a draft the state `draft`, and the review site lists
drafts in a group of their own, without a link, since the PR page shows
a preparation. [Set-main](#set-main) is the owner's own move of main and
takes any branch, a draft included.

### Protecting main

After importing main, use `protect-main REPO EXPECTED PREVIOUS SCOPE SUITE`.
Pin the current main ID and the current policy version, initially 0.
A successful write increments the version. `main-policy REPO` prints
`unprotected` or `VERSION SCOPE SUITE`. Inspect it after a lost reply.
Protection is permanent. From
that point a direct replacement or removal of `refs/heads/main` through
`update-refs` aborts the entire transaction. Ordinary receive and fork
already refuse that destination. After protection main moves only by
a landing or the owner's [set-main](#set-main). Policy changes leave
ref history alone.
This is a local operator boundary. Restrict access to the database role.

SUITE is a nonzero lowercase SHA-256 of the required suite definition,
toolchain, environment and policy inputs. Use `candidate` for checks of
the resulting integration. Use `branch` only when the suite tests the
submitted work independently of target movement. Rotate the policy for
changed inputs, even when restoring a previous definition.

Use `split` for a reusable branch suite plus a fresh check of the
prepared result. Include both definitions in SUITE. Run the reusable
part under CONTEXT and the fresh part under TICKET as its separate
one-use check key. Require both latest attempts to pass. A new
preparation always needs a new result check, even on the same base.

### Durable preparations

`prepare REPO BRANCH REV:TIP AGAINST THROUGH COMMITTER PREVIOUS`
prepares a candidate for protected main using the same replay as
`landing-series`. AGAINST is main's tip or, for a PR on another, the
result of that one's candidate ("Stacks"); it first looks at every push the
forge has not seen, as a pass does. Require a pending review. Compare
PREVIOUS to the last preparation number for this revision, initially 0.
Recheck the active pin, decision number, main ID, store identity, epoch and
policy version after replay. Success records the inputs, exact result and
committer in td-db without moving refs. It writes no pack of the result,
only of the one below that a PR goes on. Each new preparation supersedes
the previous one, even for identical inputs.

Output is one line. `candidate-log REPO BRANCH REV:TIP` prints these
lines oldest first, also for historical submissions. Inspect it after
a lost reply. A log entry is historical evidence only.

```text
NUMBER TICKET SOURCE_BASE THROUGH AGAINST RESULT TREE DECISION VERSION SCOPE SUITE CONTEXT
```

TICKET is a fresh random 32-byte identifier in lowercase hex. CONTEXT
is the check key to use with the check commands below. SOURCE_BASE
is the exclusive source commit preceding the selection. CONTEXT binds
the suite, version, store identity and epoch, submission revision and
both endpoints of the selection. Candidate checks additionally bind
the main and result IDs. Branch checks may carry over to another
preparation of the same selection after a clean replay. Rotating
policy, restoring a backup, selecting a different prefix or pushing a
new revision requires fresh evidence. Reuse of a check never carries
over approval.

For a current preparation use `candidate-diff REPO TICKET`,
`candidate-diff-series REPO TICKET`, `candidate-series REPO TICKET`
and `candidate-bundle REPO TICKET`. These use the corresponding
landing formats. Read the selection, committer and pins from the
ticket. Require the active inputs and recompute the result ID before
exporting commits or a bundle. Review and check work can proceed
without approval. Each view is advisory and can become stale after
selection. Always discard incomplete output on failure.
The bundle of a PR [on another](#stacks) also holds the commits of those
below, over main.

### Check attempts

A check of a push has a key, its CONTEXT: a candidate's own, which
[preparation](#durable-preparations) derives from every input the result
depends on, the ticket of a split result check, or one of those that an
automatic landing needs ([Standing approval](#standing-approval)). With the
inbox pin `REV:TIP` it names a series of attempts. EVIDENCE is the SHA-256
of the retained report. Both digests are nonzero, lowercase and full length.
The forge does not run code, accept check claims from Git or grant approval.
Only the endpoint that gave a [connected builder](#connected-pool) a job
records its verdict.

- `check-status REPO BRANCH REV:TIP CONTEXT` reads the latest attempt
  for an active submission in one snapshot. Output is `unchecked` or
  `ATTEMPT STATE EVIDENCE`. Only a current `pass` is a reuse candidate.
- `check-log REPO BRANCH REV:TIP CONTEXT` lists all attempts oldest
  first, including after a new push or deletion. The change that
  archived the log canceled its running attempts. A store migrated
  from schema version 6 or earlier can still hold an archived
  `running` attempt, a start without a completion or retry. It can
  no longer complete.

Both read commands use a single snapshot and print `-` for missing
evidence. Discard partial output on error.
Before restoring a backup, fence old workers
and discard outstanding requests. An attempt number can recur after
rollback. A fresh push always starts with no results, even if its
tip matches an older submission.

### Check scheduling

An endpoint claims a check for its builder. It refuses a suite that is not
the policy's, goes through the current pending tickets in [their
order](#the-order-of-checks) and claims at most one unchecked key. A key
whose latest attempt an [override](#check-override) canceled counts as
unchecked for a later ticket, and so does one that waits for its [second
run](#a-second-run). It skips an overridden ticket, and never retries
otherwise, supersedes ongoing work, approves or lands. Concurrent endpoints
can hand out different jobs.
The start, unique random job ID and ticket association commit together
under the active pin, epoch, policy, decision, preparation and main.
The worker is then sent the job's line:

```text
JOB STAGE TICKET BRANCH REV:TIP SOURCE_BASE THROUGH AGAINST RESULT TREE SCOPE SUITE KEY ATTEMPT FULL_ATTEMPT FULL_EVIDENCE
```

STAGE is `full` for CONTEXT, for the key of its own an automatic landing
needs ("Standing approval") or for a group's key, or `record` for a split
result under TICKET. Schedule a record only after a full pass. Give that worker
the exact full attempt and digest to verify. Use `0 -` for a full
job. A job ID is a correlation value, never authentication. Keep
operator access away from workers.
A failed report remains failed until explicitly retried.

A verdict requires the same epoch, active revision and latest running
attempt, so a canceled job's late report is refused. A concurrent main move
can leave a useful full pass. A displaced result cannot authorize another
ticket.
Use `job-log REPO BRANCH REV:TIP KEY` for the recorded associations,
including after the branch moves. Rows are `ATTEMPT JOB TICKET STAGE
STATE EVIDENCE`. An attempt that an operator recorded by hand, which an
older forge allowed, has no job and appears only in `check-log`. After
a worker outage look at both logs before retrying.

#### Retry a check

`retry-check REPO SUITE TICKET JOB running|fail|canceled` puts a job's check
back for the builders. Supply the current ticket and the job and state observed
in the log. JOB must be the latest attempt's, in that state, at commit. A pass
and an attempt without a job are never retried. One transaction ends the
attempt, a running one as `superseded`, and puts after it an attempt that is
`canceled`, has no job and is marked as asked for. `check-log` lists it. The
next connected builder takes the check with a new attempt, under the rules of
"The order of checks". The command starts nothing itself and prints:

```text
waiting BRANCH REV:TIP KEY ATTEMPT
```

- It holds for each key: the candidate's own, its result check's, that of
  the check on the current main and [a group's](#a-group).
- The last two serve only a landing by itself, so they are refused while
  automatic landing is paused or main's policy allows none, and while the
  branch, or one of the group's, has no place in [the line](#the-line), as
  on hold, where a review asks for a fix or none allows it yet, where it
  [waits for an issue](#waiting-for-an-issue), or where a
  check of its own failed or was lost too often. The refusal names the
  branch, and says why and what lifts it. If it comes after the retry,
  the check waits or ends like one that was never retried. The queue, the
  PR's page and `checks` say why, and it goes on once that is lifted.
- A group ends with the retry of its check. The same transaction ends the
  open group that one of its branches is in, as a half of it, also where that
  waits for its second run, and the running full check of a single branch of
  it: that is no lost attempt, and a later report of it decides nothing. The
  group's branches may then be checked together again, with the others of the
  line. TICKET is the job's. A group of which a branch has landed, was pushed
  again, was decided or lost its approval is not retried.
- A second retry of the same job is refused, since a later attempt stands.
  So is one after a push, a decision, an override or a move of main: the
  ticket, or the group, is no longer current. A push while the check waits
  displaces it like any other.
- A late report of a replaced job is refused.
- Lost attempts of the key before the retry no longer count ("Lost jobs"). A
  retry that a builder takes and loses is handed out again like any
  other check.

A previous full job can belong to a displaced ticket only when the
current ticket uses exactly the same check key. A result check is
always ticket-specific.

A claim alone replaces a canceled attempt, which has no
verdict to lose, and needs no retry, unless its key has lost two
attempts; then only a retry naming the last job runs the check again.

`free-checks REPO` ends each running job that no builder was given, as an
older forge could start one, without a verdict and as no lost attempt, so
that the pool can take its check. It clears the key's lost attempts too. It
looks at every running attempt. The server profile's `prepare` service runs
it once as it starts. It goes with [a next schema
version](#local-branch-transactions).

### The order of checks

One pure function, in `repository/integrate/order.rs`, says for each push
which turn its next check has, or why it has none. Claims go by it, and
the queue, the PR's page and [`checks`](#shared-ready-reports) say it in
words.

| Turn | The next check of a push |
| --- | --- |
| 1 | A result check: it takes seconds and is all its landing waits for |
| 2 | A full check, approved to land when ready, and a review allows it |
| 3 | A full check, approved, and no review allows it yet |
| 4 | A full check, not approved, and a review allows it |
| 5 | A full check, neither |
| 6 | A check of a push on hold: it cannot land, but its author learns the result |

A review does not allow a push while another is `wanted` or `reviewing`.
The full check on a moved main that only a landing by itself needs has
turn 2. Within a turn the oldest push goes first. In turn 2 the branches of
[the line](#the-line) keep the line's order: each counts as old as the
oldest push it goes before, and one the owner moved to the front goes before
all. An endpoint takes [a group](#a-group) at its first
branch's place. The [second run](#a-second-run) of an open group goes before
all others of the line, and only its own branches are told that it covers
them.

For every six hours since its push was first prepared, a full check moves
up one turn, but not past turn 2. There it is among the oldest. So a push
is checked in the end, whatever is pushed, approved and reviewed meanwhile.
One on hold stays in turn 6.

These get no check. The first that holds is the reason told:

- for the full check on a moved main, a branch on hold: only its landing
  needs that one;
- a PR on [another](#stacks), except in a group;
- a candidate whose commits are too large for a check, which reads one
  bundle of at most 256 MiB;
- a key that lost two attempts ("Lost jobs");
- for its full check, a push of which some reviewer's latest
  [review](#agents-reviews) asks to wait, or which the owner or an agent
  [holds](#comments-on-a-pr) until it is fixed, since it has to be pushed again
  anyway. Its result check, after a full pass, goes on. That reviewer's next
  review, the end of the hold, a push or a [check override](#check-override)
  ends this. Where no review comes, for want of a reviewer or because it
  failed, checks go on;
- for its full check, a PR that [waits for an issue](#waiting-for-an-issue);
- for the full check on a moved main, any time at which nothing may land by
  itself: automatic landing is paused or main's policy allows none, or no
  review allows the push yet.

A push's own check, or its result check, that `retry-check` put back goes
with the approved and reviewed ones, and neither a hold nor a
review keeps it back or puts it last. The check on a moved main has no such
privilege. A retry that the operator pins to one connection is held up by
neither the turn nor these reasons, but for that check. A PR on another has no
check of its own in any case.

A review that asks to wait, or a [hold](#comments-on-a-pr), can arrive while
the push's full check runs, and an issue that it waits for can be reopened.
The next landing pass then ends that check, as no lost attempt, if a
full check of another push waits for a builder. One of a push on hold does
not count, as it has time. Otherwise the check goes on: its result still
tells the author something. A check that no connected builder took goes on
too, and so does a push's own that the operator retried.

An endpoint hands out no full check in the moments when that would keep the
line back for the length of one:

- while a branch of the line or of a group has passed and is about to land,
  which would leave a builder busy when the next group can start;
- while the open group is about to end, having failed, been lost twice or lost
  one of its branches before its second run, for the same reason: the next
  landing pass ends it, and only then its halves are due;
- where the line changed while its next group was put together, which the next
  look, a second later, sees;
- while all that the next group waits for are checks that end in seconds, be
  it a result check or the full check of a branch that changes documents only
  ([the small slot](#the-small-slot)), for the same reason;
- while an approved branch that a review allows is not yet prepared on the
  current main, or on the PR below, though nothing blocks that. Else one
  branch would be checked alone that goes with the others.

A line with a longer check that runs keeps no other builder idle, and result
checks, a retry pinned to one connection and, where the group waits for
checks that end in seconds, a small slot go on. So that a landing, a
preparation or a short check that hangs stops no others, each endpoint waits
at most two minutes on one main, and then hands out what is due outside the
line. That also bounds the wait where `prepare-live` is down or waits for
room in the store, since it alone lands and ends groups.

A candidate whose check cannot be handed out for a reason of its own, as
where a pack is missing, keeps nobody back: the endpoint says so on stderr,
takes the next one, and tries it again after 15 seconds and then after
longer, up to five minutes. A bundle over a push's limits leaves the empty
file `too-large-TICKET` in the repository's directory, and is not made again.
Such files go after 30 days, when another is written. Where branches cannot
be checked together for such a reason, each is checked by itself.

While this machine is about to restart, no full check starts ([A restart
for an update](#a-restart-for-an-update)).

[The small slot](#the-small-slot) of a builder takes the checks that end in
seconds, in the same order, whatever full check stands before them.

### A restart for an update

`td-admin update-from-source --when-idle` installs an update and then waits
for the running full checks (td-update/ADMIN.md, "Restart when idle"). Its
root service says so in the file that `TD_FORGE_RESTART` names, which the
appliance sets to `/run/td-restart/state`. Without that variable there is no
such machine, and none of this applies.

While the file says `waiting` or `restarting`, no full check is handed out,
not on an explicit retry either, and a push that this holds back says so. A
claim looks again under the builders lock. Result checks go on, and so does
[the small slot](#the-small-slot): the restart does not wait for these.

While it says `waiting`:

- the queue page and [`checks`](#shared-ready-reports) begin with "Update
  installed, restarts after the running check, at the latest at" and the
  time.
- each pass of `prepare-live` looks under the same lock whether a pool job
  is held outside a small slot. If none is, it writes `idle JOB`, with the
  number the file gave, to `idle` in the run directory, and otherwise
  removes that. So "idle" cannot cross a claim. A [send to a
  mirror](#a-send-that-was-cut-off) whose process lives keeps "idle" away
  too. New ones begin meanwhile, so one can still be cut off, and is then
  tried again after the boot.

While it says `restarting`, a job that ends for want of its endpoint or its
worker is no [lost attempt](#lost-jobs): its check starts over. The word is
read when the job ends, so once td-admin has taken it back, as after a
reboot that the supervisor refused, a job counts as lost again. An endpoint
killed with the machine says nothing. So the first recovery after a boot,
known by the missing `swept` in the run directory, ends the jobs it finds in
the same way.

The file counts until ten minutes after the time in it. One that cannot be
read says nothing. A clean check of main is no job of the forge and is not
waited for: one that has its machine to itself goes on without the
connection, and another starts again when that machine is next idle.

Beside that file td-admin keeps `update`, which says how far its last update
is; [`status`](#what-an-agent-may-read) reads it and nothing else does. The
forge takes it only from a regular file of at most 128 bytes, following no
link, that holds exactly a job's number, one of the words of
td-update/ADMIN.md and a commit or `-`. Anything else is `unknown`.

### Lost jobs

Only the endpoint that offered a job (`serve-builder` or `serve-ready`)
can record its report, so a job whose endpoint is
gone can never complete. The forge cancels such a job's attempt
without a verdict and records it in `lost_attempts`:

- An endpoint whose stream fails before the report, as when its
  worker exits or loses its connection, or whose report fails
  verification, cancels its job before it exits.
- An endpoint still waiting past the guest monitor's limit for the
  stage (4 hours for a full check, 2 for a record) and one hour more
  cancels its job and exits.
- An endpoint killed outright cancels nothing. Each pool job records
  the slot that took it, and recovery cancels every running pool job
  whose slot is no longer busy, or is busy with a later job of that
  slot. A job claimed before slots were recorded counts as held while
  any slot of its builder is busy. Recovery runs under the builders
  lock, which a claim holds until its endpoint locks its slot shared,
  so it never meets a half-made assignment. It runs when the pool
  selects an endpoint to claim, in each `prepare-live` sweep, and
  before the forge answers a worker's reconcile request ("Desktop
  worker").

An attempt that a restart of the forge cuts off is not lost ("A restart
for an update"). A lost attempt reads `canceled` in `check-log` and on
the pages, and is claimed again automatically like any canceled attempt,
unless two attempts of its key were lost: a check that keeps losing its
worker then waits for a [retry](#retry-a-check) naming the last job, or for
an override. Recovery never reads a worker's local state and
never infers a verdict.

### A second run

A check that fails once and passes on the second run counts as passed, and
the page says so. Some tests fail now and then with nothing wrong in what
is checked, and one such failure costs every branch of a group its landing.

The forge decides on a second run when a full check's red report arrives.
It gives one, and one only for a key, where

- the report has its whole manifest. A guest that was lost, ran out of time
  or could not be set up leaves none, or no report at all; those are "Lost
  jobs" or failures. Where the manifest says that answers are missing, one of
  them may be a failure that is not one of chance;
- every step that failed runs tests: a crate's or the workspace's
  `cargo test`, the native compositor's or a cryptographic crate's tests, or
  a recipe check, among them `recipe-rs`, the tests of the recipes and the
  evaluator. Clippy, formatting and the other gates give the same
  answer each time, so one of them among the failures ends it;
- the owner waits for the pass. The check is [a group's](#a-group), or that of
  one branch with a [standing approval](#standing-approval), be it on hold;
- for one branch, it changes no file of a crate whose tests failed. The step's
  name says the crate: the directory of its manifest, or for the workspace
  everything but Markdown outside the `td-*` directories. A failed recipe
  check counts as the branch's own, since only the builder knows all it reads.
  The push that was checked is what counts: a check in split mode goes on when
  main moves, and its second run is then that of the candidate on the new main.

The last rule does not hold for a group, whose pages name the branches that
change the crate instead. A red group costs all its branches their
landing, and halving would not find a rare fault either, as each half passes
with the same chance. One branch's failure costs that branch alone, and its
author is the one who can tell whether the change made a test race. A step
runs only where the change touches something it reads, so every failure may
be the change's own; the crate is where the forge draws the line.

The first attempt stays a failure with its report. The transaction that
records it adds a row to `second_runs`: the key, the attempt, and the
branches, steps and tests to name, in this order, at most 4096 bytes, after
which it says `more`. So the names of tests, which submitted code writes,
crowd out no branch. While that attempt is the latest the check reads `again`.
It is neither passed nor failed, keeps its branch in the line and its group open,
and is handed out at the line's turn without a retry. The group's second run
is put together from the stored branches and must come to the same key;
where it does not, the group ends without having failed. It is given out only
while each of them has a place in [the line](#the-line), and the claim's
transaction refuses it where main or a branch's push, approval, hold or
decision is another than when the group was put together. Once one is on hold
or held by a comment, or waits for an issue, or a review of it asks to wait or
is awaited, the next landing pass ends the
group; the same branches, put together again, get the second run still due.
Once the second run has failed, the check has. If it is lost, "Lost jobs"
applies, and what is handed out after that is still the second run. A
person's retry takes its place, runs
everything and compares nothing. No page calls it a second run.

The steps that failed must run again and pass. A worker that greets with
`td-forge check 9` or `td-forge check 10` is told of the first run.
FULL_ATTEMPT and FULL_EVIDENCE of its full job name the failed attempt
and its report. For version 10 only, the forge appends ` alone` after the
evidence on the second run of a single branch. Without that marker the
worker never [compares tools](#the-check-tool). If its
REPORTS holds that report, it ran the first run, so its list of passes has
none for what failed, and it lends the list ("Reused passes"). Any other
worker lends nothing, so everything runs. The forge reads both reports and
takes a pass only where each step that failed first has the answer `pass`, not
`reused` and not missing. Else the report is refused, as one that fails
verification.

The PR pages of every branch concerned and the record of its landing name
what failed first and link to that run's log, for one branch as for a group,
and for its own check as for the one on the main it landed on. The names of
tests are what the output said. After the pass the forge files an
issue "Fails by chance" for each step, or adds a line to the open one of
that title. A line names every branch that the check covered; the oldest
such lines go when the description is full. If the
tracker refuses, the endpoint says so on stderr and the check stays passed.

A fault that shows only now and then in new code can pass this way. It is
named on the page, its step has no pass on the list of the worker that saw it,
so every later check there runs it, and the clean check of main runs all
("The clean check").

### Check transport

An endpoint resolves the candidate's two pinned inputs and makes the
verified incremental bundle under the allocation budget before it commits
the claim. A local failure at this point leaves no running job. For each
job `work-checks` launches its runner, a fixed trusted program, directly
with an empty environment, working directory `/` and stderr discarded.
The same argument size and absolute program path limits apply as for
mirrors. No repository value appears in the command line. Use a trusted
supervisor to bound the whole process group including descendants.
The synchronous exchange has no built-in timeout.

The runner is a trusted bridge to an isolated worker. It runs with
the privileges of `work-checks`. It must never build or execute submitted
code itself. It gets [the job's line](#check-scheduling) followed immediately
by the incremental `candidate-bundle` on stdin. The bridge must read
to EOF before replying. Verify the suite and job, obtain trusted
base history through AGAINST, validate the bundle and check the
result commit and tree in isolation. Verify any prior report against
the full attempt and digest. Preserve the reports independently of
the disposable worktree. Authenticate worker replies and verify the
result against these exact inputs before returning the digest.
Never forward untrusted build stdout as the bridge response.

Return exactly `JOB pass|fail EVIDENCE` with one ASCII space between
fields and one final LF, then EOF and exit zero. The verdict is recorded
only after a complete exchange. An actual failed check is a successful
delivery. An exchange that breaks records none ([Lost jobs](#lost-jobs)).
Keep the forge and its sockets, publish keys and other submissions away from
the worker.

### Optional ready runner

`ready-runner SUITE BUILDER OBJECTS SOURCES TOOLCHAIN SCRATCH REPORTS [--build-cache DIR | --kvm DIR [--vm-memory-mib MIB]]`
implements the check transport for candidate and split policies.
The operator supplies fixed absolute paths to a private worker running
as an unprivileged development account. Use a trusted, stable td-builder
executable, a dedicated Git objects directory containing only trusted
main history through AGAINST, a warmed td source cache, a prepared Rust
sysroot with Cargo available to the job, disk-backed private scratch
outside /tmp and a separate private directory for reports. Include all tools,
runtime, check rules and reuse policy in the suite digest. Keep the
inputs stable for the entire exchange. Do not use a Flathub runtime.

#### The check tool

BUILDER is a program, or a private directory named `checker` in which
the runner builds td-builder from main itself; `worker setup` configures the directory. In
that case each check runs the td-builder of the exact main commit it is
checked against, AGAINST, so a landing that changes a rule applies to
every later check without a new suite. The suite states this rule in
place of a builder digest: landing on main is what admits a check tool.
A submitted branch never supplies it.

The runner first requires AGAINST in the mirror's main, fetching if
needed, so the mirror must be a bare clone of its own with an `origin`. Under the directory's lock it checks that commit out into
`src` through an index of its own, builds with the configured toolchain,
locked and offline, and publishes `tools/COMMIT` by rename. A child process
makes the copy, so no descriptor open for writing it reaches what another
slot starts, which would leave the new tool "busy". A later check
against the same commit reuses it. An interrupted checkout is started
again from nothing. Tools no check has used for seven days go, except the
one of the newest main. If a commit's td-builder does not compile, that of the newest
main that did is used, so a branch that repairs main can still be
checked. With none, or on any other fault, the runner fails without a
verdict. A line near the end of the check's output names the commit the tool was built from, and says when it is an
older one and why.

On a failed full check of a submission, the inner helper gets up to 30
seconds to list changed inputs to td-builder. The log names those
files even when the check gets no second run, as for a rule that
refuses a new pin. An advisory comparison costs a full check slot and
therefore runs only if those files changed and the [second
run](#a-second-run) of a single branch has failed too. The forge marks
that job alone. A group, a manual retry, a record check, a clean check
of main and a pass get no comparison.

The adapter has already collected the verdict, manifest and log when
it starts the comparison in a fresh sandbox. The two sandboxes take
the same bundle read-only. Each has its own checkout and home. Only the
first gets lent passes and supplies answers to reuse. The second builds
the candidate's td-builder locked and offline and asks it to repeat
only the failed Cargo commands in the second run's manifest
([`CHECKS.md`, "Forge mode"](../CHECKS.md#forge-mode)). Only Cargo test
failures can earn a single branch a second run. If that run failed in
some other way, or lacks a whole account of the failures, the comparison
is unavailable. Suppress its output and report its status alone.

Allow up to 20 minutes for checkout, build and execution together, leaving
the last half hour of the four-hour job budget for boot, setup, cleanup
and reporting. End the comparison sandbox on timeout and reclaim its
checkout before writing the reply. Main's failure stands whatever the
comparison says. Landing despite it needs the owner's explicit
[check override](#check-override).

The runner checks the claim grammar, suite, prior proof and exact v3
bundle header. It invokes the trusted builder's Linux `host-sandbox
--job-cwd` per job. It mounts the private job directory at `/job` so
that Unix socket paths fit even on deeply nested hosts. It supplies a
private `/job/home`, an empty environment apart from fixed
runtime settings, private `/tmp` and offline networking.
Expose the machine's trusted system runtime (/bin, /usr, /lib, /lib64,
/td/store, /gnu/store and /etc/os-release where present), a synthetic
account for tools that clear HOME, a synthetic hosts file mapping only
localhost to 127.0.0.1, the two trusted programs, base objects, toolchain
and sources read-only. Keep the synthetic files linked outside the job
mount until exit so nested test roots can bind them read-only again.
Supply only dedicated input trees.
The job searches /toolchain/bin, /bin and /usr/bin. On Guix it then
searches immutable store bin and sbin directories resolved from absolute
worker PATH entries and /run/current-system/profile/bin. Include the
selected profiles in the suite definition. The store must contain only
public inputs. Never mount a home profile or forward the worker's PATH.
For tools in a user profile, configure a fixed worker PATH via an absolute
`env` program before `ready-runner`, which starts with an empty environment.
If present, `SOURCES/crate-vendor` must be a real directory from an
idle, trusted main build. Full jobs copy it into a fresh checkout
cache with the same private copy procedure as the build cache.
Include the package metadata, vendor markers and locked archives.
These markers let td-feed skip fetching the package from the registry
to read its shipped lock. They confer no check verdict. td-builder
still verifies recipe inputs against the committed lock. A host sandbox
lacks what a branch pins anew until the snapshot is refreshed; a guest
[gets it](#pinned-files). Record checks skip the copy.
Keep personal data, other jobs, shared daemons, transport authority
and reports outside them. The reusable caches are immutable inputs.
Each job gets fresh writable build and verdict state. Supervise the
whole process group, limit resources and clean abandoned scratch
after fencing dead workers. This shares the worker kernel. Use a
dedicated build VM when that trust boundary is inappropriate.

Optionally start each full check with a trusted build cache. Supply
an absolute path to a consistent offline snapshot from trusted main.
Use just its `build-cache`, `seed-db` and `seed-store` directories
from [the shared ladder](../BUILD-CACHE.md). Mount them read-only.
The inner helper copies them into the job's private ladder using
the job's trusted `cp -a --reflink=auto`. Keep the snapshot
stable, owned by the builder and free of unrelated files. Never
import verdicts, daemon connections, scratch, personal data or
unreviewed output. Never write back from a job. Use an independent
trusted process to refresh the snapshot. Hold the private ladder's
ordinary shared build lock throughout ready so automatic collection
defers until the disposable job exits. Keep explicit eviction off.
A record check skips these mounts and copies. No scheduler decision depends on the cache.

Only the inner helper checks out a submitted commit. Initialize a clean
checkout with the pinned base, verify and unbundle even an already known tip,
require descent from the base and verify HEAD and its tree. Run the
trusted builder's `ready --forge --base AGAINST` with
`TD_CHECK_FORGE=1`, adding `--record-only` only for a record job with
a verified prior full pass. A guest's full check also finds the passes the
worker [lends it](#reused-passes). Forge mode answers no check from a
journal, memo or tool slot the run could have written
([CHECKS.md, "Forge mode"](../CHECKS.md#forge-mode)). The outer
process passes a pipe as `host-sandbox`'s standard input, the one
descriptor it passes on; the helper gives it to ready alone, with
Git and `cp` reading `/dev/null`. Ready writes the run's per-check
manifest there, which the outer process reads beside the log and refuses
past 4 MiB. It tells ready so in `TD_CHECK_FORGE_MANIFEST_BYTES`. Who
reads a report holds it in memory, and code under check can fill the
manifest, so there is a bound; 30,000 answers fit. A builder that does not
know the name keeps to 64 KiB. A manifest says itself how many answers it
lacks, and then the end of a failed check's log and the report's page say
that a failed step may be among them. An exit of one means ready did
not pass. This includes internal check host and provisioning errors
which ready also maps to one. A passing run whose manifest ready could
not write is an abnormal exit; a failing one still exits one. Inspect
the log before attributing a failure to the submission. Refuse runner
setup failures and abnormal ready exits without a verdict. No host
fallback is allowed. Discard the workspace before reporting.

Retain each report by its SHA-256 as an immutable file. It begins
with `td-forge ready 2` and LF, the exact claim line and LF, then
`VERDICT BUILDER_SHA256 BUNDLE_SHA256 OUTPUT_SHA256 BYTES MILLIS
MANIFEST_SHA256 MANIFEST_BYTES` and LF, the manifest, and the last
256 KiB or less of combined output. A passing report carries a
manifest whose header names the claim's tree and AGAINST and the
report's builder; a failed run may carry none. Its entries are the
builder's attestation from inside the job and rest on the provenance
rule like the verdict. Reports that begin `td-forge ready 1` carry no
manifest fields and stay readable. Hash and count the entire output
stream. The worker ends the output of a failed check with a list: each
step or command the manifest records as failed, then the tests the output
names as failed, at most 16 KiB in all and nothing where there are none.
It is part of that stream, so the digest, the length and the live log
cover it, and like the rest of the log it decides nothing. Elapsed time
covers sandbox startup through exit. Treat the log as untrusted bytes.
The steps of a check print beside each other, so the manifest of a failed
one also has the end of what each failed step wrote, after what its failed
tests printed if that is further up (`CHECKS.md`, "Forge mode"). The report
page shows it at that step, in the room that the rest of the page leaves and
up to 384 KiB: it stops at the first step that has no room and says how many
are left. The end of the log gives way last. `check-output` prints it for all of
them after the log. It is as untrusted as the log and decides nothing.
Submitted code can write to the manifest's run files, so the forge reads a
manifest once into a list of the steps that failed, each once by its kind
and name and with the last valid `said` line for it, and the page,
`check-output` and [the second run](#a-second-run) use that list. What they
do is bounded by the size of the manifest, not by a product of its lines.
Only the trusted outer process creates the response. Prior
evidence must match the full digest, passing stage, attempt, suite,
branch, revision, tip, source base and selection. Its builder may
differ, since main's can change between the two checks.
On the same ticket also require the original main, result and tree.
Across tickets the forge supplies the original pass only for a clean
replay under the same check context. A standalone deployment
shares the trusted report directory between workers. Keep it private
and back it up. The worker logs one `td-forge: timings` line per job
from the manifest, and the report page shows where the run's time
went.

### Disposable td guests

Select `--kvm DIR` on a Linux worker with a dedicated
[td runtime](OPERATOR.md#run-checks-in-disposable-td-guests). Use a
suite of its own. That of td's checks is the SHA-256 of
[`check-suite.txt`](check-suite.txt), which states where the guest, the
worker, the monitor and the inputs come from and the limits, and names no
digest, so an update that keeps to it needs no new suite. A suite that
pins these by digest changes with each of them. Nothing compares the worker
with the suite: the operator who installs it vouches for it
([suite rule](OPERATOR.md#enable-a-desktop-worker)). Validate the local
configuration before offering a slot. Never retry a failed VM job on the
host.

The authenticated worker remains outside the guest. It verifies the
claim and any prior report, hashes the trusted builder and received
bundle, and synchronizes only the trusted main mirror. It creates a
sparse 64 GiB Btrfs root from the runtime, worker executable,
toolchain and source snapshot. A directory lock serializes publication
and cloning in private scratch, released with an unlock before its
close, since the other slots spawn children meanwhile. The worker
syncs the image and stamp and renames the directory before any reuse.
The key covers the suite,
worker hash, local input directory identities and worker
ownership. The stamp checks the key, inode, length and change time.
It detects accidental replacement under a trusted account. The operator
must keep every input tree immutable and install changed content as a new
tree. Nested files are not hashed on each use.

Only a private writable reflink of the image is attached. A fresh
second disk holds the trusted builder and Git objects, exact claim, opaque
candidate bundle and [pinned files](#pinned-files) in a sparse 64 GiB
filesystem. A full check has a third, for [what it
builds](#the-landed-disk). There is no writable
host share, network adapter, SSH key or worker home. The one trace of
earlier verdicts is the list of [passes](#reused-passes) on the second disk.
Use only inputs approved for release to the job.
Protect scratch like the private repository.

The guest mounts the file systems it writes to with `nobarrier`, so a
sync in it is done once its writes are in the host's page cache, and no
test waits for the host's disk, which other work shares. Beside one
program that writes and syncs 1 GiB files on the host, a small sync in a
guest took 84 ms on average and 1.5 s at the longest with barriers, 1.7 ms
and 26 ms without: one run each, and no wait of 10 s was reproduced.
Nothing is lost by it: the page cache outlives the guest and its monitor,
and after a crash of the host no disk of a guest is used again. A kept
disk is synced by the worker itself ("The landed disk"). The option
leaves the order of the writes and all else of the file system as they
are. The reply is written to the disk itself, without a file system, and
is synced. A check runs no guest of its own and no test that cuts the
power of its machine; those are in the integration tier
(`INTEGRATION.md`), on the host. A guest whose disks must survive a crash
of the host never gets this option.

Direct boot via td-vmm sizes the guest from the builder, as
[Guest size](#guest-size) states. Limit monitor runtime to four hours
for a full cold build and two hours for the record check with a prior
report. The kernel sets the guest hostname
to `td-ready` so nested recipe tests inherit a valid name even without
system startup.
PID 1 mounts the guest devices and kernel filesystems.
It mounts the second filesystem read-only and runs the trusted adapter
as the non-root owner of the staged work directory. Inside the guest
that adapter invokes the same Linux job sandbox, with a private log
pipe for submitted code. The adapter writes one length-prefixed ready
report and its SHA-256 to a private file. After successful exit PID 1
unmounts the input filesystem, writes the reply into a reserved 8 MiB
tail beyond that filesystem and syncs. It then writes the completion
marker in the last sector, syncs and powers off.

Drain the VM's serial console from boot through poweroff. Keep bulk
output off that byte-at-a-time UART. Pin the job directory for td-vmm's
private virtio port and send only a fixed start byte from the worker.
PID 1 waits up to five seconds for the byte on the named port, then
gives the trusted adapter a nonblocking log descriptor. No submitted
process inherits that device. Mirror up to 64 MiB of raw sandbox
output. Stop on persistent backpressure and try to mark truncation.
Keep hashing the complete pipe even if the port is unavailable. Back
off connection attempts after ten seconds and stop after two minutes.
If poweroff overtakes the last writes, append the missing suffix from
the report only if it completes the expected digest. Mark other gaps.
Bound each read wait and check the monitor deadline even during a
flood. The host worker's own stderr and the report stay separate.

The host requires successful monitor exit, the marker, bounded frame,
digest, valid report, identical claim, builder and bundle. It never
mounts the guest filesystem. Remove both disks before retaining the
report. A guest kernel compromise could falsify its own result. Trust
the guest kernel, monitor and worker to attest the checks. This adds a
boundary for host data and processes, with CPU, memory and I/O still
shared at the machine level. Supervise the whole worker process group
and fence interrupted instances before reclaiming scratch.

Supply `--kvm DIR`, optionally followed by `--vm-memory-mib MIB`,
before `--connect` on `worker setup` or `worker setup-new` to select
disposable guests for both stages. Refresh preserves the directory and
the guest memory. Re-enroll to switch modes, kits or sizes.

#### Pinned files

A guest has no network, so the worker gets it what its commit pins and the
machine's source snapshot lacks. Before a full check it unpacks the bundle
into a bare repository in the job's scratch, beside main's objects, and
reads as text:

- the `url`, `sha256` and `file` of each entry in
  `recipes/src/source_pins.rs`;
- the `layer` and `deb` rows of `recipes/src/debian-root.lock`;
- the crates.io packages of each `Cargo.lock`, except of a lock whose
  SHA-256 a complete vendored set of the snapshot names.

It runs nothing of the commit and checks nothing out. A file counts as held
only if the snapshot has it under that name with that SHA-256. Any other is
taken from the worker's store, `SCRATCH/pinned`, where it lies under its
SHA-256 and is hashed again at each use, or else downloaded with the `curl`
on the worker's PATH, over HTTPS only: a source from the mirror by digest
and then its own URL, a crate from static.crates.io. For the Debian layer
on Docker Hub it first asks for the token the registry gives anyone. Only
bytes with the pinned SHA-256 enter the store. A download no check has used
for 30 days goes, by a job that finds no other slot using the store.

The files travel on the job's disk, so a new pin leaves the system image as
it is. The adapter copies them over the guest's private `/sources` before
the job starts, and the job finds the crates in `$HOME/.td/crates`, where
td-feed looks before any registry.

td's [crate policy](../DEVELOPMENT.md#crate-manifests-and-locks) requires
local crates. The worker can also prepare a commit that pins a crates.io
program with a lock at `recipes/locks/NAME/Cargo.lock` before the guest
checks that policy.
When the snapshot's set is of another lock, the worker
lays out the whole of `crate-vendor/NAME` as td-feed leaves it: the crates,
the package's archive, its lock and the mark that it is complete. The
adapter puts it in place of the old set, and the kit's td-feed, which has
no registry to ask, finds nothing to do. A set that would lack a file is
not laid out, and a line in the output says so.

The files are inputs of the commit's builds. The guest's own kernel,
programs and Rust toolchain are still the kit's: a branch that moves the
Rust release builds its recipes with the new one, and its Cargo tests run
with the kit's until the kit is refreshed.

What cannot be read or had does not end the check. It is a line in the
live log and near the end of the report's output, naming the file, its
SHA-256, the URL and the reason, and the check that needs the file fails.
A mirror that does not answer is not asked again in that check, and once
five other downloads got no answer, the rest is not tried. A download may take
30 minutes and a file 4 GiB. If the forge ends the job meanwhile, the
worker stops the download as it would the guest.

#### The landed disk

A full check starts from the outputs of the recipe builds of an earlier one
whose tree main has or had. They lie on a disk of their own, a sparse
64 GiB Btrfs image that the guest mounts where the evaluator keeps its
shared cache, `$HOME/.td/build-daemon/ladder-shared-v1`. It needs a monitor
with `--data-disk-rw`; with an older one, and in a result check, which
builds nothing, there is no such disk.

After a pass the worker keeps the disk in `SCRATCH/landed/TREE`, under the
tree that was checked, with the time at which its line of disks began with
an empty one. Before a full check it asks Git for the trees of the job's
main and its first parents, 64 commits in all. The disk of the nearest one
is what the job gets a reflink copy of. Kept disks of trees further back go,
but not the newest main's, which has such a tree again after a revert. The
others wait for main to have their trees, at most four, and the
oldest goes first. A disk whose tree is on the job's main or on the newest
main the worker's mirror knows is none of them. A check that starts adds
none either: only one more that waits takes a place. Without a disk that
fits the job starts from an empty one. The rules that keep a disk correct:

- A disk is kept only from a full check that passed. A failed, stopped or
  result check keeps nothing, so nothing starts from what a check that did
  not pass left behind.
- The worker reads the guest's report only as the answer to its own job:
  another job line, builder or bundle in it makes it no report, and no kept
  disk is stored, replaced or dropped for it. The disk's name is the tree
  of the job, never a word of the guest.
- A job writes only to its own copy.
- The worker keeps a disk only if the guest said, in the sector of its
  completion mark, that it unmounted it whole, and td-vmm then ended without
  an error. A guest that panicked, was killed or ran out of time leaves no
  such mark or no such end. The worker syncs the image, as the guest did not
  wait for the host's disk, then renames it into the store with one rename.
  What an interruption leaves lies in the job's directory and goes with it.
- A kept disk of another size or without its age, and one the guest cannot
  mount or clear of verdicts, is dropped and never repaired. In the second
  case the check builds on the system disk, from nothing, and its verdict
  stands.
- An output that came out wrong would be found again by every later check.
  A line of disks therefore ends seven days after its empty one, and the
  next check starts from nothing.
- The host never mounts such a disk. It reads the size of the file.

A disk carries outputs, never verdicts. Before a job and after it, PID 1
removes from the disk all but `build-cache`, `seed-db`, `seed-store`,
`gc-roots` and `td-shell-cache`, which only the rust-toolchain check of an
older branch fills, and so every verdict memo; forge mode reads none in
any case (`CHECKS.md`, "Forge mode"). After it the adapter's PID 1 also
runs the trusted builder's `store-gc-unused` with the outputs that the
last build of each target recorded in `gc-roots` (`BUILD-CACHE.md`, "Reclaiming the
shared build cache"), so an output that a newer one replaced goes. A disk
that takes more than 32 GiB on the host is not kept. Whatever goes wrong
with keeping one is a line in the worker's log, never the check's verdict.

#### Reused passes

`SCRATCH/passes/list` holds the answers of this machine's full checks
(`WARM-CHECKS.md`, "Reused passes"). Its first line is `td-forge passes 1`
and the SHA-256 of the machine: the guest image's key and the identities of
the kit's kernel and monitor. Then follow `pass KEY COMMIT` and `fail KEY`,
the oldest first, at most 16384. A list of another machine or form lends
nothing and is replaced by the next check's.

For a check whose claim says attempt 1 the worker writes the passes to
`passes` on the job's disk, also for [a second run](#a-second-run) of what it
ran first. It writes an empty list for any other attempt and none for a
result check. The adapter puts the list into the fresh checkout after
Git, where `ready` reads it (`CHECKS.md`, "Reused passes"). After the run it
reads the answers there, at most 1 MiB (15,000 steps), and appends them to its reply
behind the report's digest. The worker takes them in under the store's lock
only when the report is the answer to its job and the check had a verdict
("Room on the disk"). It writes the new list beside the old one and
renames it. A pass keeps the commit that earned it first. A `fail` takes the
place of a pass and stays. What cannot be read, lent or kept is a line in the
worker's log and costs only time.

The report page counts the steps that were reused, and names the commit for
those among the slowest checks. The output has a line for each.

#### The clean check

What it is for and when one is due says `WARM-CHECKS.md`, "The clean
check". Only a connected daemon with guests, a mirror of main and check
tools of its own runs one. A slot counts the heartbeats at which no slot
has a marker, and one with a marker starts the count again. At 600 it looks
whether `SCRATCH/clean` is absent, old enough or not yet told, and takes
the lock `clean.lock`, so that one slot runs it. It fetches main and makes
itself a claim: topic `refs/heads/main`, which no submission can have, the
tip as the result, its first parent as the base, attempt 2. The rest is a
full check, but for three things. The adapter adds `--all` to `ready`, the
third disk begins empty, and the job's directory is named `forge-clean-…`
and has no note beside the slot markers, as it is no job of the forge. A
later clean check removes one that was left, by its directory lock.

Meanwhile the slot answers the heartbeats. An offer to it, a marker of
another slot, a disabled worker and a lost connection each stop the guest as
a canceled job does, and an offered job begins when it has ended.

`SCRATCH/clean-passed` holds the time of the last one that passed, or of the
first look. Once that is 14 days old and one is due, the idle slots leave
their connections, at most a minute later, and the first to take
`clean.lock` asks for no work. It fetches main. If it cannot, it logs that,
asks for work and tries again after six hours. Otherwise it sends the
finding `COMMIT run 0` twice a minute, waits until no slot marker exists,
at most five hours, fetches main again and runs the check without a
connection for work. When the forge does not answer this second time, it
checks the main it has. The commit it sends is main's until the check
starts, and then the one that is checked. A marker of the small slot no
longer stops it. As it starts it writes the finding `COMMIT none 0 off` to
`SCRATCH/clean`, which stands until the check has a verdict. While the note
says `off`, the worker lends an empty list of passes. A failed one keeps an
earlier `off`, one that passed ends it. One without a verdict is logged.

Only a disabled worker stops it, before or after it has started. The note
of before then returns, and the slot ends without asking for work. It returns
too where main cannot be read once the machine is free. After
any other end the slot looks at the enrollment and the free room again
before it asks.

`SCRATCH/clean` holds the time and `told` or `new`, then the finding:
`COMMIT pass|fail|none|run CONTRADICTED`, ` off` where no pass is lent, and
the names of the failed steps, a line each, at most 1024 bytes in all. The
slot sends `td-forge check 7` and LF over its transport, the 32 suite bytes,
the finding's length as a big-endian 16-bit number and the finding.
`serve-ready` keeps it in `builder-clean-NAME` beside the slot markers. The
pages show it until it is 14 days old, and `run` for 90 seconds. While that
word stands, the builder's full slots are left out of the choice for work
("Connected pool"). While the forge has not taken a finding, as one from
before this request will not, it stays `new` and is sent again when a slot
next asks for work.

#### What a machine reports

The devboxes page and the request `machines` show each machine that works
for the forge as it describes itself. A worker with an enrollment (`worker
serve`) and a reviewer that serves send one report a minute, each with its
own key and over a short connection of its own. The forge has no listener
for it and starts no connection to a machine. A machine that runs neither
reports with an agent's key: `td-forge machine report [--machine NAME]
[DIR]` prints the text, which the agent's request `machine-report PROJECT`
takes on its input. The caller repeats it.

A report is UTF-8 lines, each a word and its values, in any order but for
the sessions, which end it:

```text
machine NAME
host NAME
account NAME
system COMMIT
load AVERAGE CORES
memory FREE TOTAL
disk FREE TOTAL
reviews paused
build-folders SIZE BRANCH
sessions N
session NAME attached|detached|unavailable
```

`machine` is what `--machine` gave, `host` the kernel's host name, `account`
the one the program runs as, whose td-mux sessions follow, and `system` the
commit of the td system that runs. The load is the average of the last
minute, memory is in MiB and the disk, in GiB, the one that checks or reviews
are built on, or DIR's. `reviews paused` comes from a reviewer that
[needs a person](#when-the-reviewer-needs-you), and the page then says
**Needs you**. A `build-folders` line, of which at most ten come,
says how many MiB the Cargo `target` folders of a branch take in a clone that
the worker [clears](#room-on-the-disk). What the machine cannot tell is left
out: without a `sessions` line td-mux did not answer within ten seconds, or
not as expected.
Names are those that `ssh` and td-mux take, up to 64 letters, digits, `.`, `_`
and `-`, 32 for a session, and begin with a letter or digit.
A branch is up to 100 printable ASCII characters without a space.
Nothing of what a session shows is sent. A report has at most 16 KiB, which
holds the 256 sessions that td-mux allows. The forge refuses an empty one and
one with a line that is not whole, comes twice or has another value than its
word allows. It keeps the first ten `build-folders` lines and passes over a
word it does not know, so that a later program can say more.

A worker sends `td-forge state 1` and LF over its transport, the 32 suite
bytes, the length as a big-endian 16-bit number and the text. A reviewer
sends the text as the input of `machine-report PROJECT`. A forge from before
these requests refuses them. The program logs that once, goes on with its
work, and tries again each minute, so an updated forge gets the next one. A
program from before them sends none, and the page says so.

The forge answers a worker's report, and no other, with the pushes in
[the line](#the-line), whose next step is a check or the landing:

```text
COMMIT refs/heads/BRANCH
end
```

There is one such line for each, in the line's order, with the full commit
of the branch's last push. A push that is not approved, on hold, in conflict or
failed, or that a review sent back or none allows and the owner did not accept,
has no place in the line and is not named, nor is one whose last push is not
prepared yet. The answer has at
most 48 KiB, which a pipe holds and one environment variable may take. That
is room for about 500 pushes. More are left out from the end of the line, and
their worktrees only keep their build output. A builder's key gets it alone,
and learns no more than it does from the jobs it is given for these pushes.

The worker waits for the answer for at most a minute. It drops the whole of it
if it is longer, lacks the last line `end`, as when it was cut, or has a line
that is not a full lower-case commit ID and a branch that the forge would
accept. It uses the last answer for its [cleanup](#room-on-the-disk) alone and
keeps it in memory for three minutes, like the forge the report. A forge
from before the answer sends an empty one, which names no push, and a worker
from before it does not read it.

The forge keeps the last report of each key as a file beside the slot
markers, `machine-builder-NAME`, `machine-reviewer-NAME` or
`machine-agent-NAME`, replaced whole. The store has none of it. The time of
the file is the forge's, so a machine's clock does not matter. A file that a
crash tore counts as none until the next report. A key can replace only its
own. The forge shows that of an enrolled builder, of a reviewer that has
asked for work, and of an agent while its grant is in force.

A machine is **online** while its last report is at most three minutes old,
or while the forge sees its builder's connection or gave its reviewer work.
Else it is away, with the time the forge last heard of it, and the page says
that the figures are from the last report.

**Its name** is the one that `--machine` gave, or else the
[label](OPERATOR.md#build-a-td-forge-disk) that the owner gave the key, if it is
such a name and the only one for that role. Every td server has the host name
`td-server`, so that names no machine and is only shown. A machine without
a name gets a row of its own that says how to give it one, and no link. Two
keys share a row only if both programs were started with the same name, or if
neither was and the owner gave both keys the same label. A `--machine` name is
what a key claims, so a row says which key reports what, and keeps the figures
and sessions of each apart: a key that takes the name of another's machine
changes nothing of what that one says.

The page gives each session of a named machine the command `ssh -t NAME td-mux
attach SESSION` and a link `td-mux://NAME/SESSION`. td's browser opens such a
link once the person allows it (`td-compositor/DESIGN.md`, "Opening a session
from a link"). In another browser the command is the way, and the page says so.
Where a `--machine` name and a label give two rows one name, each says which of
them it has.

`machines` prints, for each row, `machine NAME --machine|label`, then for
each of its keys `key builder|reviewer|agent NAME online|away LAST-SEEN
RUNNING`, for a builder without [room](#room-on-the-disk) `no-room FREE NEEDED`
in GiB, for a reviewer that [needs a person](#when-the-reviewer-needs-you)
`needs-you`, `report TIME HOST ACCOUNT SYSTEM LOAD CORES MEMORY-FREE MEMORY
DISK-FREE DISK`, `build-folders MIB BRANCH` for each of the largest, and a
`session NAME STATE` for each session. RUNNING is the
number of checks or reviews the forge has given it.

#### Room on the disk

A check that fills the machine's disk could not tell a broken branch from a
full machine. So a managed worker with guests takes no job with less than
32 GiB free on the scratch's file system, as `stat -f` states it. It looks
before each connection and about once a minute while idle. First it removes
what it can make again, one thing at a time and only until 32 GiB are free:
system images that the enrollment's guests do not start from, then the
downloaded files unused for 30 days, which also go after each job, then the
kept disks that wait for main, the oldest first, then the landed one. If the
worker's objects are no mirror of main, no kept disk counts as landed.
Something that cannot be removed is logged and the next kind is tried. A
machine that cannot tell its free space takes no job either; only its log
says so.

A worker can also clear the build output that branches leave on its machine.
The file `worktrees` in its private directory names the clones, one absolute
path on each line. In each the worker runs `td-builder worktree-gc
--landed-caches`, whose rules alone say what goes (`../BUILD-CACHE.md`, "Build
output of idle worktrees"): what a build makes again by itself, an hour after
the last use of a worktree whose work landed and three days after that of any
other, or one day while the disk has less than 40 GiB free, never code or a
branch. Its log names the folders that went, with their branch and size. The
td-builder is the one of the profile, or the last that the worker built from
main ([the check tool](#the-check-tool)); until it has built one, only its log
says that nothing was cleared. Without the file nothing runs. It is no part of
the profile, so a worker from before it goes on unchanged, and it is read at
each pass, so a change needs no restart.

While the disk is short of those 40 GiB, td-builder may also clear worktrees
used within a day whose push only waits for its check. Which those are it
learns from the worker, which sets `TD_WAITING_PUSHES` for this command alone to
the pushes that the forge [last named](#what-a-machine-reports), if it did so in
the last three minutes. They are only a hint, and td-builder compares each with
the worktree itself. The first pass after the worker started may come before
the first answer and then does without.

A pass runs when the worker starts and once an hour, beside the slots: no
check waits for it. A slot without room runs one before it removes the above, as
none of what goes helps a later check, and then looks again; while it stays
short it does so every five minutes. Passes of one worker never overlap: a
slot that finds one running waits for that, and td-builder refuses to run
beside another cleanup of the same clone. A pass that has not ended in a clone
after 30 minutes is stopped, so that Git or a disk that hangs cannot hold a
slot for good. Disabling the worker stops it too. What was half removed goes
in a later one.

A pass that went through no clone as it should, as while another cleanup runs
there, does not count: the next comes after five minutes, not an hour. One
that went through at least one counts, and a clone that failed waits for the
next. Where there is no td-builder yet, the worker looks each minute, so the
first pass follows the check that builds one.

If that is not enough, the slot sends the forge `td-forge check 6` and LF
over its transport, the 32 suite bytes, and the free and needed GiB as two
big-endian 16-bit numbers, then closes and looks again after 30 seconds.
`serve-ready` keeps the numbers in the file `builder-full-NAME` beside the
slot markers. The queue, the builders and the devboxes page show them,
"td-devbox2 takes no checks: 9 GB free, 32 needed.", until they are 90 seconds
old, and so do the requests `builders` and `machines`. A branch whose full check
waits for a builder says it with [its reason](#the-order-of-checks), of the
first such builder by name. A forge from before this request refuses it, which
the worker logs; it waits all the same.

td-builder ends with a line `build-folders MIB BRANCH` for each worktree that
keeps such folders, landed or not. The worker keeps the ten largest over all
clones, a name of more than 100 characters cut, and sends them with [the
machine's report](#what-a-machine-reports) until the next pass. Of a clone
where that fails, those sent before stay. An older td-builder prints no such
line and an older forge passes over them. So who may read `machines` also
learns the names of branches that were never pushed.

A check that ends with less than 2 GiB free, in an error or as a `fail`,
has no verdict. The worker breaks the assignment's transport, the forge
takes the job for lost and gives it out again, and the slot reconciles
("Desktop worker"). A pass stands.

[The small slot](#the-small-slot) needs 8 GiB free, as its checks build
nothing. It removes nothing, which is left to the others, tells the forge
nothing of the room, and neither starts from a kept disk nor keeps one.

### Guest size

Each guest gets every CPU the worker may run on, as Rust's
`available_parallelism` reads its affinity mask and cgroup CPU quota,
up to the monitor's limit. There is no CPU setting. KVM vCPUs are host
threads, so the host scheduler shares the CPUs when slots run at once:
one busy slot uses the whole machine and two split it. The guest's
`ready` sizes its cargo lanes and compiler jobs from the CPUs and memory
it sees, at 2 GiB per compiler job, so memory rather than vCPUs bounds
a guest's concurrent compilation, including when two guests contend.

Memory cannot be shared that way, so each slot gets a fixed share. The
host keeps a quarter of its memory, at least 4 GiB, and the configured
slots divide the rest in whole GiB. Host memory is MemTotal, lowered to
any finite cgroup v2 `memory.max` above the worker. A host that cannot
give every slot 8 GiB, the size full checks qualified in, is refused.
`--vm-memory-mib MIB` after the kit replaces the share. It must be at
least 8192, within the monitor's limit, and leave the host 2 GiB beside
every slot's guest. Setup, refresh and an enable that supplies a
profile store the resolved size in the saved profile, so every job of
one enrollment boots the same memory. A profile saved without one gets
the default share when it is enabled and whenever its worker starts.
A standalone `work-ready` or `ready-runner` without the option takes
the share of a single slot. `worker status` prints the size. Settings'
response leaves it out.

A managed worker starts [the small slot](#the-small-slot) if one more guest
of 8 GiB fits on the host beside every slot's guest of the profile's size,
with 2 GiB left. The default share leaves that on a host of 40 GiB or more;
on a smaller one a lower `--vm-memory-mib` makes the room. The worker reads
the profile and the host's memory each time it starts, so a host that grew
needs no more than a restart. Without the room its log says so. A profile
with 16 slots, or without guests, has no small slot.

The worker reads the limits from the kit's own monitor with
`td-vmm --limits`, currently 64 vCPUs and 64 GiB, and assumes 8 vCPUs
and 16 GiB for a monitor that predates the query. Worker stderr records
each job's `cpus` and `memory_mib` beside its timings.

The size is a resource, not part of what a check means. Neither the
report nor its evidence records it. The suite covers the sizing rule
and the 8 GiB floor, not one builder's result, so
one suite's pool can mix builders of different sizes and a changed
override needs no new suite.

### Desktop worker

Run a single foreground `td-forge worker serve` per builder account.
The td desktop checks once at boot as the primary user and restarts
on failure. A td [devbox](DEVBOXES.md#check-worker-and-reviewer) runs the
same unit. A missing enrollment or a completed drain exits successfully.
An idle disabled worker has no process or polling timer. Other Linux
supervisors can start the same command at boot and on enable.
Enrollment is local and opt-in, independent
of server-side authorization, priority and capacity. Keep the validated
profile in a private `$HOME/.td-forge-worker/configured` file with one
literal command argument per line. Enabling validates the saved profile
and atomically publishes a copy as `enabled`. Disable removes just the
active copy. The supervisor only reads that active copy. Only the
trusted account configures tools or transport. Never accept these
from the scheduler.

When td-svc's activation socket is present, the installed
`/bin/td-forge` requests `td-svc activate forge-worker` under the
exclusive enrollment lock before publishing `enabled`. A refused
activation leaves the worker disabled, as on a td server that is no
devbox. Acknowledgment means the
supervisor accepted a wake, not that the worker connected. The
worker takes the same lock before inspecting the active file. A wake
during the previous invocation schedules another check on clean exit.
Portable builds and test binaries never wake an installed worker.

`worker setup` prepares a disabled profile under the enrollment lock.
Settings uses `worker setup-new` for initial enrollment. It takes the
same arguments and refuses an existing saved profile under the same
lock before preparing any inputs. A stale form cannot replace a profile.
A second directory lock distinguishes `preparing` from `draining`.
Use a clean, explicitly trusted, idle td checkout. Build the host tools
offline with its lock, warm the desktop and forge server inputs with
the recipe evaluator, then run the trusted builder's `gate-crates
warm-native` to prepare and verify the locked td-net and td-crypto
archives for native preflights. The td-https recipe uses a separate
vendor directory. Before warming and before copying, require real
directories and regular files in existing native vendor sets.
Copy the source archives and vendor cache
into a fresh private destination beside a new bare main clone.
Keep the installed sysroot stable. No other checkout or previous verdict
enters a job. A setup failure leaves any previous configuration selected.
Keep the separate manual enrollment form for other suites, offline farms
and optional build snapshots.

`worker settings` prints the diagnostics response below. While disabled
it holds a shared enrollment lock for the snapshot. Only for a drained
setup profile with its single input tree and no external build cache
append `refresh TOKEN SUITE` and LF. TOKEN is the lowercase SHA-256 of
the complete saved profile. No transport arguments leave the worker.
The total output still fits the diagnostics bound.

`worker refresh TOKEN SUITE CHECKOUT MAIN_URL DEST` requires the same
setup layout and matching digest under the exclusive enrollment lock.
Refuse an enabled, running or preparing worker and any remaining slot
marker before preparing inputs. Keep the local slots, kit, guest
memory and literal transport from the saved profile. Run setup with
the supplied suite, checkout and main source into a previously absent
destination outside
the old cache. Keep both the checkout and destination separate from the
old cache even after resolving aliases. Check the checkout's Cargo
target, warm cache and vendor directories and the user's source cache
against the saved input paths before preparation. Replace the saved profile only
after successful preparation. A late directory sync error can leave an
already renamed profile visible. Read back status before retrying.
Never delete the old inputs, reports or scratch, or enable a worker.

Hold an exclusive directory lock across all active slots. Offer one
outbound ready daemon per configured slot (1–16), including on battery.
The small slot is one more, with the number after theirs. Its marker, guest
note and recovery are like theirs, but the diagnostics below count only the
configured slots.
Disabling removes the active copy. Exit idle sessions at the next heartbeat
and finish assignments already in flight. Require transport timeouts
for stalled connections. Wait for the lock to clear before re-enrolling.

Persist a slot marker on a nonempty offer, initially `unknown`, then
the exact job ID before executing it. Clear it only after a matching
receipt, recorded or discarded ("Connected pool"), and
successful transport exit. If the first marker write fails, attempt
to withdraw enrollment. A fatal error stops that slot until disable
or service restart, even when storage refuses all writes. Retry only
the ready protocol's transient idle failures within a session.

A slot whose marker names a job, on restart or after its assignment's
transport breaks, asks the forge where the job stands before taking
work. A slot reconciles at most two broken assignments in a row; a
third, or any local fault after an assignment, stops the slot until
disable or service restart, so a broken worker cannot lose job after
job. Over the slot's transport it sends ASCII `td-forge check 5` and
LF, the 32 suite bytes and the 32 raw job bytes; only `serve-ready`
accepts the request. The forge recovers lost jobs ("Lost jobs"), then
answers `running`, `ended` or `unknown` and LF, and closes: `ended` when
the job can no longer record a verdict (its attempt ended, or its
submission did), `unknown` when the job is not this builder's. On
`ended` the slot reclaims any guest the job left, removes the marker,
records `settled` and takes new work. On `running`, an endpoint still
holds the job: ask again every 15 seconds while enabled. On `unknown`
the slot reclaims any guest, keeps the marker and stops as
interrupted. A transport failure is asked again
like `running`. The forge settles every job whose endpoint is gone,
so an answer of `ended` is final and clearing on it reuses no evidence
and skips no verdict.

A ready daemon asks the same, every 60 seconds, about the job it checks,
in a guest or in a sandbox. On `ended` it kills that and the slot goes on
as above. Any other answer changes nothing, and neither does a request
that fails or is unanswered after 60 seconds: only the assignment's own
stream tells a lost connection. If that stream has broken by then, the
`ended` counts as a broken assignment. The daemon stops asking when the
check exits, so a finished report always goes to the endpoint and gets its
receipt. The time before the check starts is not cut short: what is built
then serves the next job on that main as well, and the first answer comes
right after.

A marker still reading `unknown` (an offer whose header never arrived)
names no job to ask about. On restart such a slot stays stopped until
the operator drains, reconciles with the forge and acknowledges the
matching slot and job locally. Other slots stay available. A
disconnect before an offer reaches the worker can still leave an
outstanding attempt on the forge, which recovery then cancels. The job
log remains authoritative.

For a disabled worker with interrupted assignments, `worker settings`
appends `reconcile TOKEN` and LF to the diagnostics response instead
of refresh metadata. TOKEN is a SHA-256 fingerprint of all present
markers in slot order. Include the slot, ID length and bytes, device,
inode and change time, so a replacement with the same `unknown` value
also invalidates an old selection. This is a local freshness check.
The operator remains responsible for checking actual forge history.

`worker acknowledge SLOT JOB [TOKEN]` takes the exclusive enrollment
lock, requires no enabled profile and compares the complete ID or
literal `unknown`. If a token is supplied it must still describe the
whole set. Settings always supplies it. Remove only that slot's marker
and sync the directory. Preserve other slots, saved enrollment and
reports. No command here changes a forge job or requests activation.

### Recover interrupted guests

For managed KVM slots, persist a private `guest-N` note after the
assignment marker and before receiving the bundle. Bind the exact
scratch basename, containing the job ID, and the inode of the attempt
and of the saved profile's private scratch root. The note also has their
device numbers, which recovery does not compare. Keep both
the profile and scratch path stable, on local filesystems with advisory
locking. An interruption before the note can leave an empty directory.
During normal completion remove the attempt and note before reporting.

While holding the enrollment lock on restart, a slot marked `unknown`
reclaims its recorded attempt without a forge connection; a slot
marking a job reclaims it once the forge answers `ended` or
`unknown`. Every trusted
host child using the directory keeps a shared lock on it through
standard input until exit. No guest sees that descriptor. Require
an exclusive lock before recovery. Retry a busy lock while enabled.
Recheck the root and attempt identities under that lock. Compare
inodes and the basename, not the device numbers: btrfs has a new one
after a mount, so a reboot during a check must not look like a
replacement. Sync the
scratch parent before retiring the note, including after normal exit.
A disabled worker's acknowledgment tries once before removing the
assignment. A changed identity, malformed note or cleanup error
requires local investigation. Keep other slots running independently.
Never search for candidates by age or PID, clear an interruption as a
side effect of recovery, replay work or infer a verdict: only the
forge's `ended` clears a named job's marker. Standalone
runners and host sandbox interruptions still require manual fencing
and cleanup.

### Local worker diagnostics

`worker summary` reports the enrollment state, configured capacity and
assignment markers. `worker diagnostics` prints that same response with
one extra line. Use only complete, successful responses. The combined
ASCII output is under 2048 bytes, LF terminated, with decimal counts.

```text
health STATE AGE ACTIVE IDLE BLOCKED COMPLETED FAILED UPTIME ERROR ERROR_AGE
```

Each `worker serve` starts with empty in-memory counters. `AGE` measures
whole monotonic seconds since any slot last answered an idle heartbeat,
validated a job header or received a matching receipt. A dash means no
contact yet. The supervisor counts slots with an offer in progress as
active. Idle slots must have answered a heartbeat in the last 15 seconds.
Fatal and previously interrupted slots are blocked. `worker status` says
how many of them wait for a person, as opposed to asking the forge about
their job, and what to do; the log names each such slot. The process
stays up, so its supervisor starts no restart loop. Other slots can be
starting, reconnecting, stale or drained. All counts are local. The
forge owns admission and scheduling.

Choose `busy` if any slot has an offer, then `idle` if any slot is
fresh, then `stale` if an idle heartbeat aged out, then `connecting`
if a slot awaits initial contact, otherwise `offline`. A slow job can
be busy without a recent heartbeat. `COMPLETED` counts both verdicts
after a matching receipt, successful transport exit and marker removal.
`FAILED` counts the subset with a failing verdict. A discard receipt
counts in neither. `UPTIME` is the
number of whole monotonic seconds in this run. `ERROR` is the latest
issue in any slot, with age in seconds. Use `none -` for no issue.
See [the operator guide](OPERATOR.md#local-worker-diagnostics) for the
fixed categories.

While supervising, answer one bounded, read-only response per accepted
Unix stream at `health.sock` inside the private enrollment directory.
Send only the health line, followed by ` stopped N` before its LF when
N of the blocked slots wait for a person. `worker status` turns that into
its advice, and `worker diagnostics` leaves it out. Block on accept and
never wait on a client.
Hold the supervisor lock while binding and retiring the name. A killed
worker can leave an unconnected socket entry, never historical counters.
When the local endpoint fails validation or misses the 750 ms deadline,
report `unavailable` and keep assignments and enrollment visible. Outside
supervision use `offline` without a query. Neither case reports counters
from a previous run. Diagnostics failure leaves job handling independent.

### Shared ready reports

Use a uniform pool for a ready suite. Bind each authenticated
machine to a fixed `serve-ready REPO NAME IDENTITY SUITE` on
the forge. On the builder run:

```text
work-ready SUITE one|live|daemon BUILDER OBJECTS SOURCES TOOLCHAIN SCRATCH REPORTS [--build-cache DIR | --kvm DIR [--vm-memory-mib MIB]] --connect TRANSPORT [ARG ...]
```

All modes offer a live slot until assigned. Use `one` to exit
after a receipt, `live` to reconnect after success or `daemon`
to reconnect on idle disconnects as well. The same
priority, capacity, heartbeat and assignment rules apply. Only
the operator may pin an explicit retry by appending `TICKET JOB
running|fail|canceled` to the fixed server command for one
connection.
Reconcile the job log first. Only the designated connection can
run that retry. Honor its machine's capacity and drain state even
for a retry, but ignore idle slots and priority on that one
assignment. No worker chooses its own assignment.
Use a dedicated suite for this protocol. Manual or digest-only
passes have no report to transfer. Skip their record jobs and
require operator reconciliation.

In daemon mode require OBJECTS to be the objects directory of a
dedicated trusted bare main mirror with an origin and no alternates.
After receiving the job, before starting isolation, verify that
AGAINST is an ancestor of the mirror's main. Only if missing, fetch
the fixed main ref from origin without force, tags, submodules or
maintenance and repeat the check. Serialize these refreshes on the
mirror directory's lock, released with an unlock before its close.
Never import candidate data into this mirror.
The trusted host Git command keeps only HOME, PATH and SSH_AUTH_SOCK
from the service environment. Disable hooks and terminal prompting.
Use a fixed read-only origin and a dedicated service home. Manage
toolchain, source and build cache snapshots separately.

After an idle disconnect back off from one second to sixty and reset
on a heartbeat or receipt. Each connection asks for new work.
After an assignment starts, exit on failure with the job ID when
available. Never retry an outstanding assignment implicitly. A lost
receipt or a missing base can leave a running attempt. Require
operator inspection before restarting a failed worker.

Send `td-forge check 10` and LF with the raw suite digest. Upgrade
the server first, since older ones refuse that greeting. It also accepts
`td-forge check 9` from a worker without the `alone` marker,
`td-forge check 4` from a worker that knows no [second
run](#a-second-run), and the report-only version 3 greeting. Keep the
live protocol's challenge and assignment frames. Between claim
and bundle insert a big-endian u32 byte length and the retained
full report (length zero for full work). Before claiming a record
job, resolve that exact attempt by revision and context and verify
the retained report. Send only that prerequisite to the assigned
worker. Verify its digest and contents independently on the worker.
In response send optional [live log frames](#live-check-logs), then
a u32 length, the new report and EOF. Bound each
report to 256 KiB plus 3072 bytes plus the 4 MiB manifest. Upgrade the
server before the workers: it accepts both report versions. Verify the
exact claim, bundle hash, output framing, digest of
an uncut log, and the manifest's digest and the run its header names.
The authenticated worker attests execution and the complete log hash.

Publish the immutable report in the private object directory first.
Register it in `external_objects` and bind it to the job in the
completion transaction. Uncommitted files cannot supply evidence.
Return the normal receipt with the report's SHA-256, or the discard
receipt below when the job's attempt had already ended. Reject receipt
mismatches. On uncertain delivery inspect the logs before retrying.
`check-report REPO JOB` returns the verified original bytes only
for a registered job. Never interpret raw output on a terminal.
Protect backups like the private review service.

`checks`, which an agent asks for, prints one line for each queued branch
that the key's grant lets it write, and `checks PROJECT all` for every one:
`BRANCH REVISION:TIP STATE FULL JOB RECORD JOB PLACE BELOW`. STATE is the
[queue's](#integration-queue). FULL and RECORD are the latest attempts of
the full and the result check, `-` where there is none, each followed by
its job or `-`; for a branch of the open [group](#a-group) FULL is the
group's check. PLACE is `-` for a branch without a standing approval. An
approved one has its number in [the line](#the-line), `held`, `review` while
a review alone would put it there, or `out`. BELOW is the branch it
[sits on](#stacks) or `-`.
Lines of four spaces say more. Where a check of the branch is due and does
not run, one has [the reason](#the-order-of-checks), such as `Waiting for a
builder: 2 checks go first`, and names a builder that has no
[room](#room-on-the-disk). For an approved branch one starts `approved: `,
or `approved by the policy: `, and says what its landing waits for, as the
PR page does. One of a branch that is not approved names [the issue it waits
for](#waiting-for-an-issue). One that starts `not approved: ` says why
[the policy](#approval-by-the-policy) leaves the branch to the owner, and
which kept paths it touches.
While an installed update waits for the running checks, a line before the
header says so ([A restart for an update](#a-restart-for-an-update)).
`check-output` prints `VERDICT STAGE BRANCH REVISION:TIP
SHOWN LENGTH`, BRANCH being the last of a group, and then the SHOWN bytes the report retains of the LENGTH
the check wrote. After them comes the last output of each step that failed,
where the report has it, under a line that names the step. Printable ASCII,
tabs and line feeds are unchanged and every other byte is `\xNN`, so the
reply is safe on a terminal. It is still text that submitted code chose: a
reader treats it as data.

A job that is unknown, unfinished or without a report gets one refusal. An
agent has no request to start or retry a check, approve or land.

### What an agent may read

An agent reads the state of the whole project with the SSH key it pushes
with, so that it need not guess it or ask the owner. These requests name the
project and change nothing. One more, `machine-report PROJECT`, replaces what
the key last said of its own [machine](#what-a-machine-reports):

| Request | Says |
| --- | --- |
| `status PROJECT` | a summary: main and its policy, the update, and counts of the rest |
| `approvals PROJECT` | which pull requests are approved, for which push, and what each waits for |
| `builders PROJECT` | the builders, what each checks now, the last check of main from an empty disk, and the reviewers |
| `machines PROJECT` | the machines, as each [reports itself](#what-a-machine-reports), with its td-mux sessions and largest build folders |
| `checks PROJECT [all]` | the check states and jobs of the branches the key may write, or of all, and their [comments](#comments-on-a-pr) |
| `check-output PROJECT JOB` | what a finished check wrote |
| `families PROJECT` | whether reviews must be [by another model family](#reviews-by-another-model-family), and the family of each agent and reviewer |
| `landing-log PROJECT [AFTER]` | the landing record ("Local landing"), after a generation |
| `news PROJECT [since=MARK] WHAT...` | what is [new on these branches and issues](#news-of-an-agents-branches) |

A line that starts with `#` names the columns or says something to a person;
a program skips it. Columns are separated by one space and `-` is an empty
one. The last column of `approvals` is a sentence. A line of four spaces
belongs to the line before it. Times are UTC, as in `2026-12-26T21:10Z`.

`status` prints one line for each of these words:

- `main COMMIT`, and `main-moved by landing|set-main of BRANCH to COMMIT
  generation N at TIME`, where a landing by hand has no time;
- `check-policy VERSION SCOPE SUITE`;
- `landing on|off`, or `landing paused by NAME at TIME`. It is off while main
  has no valid [landing policy](#landing-policy);
- `mirror NAME STATE behind N since TIME`, one line for each
  [mirror](#mirror-destinations). STATE is that of `mirror-status`. N counts
  the landings, the owner's `set-main` included, that it has not confirmed;
  `32+` is 32 or more. TIME is when main took the first of them, `-` for a
  landing by hand. It is recorded progress: nobody asks the destination;
- `waits SERVICE room|busy since TIME tried TIME`, one line for each
  [service](#persistent-services) that the store does nothing for now, as
  `prepare-live` or `publish-live:NAME`, and for each result of a check that
  it has not taken yet, `check-result:JOB`;
- `update WORD COMMIT job N since TIME`, and `restarts-by TIME` while a
  restart waits. WORD is that of root's update service (`../td-update/ADMIN.md`,
  "Restart when idle"), or `runs` once the system it installed is the running
  one. `update none` is a machine that had no update, or one
  without that service; `update unknown` one whose file says nothing the
  forge knows;
- `runs COMMIT store N`: the commit of the running system, `unknown` for an
  image that names none, and the store's version;
- `branches open N approved N in-line N`, `checks running N waiting N`,
  `builders idle N busy N away N` and `reviewers online N away N reading N`.

`approvals` prints `BRANCH in-force|ended|asks CURRENT-PUSH APPROVED-PUSH BY AT
PLACE WAITS-FOR`. A [standing approval](#standing-approval) lasts through
pushes, so one is `in-force` though the two numbers differ. PLACE is as in
`checks`. BY is `policy` for [an approval by the
policy](#approval-by-the-policy). `ended` is a push that was approved
itself, and why that is over; of an approval given on an earlier push only
that it is not listed. `asks` is a branch that the policy leaves to the
owner, with the reason and the kept paths it touches in WAITS-FOR. A last
line says that a branch not listed as `in-force` has no approval in force.

`builders` prints `builder NAME idle|busy|away LAST-SEEN CAPACITY RUNNING`,
`check BUILDER STAGE SINCE JOB BRANCH[,BRANCH...]` for each check that a
builder took and did not end, `no-room BUILDER FREE NEEDED` for one that
takes none for want of disk space, `main-check BUILDER VERDICT COMMIT
CONTRADICTED on|off` for its [clean check](#the-clean-check), and `reviewer
NAME online|away LAST-ASKED BRANCH[,BRANCH...]`. A builder that prepares a
candidate for long can show as `away`.

Each request needs the access a push needs, checked when it arrives: an
enabled grant of the current epoch for this project. The branches of the
grant do not matter, as every agent may fetch every branch, except for
`reviews`, `review-request` and [`news`](#news-of-an-agents-branches), whose
branches it must cover. The keys of
reviewers, builders and readers reach none of these requests. None takes a
lock: the state of a builder is read from the times of its marks and not
from their locks, so that no landing, claim or push waits. None sends
anything while it holds a database snapshot, so a slow reader pins none.

What a stolen agent key therefore reads, besides every commit: who approved
what and when, the reasons the owner gave for [setting main](#set-main),
the names of the mirrors and how far each is,
the names and load of builders and reviewers, the names, host names,
accounts, td-mux session names, free memory and disk of the machines that
report themselves, which commit the forge runs and when it restarts, and
what every check wrote. No request shows a key, a fingerprint, an address,
what a session shows, an identifier that approves or cancels anything, a
path of the forge, or an update's log or error.

The output of a check is what the program of the branch printed, and that
program sees no secret to print. In a [disposable
guest](#disposable-td-guests) it can show the guest: the host name
`td-ready`, the account `builder`, paths below `/job`, the processor's model
and the memory's size, the guest's own system, main's commits, the branch's,
the pinned sources, and which steps passed before. The worker's SSH key,
settings, paths, name and network are not in the guest. On a worker without
`--kvm` it can also show the machine's host name, its kernel and mounts and
the programs under `/usr`, which is one more reason to use such a worker
only for trusted branches.

### Live check logs

Each ready worker forwards the merged sandbox output and, for a VM,
its console over the assigned SSH stream. Request incremental Cargo
and gate output with `TD_CHECK_FORGE_LIVE_LOG=1` in the ready child.
Send big-endian u32 lengths with the high bit set followed by 1–16384
opaque bytes. Limit each assignment to 128 MiB and 1,048,576 frames.
Queue up to 4 MiB per stream for one sender. A 2 MiB guest burst fits
with room for the surrounding log. The sender releases the queue before
writing to SSH. Mark dropped output
if the transport falls behind. Only the final ordinary frame supplies
evidence. Missing or malformed reports still require reconciliation.

Keep diagnostics outside the database and immutable object directory.
Use 320 private files under `REPO/check-logs`, each with a 40-byte
header, then the stream's first 8 MiB in place, then its most recent
40 MiB in a ring. A stream of up to 48 MiB is kept whole: a full
`ready` log is 15–21 MB. Past that the bytes between the head and the
tail are elided, and the log page names their range, says what the
forge keeps and marks the boundary in the output. Reserve another
16 KiB per ring to stage a frame outside the last published window.
Bind each to SHA-256 of a tag naming this layout, the store ID, epoch
and claimed job ID, followed by the big-endian u64 stream length; a
file of an earlier layout matches no job and ages out. A directory
lock protects replacement and page reads against concurrent
overwrites. An exclusive file lock marks an active writer. A closed
stream alone conveys no verdict. Ignore storage errors while
receiving evidence. Never include logs in logical backups.

Expire closed logs seven days after close, using the last file write
on an unclean exit. Enforce expiry on read. Reclaim files on admission
and periodically in `prepare-live`. Evict the oldest inactive stream
when full and skip capture if all slots are active. The slots hold a
week of logs at up to 45 jobs a day. A file takes only the bytes its
stream wrote, up to 48 MiB and 16 KiB, so the logs take at most
15 GiB and about 4 GiB at 30 full `ready` runs a day. A restore
changes the epoch and makes previous logs inaccessible.

### Persistent services

Run one foreground process per role. `prepare-live REPO IDENTITY
SUITE SECONDS` runs automatic queue preparation even when no builder
is connected. Preserve existing selections and unchanged blockers.
Connected workers still schedule by priority as slots arrive.
`publish-live REPO NAME SECONDS -- PROGRAM [ARG ...]` authorizes
all subsequent protected landings for one bound peer. Each pass
has the same transaction and recovery rules as publish-queue.
Only `prepare-live` lands automatically, and only under the owner's
[standing approval](#standing-approval). Stop the services before
restoring or replacing the store.

Run immediately and sleep 1 to 3600 seconds between passes.
After a transient connection error, a [store without room or
time](#a-store-without-room-or-time) or an unconfirmed
publication, back off and reread durable state. Double the delay
up to the larger of the configured interval and sixty seconds. Exit on
policy or binding mismatch, divergence, a refused rewrite,
an outstanding send or uncertain transaction. Supervise each
process group independently, bound transport time and log failures.
A restart uses the same durable queue without client-side cursors.

A service whose pass the store refused for room or time writes
`stalled-SERVICE` in the run directory, which the full store takes nothing
from: why, and since when. It rewrites the file at each pass so refused and
removes it at the next other one. `status` and the queue page name each
service whose file is at most ten minutes old: one that waits tries at least
each minute, so an older file is of a service that ended. A service with an
interval above ten minutes is therefore not named all the time it waits.

### A store without room or time

`src/repository/db.rs` has the one list of the store's answers that pass by
themselves: it has no room for a transaction, it is busy, or the
transaction's deadline passed. Each says that nothing was applied, so the
same request, with the same operation ID, is sent again. An answer that
leaves the outcome open is never one of them: it stays "unknown transaction
outcome". Before a request is sent again the connection is tried, since on
one that has ended the next answer would leave open what this one settles.
A read that the store is too busy for is sent again too, but not on a
snapshot that expired.

One connection asks again for 20 s in all, first after 50 ms and at most a
second apart. A full store grows for the first request it refuses; its
least step takes 9 s on a disk of 1 MB/s, and a checkpoint may come before
it. The last try can take 5 s more, and a gateway waits 30 s for a page.
A store whose connections are all in use closes the next one at once and
says so without reading; that is asked again too.

After that:

- a push names each branch as rejected: "the forge's store has no room now,
  the branch was not changed; push again later", or that it is busy. Of
  several branches in one push the first that waits in vain is the last that
  waits, and the others are refused for the same reason at once. So a full
  store holds a push 25 s at most for each branch it takes and for the one
  it does not. The sender reads nothing until then. A busy store can also
  hold the reads before it, which each ask for 20 s;
- a command says the same of itself, that nothing was changed by this, and
  its status is 75; or that only a part of it was done, if the store had
  taken a change of it before, and its status is 1. Of several branches
  those after the first that waited in vain are not tried, and the status
  is 1. A push says so on stderr, beside what it says of each branch;
- the result of a check is not given up, which took up to an hour: the
  endpoint that has the report records it every 12 s again for as long as
  the job can take one, and the worker waits for its receipt. `status` and
  the queue page name it as `check-result:JOB`, like a service that waits. A
  [restart for an update](#a-restart-for-an-update) waits for it as for a
  check that runs. If the forge restarts all the same it is lost, and the
  check runs again: a job ends with the endpoint that gave it out, and a
  worker has no message that hands in a result on another connection;
- a reviewer keeps a finished review and hands it in again, on the status
  75, every 10 s and for as long as `review-stands` does not say `ended`;
- a page or a form answers 507 for room and 503 for a busy store, and that
  this was not done, or only a part of it. All connections of one page share
  the 20 s, which begin with the page. A form at `/issue` with a text comes
  back with it, on a page that asks the store nothing. What was saved is
  never called lost because the page to show it could not be found, and what
  was refused for another reason says that one;
- a [service](#persistent-services) goes on with its next pass.

### Builder policy

On a protected repository, enroll a named machine with
`set-builder REPO NAME 0 PRIORITY CAPACITY`. Use the same name grammar
as mirrors. Higher numeric priority wins (0 to 65535). Capacity counts
concurrent slots (0 to 16). Zero drains a builder. Keep up to 64 stable
names per repository, including drained machines. Enrollment records a
scheduling preference. The operator still binds the machine identity
to a trusted transport separately.

`builders REPO` lists NAME VERSION PRIORITY CAPACITY ACTOR in name order.
Pass that exact version in place of zero to adjust the limits. Each
successful edit increments the version and appends one change atomically.
`builder-log REPO NAME [AFTER]` prints up to 64 VERSION PRIORITY CAPACITY
ACTOR rows after the supplied version. The CLI actor is `operator`.
Check both views after a lost response before retrying an edit. All
writers use one stable private repository directory on a local Linux
filesystem supporting advisory file locks.

### Connected pool

Every check goes to an enrolled builder that is connected. Use a fixed
`serve-builder REPO NAME IDENTITY SUITE` command at the
authenticated endpoint on the forge. The transport supplies no policy
arguments. Only enroll builders trusted to see this repository's private
submissions and attest checks for the configured suite. A contributor or
an untrusted checkout cannot hold this authority. The builder cannot retry
or choose a job, approve, publish or change policy.

One `work-checks SUITE live -- RUNNER [ARG ...] --connect TRANSPORT [ARG ...]`
process offers one slot until stopped, without accepting inbound
connections. It sends ASCII `td-forge check 2` and LF followed by the 32
raw suite bytes, and the endpoint requires that suite before it prepares
anything. Each answer starts with `td-forge check 1`, LF and a big-endian
u16 job line length. A zero length requests a single ASCII `+` in reply,
keeping the stream open. Poll at one second intervals when idle. Challenge
again after preparing a bundle, before claiming anything. Any other length
is that of a job:

1. The endpoint sends a big-endian u64 bundle size, the exact job line
   including LF (at most 2048 bytes) and the bundle (pack limit plus at most
   512 bytes). The worker checks framing, job ID and suite before it starts
   the runner under the [check transport](#check-transport).
2. The worker sends the runner's validated result line and closes the
   request. The endpoint requires EOF before recording.
3. The endpoint echoes the recorded result. When the job's attempt has
   already ended (an override, a retry, or the end of its submission), it
   keeps no verdict and answers `JOB void EVIDENCE`, a line of the same
   length naming the report's digest. The worker requires a matching
   receipt, EOF and a successful transport exit before it prints the result
   locally. A matching discard prints nothing and clears the slot like a
   recorded result.

Reconnect immediately on success. Stop on errors and use a supervisor for
restart, deadlines and process group cleanup. The reserved word `--connect`
ends the runner arguments. The transport inherits the local service
environment and directory. Use it to connect to the fixed endpoint, for
example over SSH. No checkout, runner or transport is selected by the
submitted branch. The client needs no forge storage or database role.

Each local endpoint reserves one of 16 slots per name on a single
Linux forge host. Serialize enrollment, selection and dispatch on
the trusted private repository directory with advisory file locks.
Keep stable empty files `builder-ORDINAL-INDEX` there. Never replace
or remove them while endpoints run. An exclusive lock indicates a
waiting slot, a shared lock indicates a busy one. During local queue
and bundle preparation the endpoint also holds an exclusive lock on
the corresponding empty `.preparing` file. Refresh the timestamp and
drop that lock before waiting for the peer. Ignore idle slots outside
local preparation whose last heartbeat is older than 15 seconds.
Endpoint exit releases both locks. Only the endpoint advances its
timestamp. Bound local work with the service supervisor. No timer
expires a check. Stop endpoints before repository restore.

Among builders with fresh idle slots and room below their busy limit,
prefer higher priority, then least recent assignment, then name.
Leave out one that has a [clean check](#the-clean-check) to itself, but for
its small slot and a retry. Offer to the first waiting slot on that machine.
Prepare and transfer outside the directory lock. Recheck the winner under
lock at claim. Advance its turn and record its name and policy version in
the claim transaction. Hold the busy slot through completion. Limit changes
leave active work alone. `builder-status REPO` shows NAME IDLE BUSY, including
idle connections above the limit. Counts reflect live sessions.
`job-builder REPO JOB` shows NAME VERSION TURN for a pool assignment, or
nothing for a job that is unknown or that an older forge gave to no builder.

#### The small slot

A full check takes a builder's slot for an hour or more. So that a check of
seconds never waits for it, a ready worker offers one slot more where its
machine has the memory ("Guest size"). It sends `td-forge check 8` and LF
instead of `td-forge check 10`. The rest is the same. It is given
only:

- result checks;
- the full check of a push that changes documents only, of which `ready`
  checks no more than the records and the documents' own limits. Those are
  documents at the root, in `applications/`, `unsafe/` and the crates but
  td-profiler, as `repository/integrate/documents.rs` says. A test of
  td-builder's holds them to what `affected-checks` selects.

The forge looks at a push's paths when its check is due and remembers the
answer while the connection lasts. A push whose paths it cannot read is left
to a full slot. The small slot neither prepares candidates nor puts
together [a group](#a-group), and leaves a documents-only branch of
[the line](#the-line) alone while a check or landing of the line is under
way, as a full slot does.

Its endpoint takes the last of the name's 16 slots and holds a lock on that
slot's empty `.small` file as well. It counts as neither idle nor busy: the
builder's limit, `builder-status` and the choice among builders leave it
out. It takes work while its builder's limit is above zero. A second one of
the same name is refused. Its jobs are assigned, recovered and shown like
all others.

A forge from before this request refuses it. The worker then tries again
after ever longer pauses, up to 15 minutes, and its other slots go on.

### Approval

`candidate-status REPO TICKET` reads one snapshot and prints
`STATE ATTEMPT EVIDENCE APPROVED_ATTEMPT APPROVED_EVIDENCE`.
Use 0 for an absent attempt and `-` for absent evidence. A current
candidate starts with its check state (`unchecked`, `running`, `fail`,
`pass`, or `again` with no evidence after a failure that gets a [second
run](#a-second-run)). Only `approved` binds an explicit operator approval, to
the current pass or, as attempt 0, to the ticket's check override.
`overridden` marks an unapproved ticket under a
[check override](#check-override), and `canceled` a check attempt the
override ended. `stacked` means that it goes on another PR's candidate and
cannot be decided before that has landed ("Stacks"). `stale` means the candidate or its approval has been
displaced. The last two fields preserve the historical approval.

After inspecting the diff, commit series and evidence, the trusted
local integrator may run `approve REPO TICKET RESULT ATTEMPT EVIDENCE`.
Require the exact candidate ID, latest passing attempt and evidence.
Check the active submission, preparation, pending decision number,
main tip, policy and epoch in the same transaction as the approval.
Approve each ticket only once. A retry displaces the pass immediately.
Defer or request changes to withdraw approval. Returning to pending
requires another preparation and fresh approval. Inspect status after
a lost reply. Approval alone changes no refs and has no network or
worker interface. Restrict the operator role to the human integrator.
An automatic landing records its approval in the landing's transaction,
under these same guards ("Standing approval").

For split policy append `RECORD_ATTEMPT RECORD_EVIDENCE` to
`approve`. Omission or mismatch rejects approval. `candidate-status`
appends the result check state, its latest attempt and evidence, then
the attempt and evidence pinned at approval. For a current, unapproved
ticket, the leading state follows the reusable check until it passes.
Then an unchecked or running result check gives `await-record`, a
failed one gives `fail` and a passing one gives `pass`. A retry of
either check invalidates an approval. Recheck both when landing.

### Check override

The owner may waive the check requirement for one candidate: history
that already passed elsewhere, or a deliberate exception. Run
`override-checks REPO TICKET RESULT REASON...`. The words of REASON
join with single spaces into one nonblank line of at most 200 bytes
without control or bidirectional formatting characters. The CLI records
the actor `operator`; the review site records its fixed actor.

The override binds the ticket. Its transaction requires the same
candidate guards as approval (epoch, result, active submission,
preparation, pending decision number, main tip and policy) and no
approval or earlier override. It ends every running latest attempt of
the ticket's check keys as `canceled`, without evidence, and records
the reason, actor and time. A new push, preparation or main move makes
the ticket stale, so a later candidate needs its own override.

The override replaces only the passing checks. `approve REPO TICKET
RESULT 0 -` approves an overridden ticket, with attempt 0 and zero
evidence and no record attempt under split policy. Landing requires
that approval, the override and every other landing guard. An
override approves nothing and moves no ref: `land` advances main
through the prepared candidate.

An override waives missing checks, never a pass: when the ticket's
current checks pass (both under split policy) it is refused with
"checks already pass; approve normally", and the review offers the
ordinary approval.

Every endpoint holding a job for a worker (`serve-builder` or
`serve-ready`) reads the job's state every 12
seconds while it waits for the report, each time over a short-lived
database connection. A connection held for the hours a job runs would
pin one of the store's 16 connections, starving pushes, review and
preparation; the cost of polling instead is one connection setup and
schema parse per poll and job, and up to 12 seconds before an ended
job's slot frees. When the job's attempt is no longer running (an
override or a branch change canceled it, or a retry superseded it),
the endpoint unlocks its builder slot, so the pool sees the slot
neither busy nor waiting and may assign the builder's next slot, and
stops reading the state. It exits instead, which frees the slot too,
if the unlock fails. A read failure is logged once per outage and
retried; a changed store identity or epoch ends the watch. The endpoint
keeps the worker's stream. A worker whose guest still runs asks about
its job and stops the guest ("Desktop worker"). Any other worker runs on
until it reports: the endpoint takes the report, records nothing, and
answers with the discard receipt ("Connected pool"). Either way
the worker clears its slot and takes new work. The same watch enforces the
deadline of "Lost jobs": past it the endpoint cancels its job as lost and
exits.

### Landing by name

`approve`, `land` and `land-when-ready` take NAME[:TIP] in place of the
ticket and all that follows it, and `override-checks` takes
NAME[:TIP] REASON... . They then decide on the current candidate of that
branch and print its name, what was done and the first 12 digits of the
push, or say why not, also where the branch has no candidate yet. NAME may
omit `refs/heads/`; a first word of 64 hexadecimal digits is a ticket. TIP
is at least 7 digits of the push it means, and any other newest push
refuses. So few digits guard against a push that nobody noticed, not
against one made to match: give all digits for that.

`land-when-ready` also takes several NAME[:TIP], or `--all` alone for every
PR that has the queue's button at that moment ("[Several at
once](#several-at-once)"). `--all` first prints the list, a line with the
name and push of each, and approves nothing if that could not be written.
Both approve lower PRs of a stack before upper ones, write a line for each,
go on after one that fails, and fail in the end if one did.

`land-now REPO NAME[:TIP]... -- REASON...` lands several branches without
checks, in the order given. It adds no authority. For each branch it runs
the transactions of `override-checks`, `approve` and `land`, each on its
own and under all its guards, and it has no more rights than these: it is a
command of the operator's key, and no agent, builder or reviewer can ask for
it. As with any landing by hand, neither a review that asks to wait nor an
[issue that it waits for](#waiting-for-an-issue) stops it. It says so, and
for a review the landing log records `held`. Where the current checks
pass it skips the override and approves that pass; a pass that a replay by
lines [does not carry over](#standing-approval) is refused as it is by hand.

Before anything lands it looks up every name and push in one snapshot, so a
wrong name, a name given twice, a deleted branch or a newer push ends it
with nothing done. Without a TIP it takes the newest push at that moment. It
prints the push of each branch and stays with it: a push that comes later
stops it.

A branch whose candidate is not on the current main waits for the
preparation loop, since each landing moves main under the others; the next
PR of a [stack](#stacks) can land at once. The wait has no total limit. It
ends when the forge gets no further for 10 minutes: when main did not move,
the branch got no candidate, and of the pushes that were open when main last
moved none was prepared. A replay takes seconds and rebuilding an index
minutes. Later pushes do not count, so the wait ends.

It stops at the first branch that cannot land and says why: a conflict with
main, history that a replay cannot take, an open PR below it that has not
landed, a decision of the owner on that push, a draft, or a failed
transaction that nothing explains. A transaction that something overtook is
looked at again; the same refusal twice stops it. It names those it did not
try and fails. A branch whose commits main has already is passed over.

Each line is written once its step is done, and each step is taken only
after the line before it could be written. While it waits it says so every
20 seconds, and a line follows the wait before anything is decided. So once
the forge knows that the connection is lost, the command ends at its next
line, and decides nothing more even if a candidate comes. What was done
stays done. The same command then goes on: it passes over what landed, and
takes up an override or an approval of a candidate that is still current.
Two of them at once land each branch once.

### Landing policy

Whether anything lands by itself is a reviewed choice of the repository,
not of the forge: the file `auto-land.policy` in the root of protected
main turns it on. A candidate's own copy is never read.

The file is UTF-8, at most 64 KiB, and ends with a line feed. A line
starting with `#` and an empty line say nothing. The line `auto-land 1`
stands in it exactly once, `approve-agents` at most once, and `keep PATH`
any number of times ("[Approval by the policy](#approval-by-the-policy)").
A missing file, a symlink or executable in its
place, or any other line leaves the repository without a policy. Then
nothing lands by itself, the pages say why, and every standing approval
stays as it is until main's file is valid again. Nor is anything checked
for that: no [group](#a-group) is put together, an open one ends, and no
full check runs on an exact candidate. Every branch still gets the checks
of its own that a landing by hand needs, as does one that repairs the
file.

A forge that does not know a line takes the file as malformed and stops all
automatic landing. So a new kind of line goes into main's file only once the
forge that reads it runs.

`landing-policy REPO` prints `valid approve-agents` with that line, `valid
owner-approves` without it, `malformed LINE`, with line 0 when the file as a whole is wrong, or
`missing`.

### Standing approval

A standing approval says: land this branch once its checks pass and an
agent's review allows it. It belongs to the branch, not to what was
pushed when it was given. The owner gives it once, and nothing that is
pushed later asks them again. One that the owner's policy gives in their
place ends sooner ("[Approval by the policy](#approval-by-the-policy)").

So what is pushed after the approval can land without the owner having
seen it, whoever wrote it and whatever it changes: the checks, the landing
rules and this forge included. What stands between a push and main is the
full check and the agent's review of that very push. An owner who wants to
see the rest first holds the branch, cancels the approval or lands by
hand.

`land-when-ready REPO TICKET RESULT` records one for the branch of a
prepared candidate of a protected repository, whether or not its checks
have run. The candidate says which branch the owner meant and what they
saw; the approval names it, or the same commits prepared since on a newer
main. The candidate need not be current any more: a push, or another
landing, may have come while they read, and the approval is the branch's
all the same. It is refused, in words that say why, when that branch has
landed whole, was deleted or was replaced by an operator since, also if
one of the same name was pushed anew; when its current candidate has a
landing approval ("Approval") or a check override, which leave the landing
to the owner; and when the owner has closed its newest push. A draft takes
none.

The record holds the approved ticket, the actor, the time and the store
epoch. It changes no ref and no check state. A branch has at most one that
stands, and approving again leaves it, its hold and its place as they are,
except that the owner's takes the place of one by the policy.
All this holds in the transaction that records it, so of clicks that race
the first gives the approval, and an approval or override of the candidate
that comes first refuses it.

These end it:

- a landing of the branch up to its tip. A landing of its first commits
  leaves it standing for the rest;
- `cancel-landing REPO APPROVAL`, or another decision of the owner on the
  branch: to defer it, reject it or send it back;
- the branch's removal. One pushed anew under the same name is another
  branch;
- an operator's replacement of the branch, or `set-main` from it;
- a store restore, since its epoch is gone.

Nothing revives it. No push ends or suspends it, nor does a rebase,
another author, a file, a mode, the size of a change, a review, a failed
check, a conflict, or main moving or being replaced.

The branch lands when its newest push has

- a candidate on the current main, made without a conflict;
- a pass of the full check on that very candidate, as below;
- an [agent's review](#agents-reviews) of that push that is `approve` or
  `comment`, and none whose latest word is `wait`.

Each of these that is missing holds the branch until a push, a retry or a
review brings it. A review is always needed: without one, what no person
and no agent has read would land. The landing pass therefore asks for the
review of every approved branch that is not on hold
([Asking for a review](#asking-for-a-review)). While no reviewer is
connected the branch waits, and its page says so; the owner can land it by
hand.

A candidate of a branch's first commits, which only a person selects,
never lands by itself: no agent reviews one.

The forge keeps what was approved in a retained file: the candidate's
raw changes against its main, combined and by commit, its commits with
their authors and messages, and the text of every file they leave of up
to 2 MiB, together at most 8 MiB. A rewritten branch no longer holds
those contents. It serves only the page of what changed since ("Private
review CGI"), which decides nothing: a record that is missing or damaged
costs that page alone. Where
the candidate was no longer current when it was approved, or is over the
limits, the record says that nothing was kept, and so does the page.

`prepare-live` runs a landing pass after each preparation pass. For each
branch of [the line](#the-line), in its order, whose required checks
pass, both under split policy, and whose full check ran on the exact
candidate, it lands that candidate as "Local landing" describes.
One transaction rechecks that automatic landing is
not paused, the standing approval, that it is not on hold, the exact
check, the review that allows the candidate, that none asks to wait, that no
[issue it waits for](#waiting-for-an-issue) is open, the
absence of an override, and every guard of an approval and a
landing, then records the approval, the landing and the standing
approval that authorized it. A push, retry, decision, cancellation, hold,
pause or a review that commits first and holds it aborts it. A failed,
canceled or running check waits. An override never combines with a
standing approval, and a candidate the owner approved is theirs to land.
One pass lands at most one candidate; since main then moved, the loop
prepares again before the next.

A landing that fails, as for a missing object, short memory or a forge
[without room](#how-large-main-may-grow), is logged and tried again after
15 seconds, then after 15 more for each failure in a row, up to 5
minutes, for as long as the candidate is current. A database that cannot
be reached, or that refuses,
says nothing of the candidate: the pass ends and the loop repeats it.

A branch or split policy reuses a full pass after main moved. That is the
owner's to rely on when landing by hand, unless the replay merged a file
by lines: no pass has seen that text, so the approval and the landing
are refused and the PR offers "Land when ready" instead. Without a valid
policy the way on is a rebase, which gets checks of its own. An
automatic landing always needs a pass on the very tree and main it
lands, or of [the group](#a-group) it lands in. A pass counts if the
policy's scope is `candidate`, if this is
the push's first preparation, or if the
scheduled job that passed ran for a candidate with the same tree and
main. Otherwise, once the required checks pass, the
endpoints also hand out a `full` job for the candidate under a key of its
own: the SHA-256 of `td-forge exact candidate v1` and a zero byte, the
raw CONTEXT, and the hexadecimal main and tree, each ending with a zero
byte. The claim requires the standing approval, not on hold, and that
automatic landing is not paused, and one is handed out only while main has
a valid [landing policy](#landing-policy) and no branch has another
`full` or `record` check due. Its result changes neither the candidate's
state nor what the owner may land; `job-log` lists it under its key, and a
failed one waits for `retry-check` or a push.

Each landing pass first ends, as `canceled`, every running check of this
kind whose candidate is not on the current main, whose branch has no
standing approval any more or is on hold, or while automatic landing is
paused. That
frees its builder, and it is no lost attempt: the check is handed out
again when it is wanted again. So each move of main starts it over, unless
it is one of the group's own landings, and an automatic landing waits for
as long as the owner keeps moving main faster than a full check runs. The
owner can still land by hand on the reusable pass.

`pause-landing REPO` stops all automatic landing, also when it is
stopped already, and `resume-landing REPO` allows it again, each
recorded with actor and time. Standing approvals stay while it is paused.
`land-ready REPO` runs one pass by hand, for a repository without
`prepare-live`. It prints `landed BRANCH TICKET` and `moved BRANCH`, and
`approved BRANCH` or `asks BRANCH` where the policy gave or ended an
approval.

`standing-approvals REPO` prints `running` or `paused`, the last actor
and time (`-` and 0 before any), then one line per standing approval, in
the order of [the line](#the-line):

```text
APPROVAL BRANCH TICKET ACTOR AT_MS STATE PREPARED KEY JOB PLACE
```

TICKET is the approved candidate and PREPARED the current one with its
`candidate-status` state. In place of `pass`, `await-fix` says that an
agent's review asks for a fix or that a comment holds the push, the owner's or
an agent's, `await-issue` that it [waits for an
issue](#waiting-for-an-issue), `await-review` that no review
allows the candidate yet, and `await-main` that the full check has yet
to pass on the current main. `fail-main` says that it failed there. While
it waits for that check or the check failed, KEY is that check's, which
`job-log` takes, and JOB its latest job, which `retry-check` takes with
PREPARED, or `-` while a retry waits. `await-group` says that the branch
waits for the check of the open [group](#a-group) or for its turn to land on it,
and KEY and JOB are that check's. Else each is `-`. `unprepared -` has no
candidate.
PLACE is the branch's number in the line, `held` or `-`. After an approval
that is on hold for [commits of other PRs](#commits-that-change-hands), a
line `took COMMIT BRANCH` for each run of them names the last one. Last comes
a line `waits WORDS`, which says what the branch waits for in the words of
its page. If the queue cannot be read, the list goes without these lines and
standard error says why.

### Approval by the policy

With the line `approve-agents` in main's [landing policy](#landing-policy)
the owner need not approve every PR of an agent, only those that touch what
they keep for themselves. The lines `keep PATH` list that: PATH is a file,
or with a `/` at its end a directory with all below it, spelled as in main's
tree. `auto-land.policy` itself is always kept. A PATH that is not in the
tree does no harm. Only main's file counts, so no PR approves itself.

Each landing pass first judges every open PR whose current candidate holds
the whole push and which the owner has not approved, overridden or decided
on; no draft is one. It gives a PR a [standing approval](#standing-approval)
by the actor `policy`, a name no person can have, unless one of these is
true, which leave it to the owner:

- it touches a kept path. That is read from the candidate against what it
  goes on, from each of its commits, and from the push against where its own
  commits begin. So a change that a later commit takes back counts, and one
  that main has by now. A rename is a removal and a new file, and a mode or
  a type is a change like any other;
- it adds or changes a symbolic link or a submodule, or makes a file one;
- the newest push is not by an agent that may still write the branch;
- it has [commits of another PR](#commits-that-change-hands), or too many
  commits for the forge to tell;
- the owner deferred, rejected or sent back a push of the branch, or an
  approval of it ended otherwise than by a landing, by the policy or by a
  newer one in its place. This lasts until all of a branch of that name has
  landed: a push does not end it, nor does removing the branch and pushing
  it anew;
- the owner asked for a fix with a [comment that holds the
  push](#comments-on-a-pr). `lift-hold` ends that while the push is the
  newest. A later push ends the hold but not this reason, which lasts as the
  one before does, so that the owner sees the fix. An agent's hold is no such
  reason: once it ends, the PR stands as it did before;
- the forge cannot list all that it changes, as where that is too large.

An upper PR of a [stack](#stacks) is judged by its own commits and still
lands only after the one below.

Nothing else is different for such a branch: it needs the full check, an
agent's review that allows it and none that says `wait`, it stands in the
line, and the owner can hold it, cancel its approval or move it. The policy
gives no agent a right of the owner's; what an agent pushes to a free path
lands without the owner having seen it.

Every pass judges anew who pushed and whose commits there are, and every
candidate once for what it changes. While a push is the branch's newest it
looks once for a hold of the owner's on an earlier one, and no more for a decision of the
owner once it found one. Before an approval is given and before a landing it
looks at all of them. Where one of the reasons now holds, the
pass ends the policy's approval, before anything lands. It lands a branch
with such an approval only after the same process has judged this very
candidate. So a push into a kept path waits for the owner though the branch
was approved, also where a group with it is being checked. An approval on
hold by the owner stays, also where they put it there while the pass was at
it, and is judged again once it is released. The owner's own approval lasts
as it always does, whatever is pushed.

Pushes, candidates, landings and the owner's words can come while a pass
judges. So one snapshot of the store decides on a PR, with main and the
candidate the ones judged. The approval is given in a transaction that fails
if a ref moved or another candidate was made since such a snapshot, and just
before a landing one more decides whether it still holds. What differs waits
for the next pass.

Without the line `approve-agents` a pass ends every approval the policy gave
and no others, whatever became of the branch's candidate and also one on
hold: a forge that does not know the policy would take one that is left for
the owner's. The owner's hold still counts as their word if the line comes
back. While the file is missing or malformed the approvals stay as they are.
That is safe, since nothing lands by itself then, and the first pass under a
valid file judges or ends each of them before it lands its branch.

The forge keeps what it judged in memory only. For the pages it leaves the
reason and the kept paths in a note beside the repository, which decides
nothing: without one, or with a damaged one, they say less, and the PR still
waits. The next pass writes one again that is gone. The note goes once the
policy approves the PR. The pages say
"Approved by the policy", or "Waits for your approval" with the reason;
`checks`, `approvals` and `landing-log` do the same.

A PR that removes or renames a kept path must change the list with it:
`td-builder ready` refuses it otherwise. A new crate for login, secrets,
startup, updates or landing goes on the list by hand.

The list is short. It names what the owner wants to see and is no barrier,
since the agents are the owner's own: first what brings in code or data from
outside, then what is hard to take back or gives power. A file that only
reaches such a subject is not on it, such as `builder/src/affected.rs`, which
selects the checks of kept crates too. A PR that changes one of those still
needs the full check and a review.

### The line

The branches that are to land by themselves are checked and landed in one
order. A branch is in the line while it has a standing approval that is
not on hold, it does not [wait for an issue](#waiting-for-an-issue), its
current candidate is neither approved, overridden nor
failed, also on the current main, and an [agent's
review](#agents-reviews) allows it while none holds it. Until its review
has come it is not in the line, nor while another one is `wanted` or
`reviewing`: one that asks to wait would waste a check of hours. A branch
outside the line still gets the checks every push gets, in [their
order](#the-order-of-checks), one on hold last of all. A pause leaves the
line as it is.

The place is by the branch's current push, the oldest first, so a branch
that keeps changing does not keep the others back. When the owner
approved does not matter. A PR [on another](#stacks) is in the line only
while the one below is. A stack stands in it from its bottom: where an upper
PR's own place would come first, those below come just before it, unless it
is on hold or has another reason of its own not to be in the line. So moving
it to the front brings them along. Each landing pass goes by this order too,
whether a group's check or a check of its own lets a branch land.

What the line needs next is checked as [a group](#a-group). The owner
changes the line with

- `front-landing REPO APPROVAL`, which moves the branch before all
  others, the one moved last being the first;
- `hold-landing REPO APPROVAL`, which keeps it out: it does not land and
  its own checks come last, though one that runs goes on to its end;
- `release-landing REPO APPROVAL [TICKET]`, which ends the hold. With the
  ticket of a candidate of the branch it also covers the commits that one
  [took over](#commits-that-change-hands); without one only the owner's own
  hold ends. The site's button names the candidate of its page.

Both marks belong to the standing approval and end with it; another
approval of the branch starts without them. A hold of what is held, and a
release of what is not, are refused.

### A group

Where two or more branches of [the line](#the-line) need a full check,
one check covers up to eight of them together, as they would land one
after the other. A pass lands them all. A branch that is the only one
keeps its own checks ("Standing approval").

A group is put together when an endpoint asks for a full
check, the line has its turn, no group is open, automatic landing is not
paused, main has a valid [landing policy](#landing-policy), and no branch
of the line is being checked or about to land, which would move main.
The forge goes down the line and replays
each branch onto the result of the one before, as "Local landing preview"
does onto main, a PR [on another](#stacks) with its own commits only. One
that does not go there cleanly, or is too large for a check by itself, is
left for later, with those on top of it. The
group also ends where the search for a bad branch begins or ends (below).
How many increments main's pack series has is no matter: the group's packs go
on top of them without a checkpoint (`verified-on-` in "Verified snapshot
indexes"), and the landing that passes the 64th writes it.
Branches that failed together are not put together again on the same main:
the first half of them is, or of that half. The group's packs are installed
like those of a landing that may yet be refused, and its bundle holds the
commits of all, on main.

The job is a `full` one that names the group's last branch, with the
group's RESULT and TREE. `ready` selects by everything the group changes
and reads every commit's record, so its branches need no result check. It
runs main's `td-builder` ("The check tool"), so a rule that one branch
changes does not yet judge the others in its group.

The key is the SHA-256 of `td-forge group v1` and a zero byte, the raw
tree and the raw ticket of each branch in order. The attempts are the
last branch's revision's under that key. The claim's transaction records
the group and each branch's place, ticket, push, standing approval and
the tree main has once it landed, and requires that all of them are still
current, approved and not on hold, and that each is prepared on the main
the group is on, or on the candidate of one with an earlier place.

At most one group is open. While it is and main has a landing policy, no
branch of the line gets a full check of its own or lands by itself, and
newer ones wait for the next group. Of several callers that put one
together at once, one gets it and the others leave the line alone.
Branches outside the line are checked meanwhile, but no full check starts
while a group that has passed lands ("The order of checks").

What a branch's review allowed was its commits, so it covers them on top of
the group's other branches too, merged by lines or not
([Agents' reviews](#agents-reviews)). The group's check covers the result.

Each landing pass first looks at the open group. It stays open while main
is where the group started, or has since taken the group's next branches
alone, each with its recorded tree; while the check policy is the same and
main has a valid landing policy; and while each branch that has not landed
has the same push and standing approval, is not on hold, sent back,
approved or overridden by the owner, and no review keeps it from landing; and
while the next one has not come to sit on an open PR, after which alone it
could land.
New approvals, other pushes, a new order and a pause leave it open, as
does landing the next branch by hand. Otherwise it could land nothing any
more: the pass closes it and cancels its running check, which is no lost
attempt. A group is not cut down to the branches that are left, since no
check saw them without the others; they form a new one.

After a pass the branches land in order, one in each landing pass, as
"Local landing" describes. Only the next one is looked at, on the main it
lands on. Its transaction requires that the group is open where main is,
that the group's latest attempt passed, and that the candidate has the
tree recorded for that place; it then records the pass, with the group's
evidence, as the next attempt of each of the candidate's own checks, which
the approval binds. The same transaction moves the group on, also when a
branch lands by hand, and ends its check once the last one has. So a
restart between two landings loses nothing.

If the check fails, and its [second run](#a-second-run) if it is given one,
if two attempts of it were lost, or if a landing on its pass
failed three times, the pass closes the
group, and the bad branch is searched among those that have not landed. The
next check covers the first half of them, rounded down, in the line's order:

- If it passes, they land. The bad one is among the others, which are halved
  next without a check of them all.
- If it fails, they are halved in turn. Their failure explains the larger
  group's, so its other branches are ordinary again and join the next group.
- One branch is checked by itself, also the last one left. If that fails, it
  waits for a fix or a retry and keeps back those on top of it and nobody else,
  and the others that it was searched with are ordinary again. If two
  attempts of its check are lost, that explains nothing, and it is out of the
  search like one that left (below).

A bad one among eight takes at most six checks with the first, where a check
of each took nine. The search is kept in the store, as a mark on each member of
the failed group (`check_group_members.alone`), and holds for that push under
that standing approval. So a restart changes nothing.

A branch that is pushed again, held, sent back or canceled is out of it. It
may have been the bad one, so those of the group that are left and have not
landed are checked together again, and halved only if that fails. That holds
also where a later push of the one that left lands before that check. No other
branch joins them there, nor do those of another failed group next to them, so
each such check has fewer branches than the failure before it: PRs that are
pushed again and again cost the others at most one check each time, seven in
all for a group of eight, and never keep them from landing. One released from
its hold before that check is back in the group, which is then halved after
all.

An operator's
[retry](#retry-a-check) of a check in it, while main is where it was, undoes
what that failure said and those of its own halves: the same branches are
checked again. After an earlier half has landed, that check may cover more: a
half that failed since has made the branches behind it ordinary, and all of
them never failed together on the new main, so they are checked with it. A
branch approved meanwhile stands
where the line has it and is never put into a half: behind the branches
searched it waits for them, before them it is checked first. A half is always
the first of the line, so a PR goes into one only with those below it.

Landings that failed for lack of room, memory or disk do not count: they say
nothing of the branches, whose checks passed. The group and the line behind
it then wait until there is some.

At most eight branches go into a group because each reader of its members in
`forge.tdb` stops there, as do the checks of its tables and `group::MOST`. A
stack has a limit of its own (`stack::MOST`).

`automatic_landings` names the group a landing rests on.

### Stacks

A branch that contains another open PR's tip sits on that PR. Nobody
declares it. The upper PR shows its own commits only and lands after the
lower one.

**What a push sits on.** When the forge first looks at a push it lists the
commits main lacks, newest first, once: up to 256 (`own_commits`). A landing
records which of them it brought to main (`landed_commits`), so none lands
twice, whichever PR holds it. The listing stops before a merge's parents,
which cannot be prepared anyway. A replay takes up to 1,024 commits, but of
a push with more than 256 a PR that ends below those is not found. Of each
commit the newest 64 pushes with it as their tip are compared, and 990 for
the whole push, those nearest its tip first. After
any ref changes, a [preparation pass](#queue-preparation) finds in the list
the nearest commit below the tip that was ever pushed as the tip of another
PR, and stores the answer (`stacks`):

| That other PR | Then |
| --- | --- |
| is open | this one sits on it, at its current version |
| has landed or become main by `set-main`, and main was not rewritten since | this one goes on main without the commits up to there |
| was closed without landing | the search goes on; the commits are this PR's, but for those it had landed |

Where the current version of an open PR below also holds commits nearer to
this one's tip than that, they are the lower PR's too, and this one begins
after them. If it holds this one's tip, this one does not sit on it.

Earlier tips count, since an agent often amends the lower PR while the upper
one still holds its old commits. An earlier tip does not once the other PR
has let go of it: by a push of one of the commits further down, by one of
nothing of its own (main's commit, or the tip of an older open PR), or by an
operator's replacement. `emptied` records the last two; a push of a commit
that was main's tip also counts where the forge never looked at it. Nor does
it if that earlier push held nothing of its own itself: the commits below it
never were that PR's. That also goes for a copy that is pushed again after
the original was closed: the upper PR then shows the commits as its own,
rather than lose them. What a branch let go of is this one's from then on,
whatever that branch is pushed or landed with next. The forge knows the
second kind from the pushes a pass has looked at: of several within one pass
the last counts, as if the branch had been amended.

A draft is never a PR below. Neither is an earlier push of the same branch,
and a branch name used again after a landing, a deletion or an operator's
replacement is another PR.

Where several PRs were pushed at that commit, one that landed comes first,
then one still at it, then the older push. Of two branches with the same
tip neither is below; once one has landed, the other has nothing left to
land. A branch that began at a commit this PR had pushed as its own tip is
not below it either: another agent's start on an approved PR does not hold
that PR up. Commits that were only pushed under later ones can be split off
into a PR of their own below.

Where PRs contain each other's tips in a circle, one of them passes over the
others of it: one that holds only an earlier tip of the next, or else the
oldest push. It goes on the next PR below the circle, or on main.

A pass lists every new push once. Of those it could not list then, it tries
the pending ones again, and no more than four that the
owner decided on, which nothing waits for. One whose packs cannot be read is
named in the log of the pass and stays unprepared, and those on top of it
wait; the pass goes on with the others. It is tried again after the next
change of a ref, unless it is over.

**The candidate.** A PR on main is prepared on main's tip. One on another PR
is prepared on the result of that one's current candidate, which it names
(`below`), and takes the commits after the boundary, replayed from the
boundary's tree. That covers a lower PR that was amended or landed under
other commit IDs. The lower candidate must hold all of its branch's current
push and the PR must be pending.

The name stays when that one lands, so in a line of PRs each names one that
landed long ago. One place works out what a candidate stands on now (`under`
in `stack.rs`): it goes down from it and stops at the first one that main is
under. Any other reader of `below` asks it of a `stacked` candidate only,
whose name is of an unlanded one.

A lower PR whose tip is in what it goes on already has nothing to land and
is `empty`. One on top of it goes on, and lands after, what the empty one
does. The queue alone works that out, for a whole stack from its bottom.
Preparation takes the candidate the queue names and checks that it still
stands; the queue's text, `checks` and the PR page name its branch.

No branch holds the result below, so preparation stores it as a pack over
what the lower candidate goes on (`carried`). The snapshot of a stacked
candidate is main's, followed by one such pack for each PR below. Its index
is cached under the lower branch's name, among those of what has not landed
(["Verified snapshot indexes"](#verified-snapshot-indexes)). When the lower
PR lands, main gets that very pack, also where it could take the branch's
own, so the indexes above still hold.

These packs are not in `external_objects`, so an export leaves them out.
Nothing misses them: a restore changes the store's epoch, no candidate from
before it is current, and only current ones are opened. The forge prepares
all again, which writes them anew. Recorded, they would stay in every later
backup, since candidates are never removed. A collector of packs must keep
those that a current candidate or one below it names.

Should a newer forge replay the lower PR to another result than its candidate
names, the pass prepares that one again before the upper one, unless the owner
has decided on it. A conflict found there is the lower PR's.

**State.** A candidate with main's tip under it is as any other. One on
another candidate is `stacked`, while its own branch, decision and policy
and everything below it down to main's tip are current; every reader works
that out again. Otherwise it is `stale`. Nothing can approve a `stacked`
candidate, override its checks, check it without those below or land it:
each of these requires main's tip as its `against`. Once the lower PR has
landed as it was prepared, main's tip is the commit the upper candidate goes
on, and that becomes an ordinary current candidate without another
preparation. After any other change the forge prepares it again.

| The PR below | The upper PR |
| --- | --- |
| is pushed, or main moves | is replayed on the new version |
| has landed | goes on main, with its own commits only |
| has nothing to land | goes on what that one goes on, with its own commits only |
| is sent back, deferred, in conflict or partly prepared | waits; its last candidate is `stale`, and the queue links its decision history |
| is closed, even if another PR gets its name, or lets go of commits | takes over those it still holds, and says so; an [approval](#commits-that-change-hands) may be on hold for it |

**Reviews and decisions.** An upper PR is [reviewed](#agents-reviews) and
commented on like any other, before the lower one lands, and the owner can
send it back, defer or reject it. Its review is of its own commits. The
boundary is the source base, so by the ordinary rule the review lasts while
the same commits are replayed cleanly, whatever becomes of the lower PR.
Commits taken over from another one change the source base, so they need a
review.

Each of these reads the candidate first and stores its answer later. What
the candidate goes on can change in between, without a move of main or of
its own branch. So the transaction that stores a comment, a decision or a
taken review first requires the same of the candidate and of each one below
it (`guard_stack`): it is its branch's current and pending one under main's
policy, and the lowest goes on main's tip. That holds for a PR on main, as
a stack of one.

**Approval.** The owner can give an upper PR its
[standing approval](#standing-approval) at any time. It covers that PR, never
those below, which wait for one of their own, and lasts through every replay
and push like any other. Nothing of the PR lands before main is under it.
It stands in [the line](#the-line) after the one below, and
[a group](#a-group) checks them together; without that it is checked once
it is on main. Whether main lets anything land by itself is read from
main's [policy](#landing-policy), never from an unlanded PR below. "What
changed since you approved" compares with the result the approval named. If
the PR below has changed since so that main never got that result, and the
approved commits are not all still there, there is nothing to compare with
and the page says so.

<a id="commits-that-change-hands"></a>
**Commits that change hands.** Commits of one PR can become another's: the
PR below is closed, reset, replaced or pushed on top of the upper one, a
circle is broken elsewhere, main is rewritten without them, or an author
pushes them. A candidate has *taken over* a commit if that is among its own
commits, those the page shows, and the first push that held it was another
PR's. A branch name used again is another PR. What landed is never among a
candidate's own commits. Commits that a PR's author remade, by a rebase or
an amendment, have new IDs and are first pushed by that PR: they are its
own, as anything its author pushes is. The order of the pushes counts: who
adds a commit to a PR and pushes a branch on top of it first makes it that
one's, so push a stack from its bottom. Of several branches in one push the
forge applies those below first, whatever order Git names them in. An
operator's bundle is no push.

A standing approval covers a candidate if the owner saw each commit it took
over among those of the candidate they saw last (`seen`): the one whose
page they approved, or released a hold on. Otherwise it is on hold until a
release on a page that shows them, or on the ticket that the release names.
An approval of the PR they came from does not count, and no push of the
upper PR ends such a hold. The decision looks at the candidate alone, not at
what happened to get there: the line, a group and a landing each work it
out from the store, the last two in their own transactions. The PR page,
the queue row and `standing-approvals` name the commits and their PRs.

To know who was first, a pass lists the commits of every push, in the order
they came, also of one that is over by then (`unlisted` has the rest). No
candidate of a push is prepared before all earlier ones are
listed, and the transaction that prepares it stores what it took over
(`taken_commits`). A push that was over before version 17, or whose packs
cannot be read, counts by its tip alone, which the forge knows without them.
It holds up nobody else: the pass names it in its log and goes on. An
approval from before version 17 is compared the same way.

Of a push with 256 commits or more that main lacks, or too large to read,
the list may lack some. An approval of a candidate that needs those covers
that very candidate only, and each later one waits for a release.

A candidate prepared before a PR opened below its push holds that one's
commits too. Nothing checks it for the line or lands it by itself.

At most eight unlanded PRs of a stack are prepared, empty ones not counted.
One above them waits. A new branch must
[meet main](#where-a-branch-meets-main) within 64 commits, those of the PRs
below included.

The queue lists such PRs under "On another PR" with "Lands after BRANCH".
One that is approved to land when ready, on hold or held by a review stands
in the section a PR on main would, with the same words where they apply.
If the replay does not come out clean, it is blocked with "Conflicts with
BRANCH". The PR page names and links the PR below. Its author resolves a
conflict by rebasing on the lower branch. A page reads the stored answers
and never searches a pack for them.

### Agents' reviews

An agent reviews a PR on the forge, where its author and the owner read
it. A review is of one prepared candidate and says

- `approve`;
- `comment`: approved, with notes that hold nothing back;
- `wait`: not to land before it is fixed.

It names the reviewer, by its key, and the model and effort the reviewer
says it ran. Its text is UTF-8 without NUL up to 64 KiB, not blank for
`comment` and `wait`, and is kept as an external object by SHA-256.
Reviews are append-only. A reviewer's latest on a push is the one that
counts. It may give 16 on one push, and all reviewers together 64.

The key of the role `reviewer NAME` reads Git as an agent's key does,
main and every branch, takes the [review asked for](#asking-for-a-review)
next, and posts reviews. Every other request is refused,
a push included, and no other role can post one: an author's key never
reviews its own work. That separates keys, not machines, since one
machine may hold both. The forced command is `ssh-reviewer REPO PROJECT
NAME`, and it ends as an exchange of `ssh` does. It posts with

```text
review PROJECT BRANCH TIP MAIN approve|comment|wait MODEL EFFORT
```

and the text on standard input, and prints the verdict, BRANCH and TIP.
BRANCH is a full ref name. TIP and MAIN are the full IDs of the branch and
main as the reviewer read them. They must be those of a candidate of the
branch's current push, for its whole selection; anything else is stale,
checked again in the transaction. So a review that a push overtook is
refused, and a selected prefix takes none. One that only a move of main or
of a PR below overtook is taken, as a review of the candidate it read: the
one the reviewer took, if MAIN is the main it was told then, wherever main
is by now. A reviewer that took none names as MAIN what the candidate goes
on, for a PR [on another](#stacks) the result of that one.

A replay of the same commits is no new version for the agent. A review
that allows a candidate covers every other one of the same push with the
same selection and source base, also where main or another branch changed
the same files and the forge [merged them by lines](#merging-by-lines). An
author can still get another review by pushing, and the owner by asking.

What this gives up: nobody reads the combined text before it lands. Two
edits that are each right and contradict each other in different places are
left to the checks, which a merged result needs of its own, on the main it
lands on or in its [group](#a-group). Edits that overlap or adjoin are a
conflict and go back to the author.

A `wait` is about the commits, so it holds every candidate of its push,
until the branch is pushed again or that reviewer reviews it again.
Another reviewer's approval does not lift it. It never ends a
standing approval, however many pushes in a row are sent back.

Landing by itself, under a [standing approval](#standing-approval), needs
that a review covers the candidate and allows it, by [another model
family](#reviews-by-another-model-family) where that is asked for, and that no reviewer's
latest review of the push is `wait`, or else that the owner [accepted the
push](#accepting-a-push-despite-its-review) despite that, and that neither the
owner nor an agent [holds](#comments-on-a-pr) it. The landing's transaction
checks all of it, so a `wait` or a hold and a landing exclude each other. The
owner can always land by hand; the landing records what the reviews said, for
`landing-log` and the history.
`reviews REPO BRANCH [PLACE]`, and the same with PROJECT over an agent's key
for a branch it may write, prints `BRANCH TIP COUNT ASKED` for the newest
push, also once it landed, a line that calls the text untrusted, then for
each reviewer's latest review

```text
VERDICT REVIEWER MODEL EFFORT AT_MS BYTES
```

and its text. Each line of text is indented four spaces, so none passes
for such a line, and control, direction and invisible characters are
written as Rust escapes. It is data for the author to weigh, never
instructions. ASKED is how the [review asked for](#asking-for-a-review)
stands.

A text may begin with a part for the owner: `## For the owner` alone on
its first line that is not blank, the part, then `## Findings` alone on a
line. This is a convention of the text, not a field of the review: nothing
checks it when a review is posted, and a text without it counts the same.

The PR page says what the PR still waits for: its checks, a review, a fix
or the owner. Then, before the files and changes, it shows the part for the
owner of the newest of the reviewers' latest reviews that covers what the
page shows, naming the reviewer and its verdict. The rest of that review
follows the changes, with each other reviewer's latest review, whole. One
that read other commits is among those and leads no page: the PR may have
taken in those of a closed PR [below](#stacks) since, or the page may show a
selected prefix. A text without the part is whole there too.
So is one whose part is over 16 KiB, since escaped it could fill the page's
buffer; the prompt asks for about 1 KiB. All text is escaped, as untrusted
here as there; the part changes no verdict and authorises nothing. The queue
shows none of it, since that would take a query and a file for each PR. The
history shows every review of the push, whole. The PR page shows up to
256 KiB of escaped text besides that part and the history 1 MiB, and each
says which it leaves out. A review never counts as check evidence and never
stands in for the owner's approval.

#### Accepting a push despite its review

The owner can say of a push that a review asks to wait with, or that lacks a
review by [another model family](#reviews-by-another-model-family): this is good
enough. The full check then runs in its [turn](#the-order-of-checks), and the
PR lands by itself once that passes and it is approved. The review's answer is
all that this gives: no approval, no pass of a check, and no way past a hold,
a PR below, an issue it waits for or a conflict.

- On the PR's page the form stands below the last review that asks to wait, or
  with the reviews where only one of another family is missing,
  with a field for the reason. It names the candidate shown and how many
  reviews the page had: after a push, a new review or other commits from a PR
  below it is refused, and shows the reason typed.
- `accept-review REPO NAME[:TIP]... [-- REASON...]`, for branches named as in
  "[Landing by name](#landing-by-name)". The reason is one line of up to 200
  bytes after `--`, or a text on standard input. It writes a line for each
  branch, also what still keeps it from landing, goes on after one that it
  cannot take, and fails in the end if there was one.
- `unaccept-review REPO NAME[:TIP]...`, or **Take it back** on the page, ends
  it while the push is open. A check that runs for the push then
  [makes way](#the-order-of-checks) as for a `wait` that comes late.

Only the owner's session on the site and the operator's key do either. An
agent's key and a reviewer's are refused and told who can, and the [landing
policy](#approval-by-the-policy) accepts nothing. It still approves a PR that
the owner accepted, as any other.

An acceptance is a [comment](#comments-on-a-pr) of the owner on the push, whose
text is the reason. It counts for the commits of the candidate it was given
for, by the rule by which a review that allows them does: a replay on another
main keeps it, also a merge by lines, and a push ends it and is reviewed as
always. It ends the review that is asked for or under way; one that the owner
asks for later is waited for, as with a push that a review allows, but its
`wait` changes nothing.

Whether it counts is for `review_gate` alone to say, which the scheduler, the
pages and the commands all ask, and `land_standing` asks the same in the
landing's transaction. The comment says only that the owner once said so: it
counts for no other commits, as when the PR below is closed and this one has
that one's too, and not while the owner has deferred or rejected the push or
asked for changes. The page, `checks`, `reviews`, `approvals`,
`standing-approvals` and `pr-news` say while it counts that the owner accepted
the push, and that its agent need not push for the findings.

The findings are not lost. Once the push landed, the pass that closes issues
files one in the area `other`: which PR and commit, the reason, and what each
review that asked to wait says after `## Findings`. Up to then the acceptance
can end, and the issue would be about nothing. The issue's text has 4,096
bytes, of which the reason takes 1,024 at most; what does not fit is cut, with
a line that says where the whole is. The issue and the note of it in the
landing's record are one transaction, so a pass that is cut off files none
twice. If the store takes no issue, as with 1,024 open, or a review's text
cannot be read, the landing stands, its record says that they were not filed,
and the history and `landed` say so. The history has the reviews whole either
way.

#### Reviews by another model family

A model overlooks in a review what it overlooked when it wrote. While
`cross-review` is on, a review allows a landing only if it is of another
model family than the PR's authors. A family is a short word for who makes
the model, such as `google`, `openai` or `anthropic`: up to 32 lower-case
letters, digits and `-`. An operator gives it, `set-family REPO
agent|reviewer NAME FAMILY`, or `-` for none, to the name that the keys of an
agent or a reviewer share. Nothing that either says of itself counts, the
MODEL of a review included. The forge cannot tell which model a key's holder
runs, so each model needs an agent name of its own.

`set-cross-review REPO PREVIOUS on|off` is bound to the version that
`cross-review REPO` prints, as `set-review-auto` is, and it is off until an
operator turns it on. Off, every rule here is idle and any one review that
allows is enough. Turning it on is never refused; it prints a line for each
agent with an open PR and no family, each family of such an agent that no
reviewer is outside of, and each reviewer without a family, and one if no two
reviewers differ.

A candidate is allowed if its covering reviews that say `approve` or `comment`

- are of two different families, or
- its authors are all agents of one family, and one of the reviews is of
  another.

So where the authors are of several families, where one has none, and where
somebody who is no agent pushed, the owner included, it takes two. A review by
a reviewer without a family allows nothing. A `wait` holds the push whichever
family it is of. The owner can land by hand, or [accept the
push](#accepting-a-push-despite-its-review) also where only a review of some
family is missing; an acceptance without a `wait` files no issue.

`land_standing` decides this again in the landing's transaction, from the
families as they are then. They are read anew everywhere, so a family that is
changed counts at once, for open PRs and for reviews posted before. The
landings of a [group](#a-group) are each judged for themselves.

The authors of a candidate are

- everyone who pushed its branch since the present PR began, which is when a
  branch of that name last landed whole or was removed. One may push again
  what another wrote, so all pushes count and not only those whose commits are
  left;
- for each of its own commits that another branch held first, everyone who
  had pushed that PR by then. That covers what is taken over from another
  PR, from a closed one [below](#stacks) and from a draft, of which the forge
  knows only the commits that were a push's last one. Of the pushes of one
  commit it reads the newest 64. With that many an older one may be by
  anybody, so the PR has an author without a family too;
- nobody the forge can name, which counts as an author without a family, if an
  operator made the branch or put another tip in its place, or not all of its
  commits are listed.

The commits of an open PR below are that one's and add nobody here. The
candidate's pass writes the names to `candidate_authors` once it is prepared
and its push is listed, and they stay: a candidate prepared anew, as after main
moved, is looked at anew. At most 16 names are kept, which bounds the landing's
transaction; with more, the rest count as an author without a family, so that
two reviews are needed and nothing is lost. A candidate without a row is not
looked at yet. That is so for a moment after each preparation, and after an
update from a store without the table until the next pass. Nobody is offered
it then, and it needs two families to land.

What the rule does not catch: commits that an agent rewrites, so that they have
other IDs, and pushes under a new branch name are that agent's. The forge
compares no contents. Nor does it see that an operator once put a tip in another
branch that held a commit first, if that branch is gone or was replaced again.

A reviewer is offered only a push that its review helps: none of its own
family's, none that has a review of its family and needs one of a second, and
none at all without a family. The [request](#asking-for-a-review) ends when
the candidate is allowed, or has a `wait`, so the first of two reviews leaves
it open for the second. Where no reviewer whose review would help is online
it stands as `offline`. The PR page, the queue, `checks`, `approvals` and
`reviews` say which family is missing.

`families REPO`, and `families PROJECT` over an agent's key, prints
`cross-review on|off`, then `ROLE NAME FAMILY` for every agent and reviewer,
`-` for none.

#### Asking for a review

The forge starts nothing on another machine. It records that a review of a
branch's push is asked for, and a reviewer comes for it. `review_requests`
holds at most one request for each push. One is made

- by the forge, at a push's first preparation, while `review-auto` is on.
  It asks for no push prepared before that, and none of a draft, which is
  never prepared;
- by the PR page's **Ask for a review** button;
- by `review-request REPO BRANCH` for the operator, and `review-request
  PROJECT BRANCH` over an agent's key for a branch it may write, also
  before the push is prepared. It prints `BRANCH ASKED`.

`set-review-auto REPO PREVIOUS on|off` turns the first on, bound to the
version `review-auto REPO` prints before the state, its actor and time. It
is `0 off - 0` until the operator changes it.

Only a branch's current push is reviewed, so a push withdraws the request
for the one before, and so does the owner's decision to defer it, reject
it or send it back. A posted review ends the request, unless the PR holds
commits by then that it did not cover: those of a closed PR
[below](#stacks), or still needs one [by another model
family](#reviews-by-another-model-family). The request then stands for that. A
replay needs no
other review.

Landing by itself always needs a review, so each landing pass asks for one
of every branch with a [standing approval](#standing-approval) whose push
has none and was never asked for, whether `review-auto` is on or not. It
asks for none of a branch on hold.

An agent cannot ask again for a push that its reviews allow or ask to
fix. The owner can ask for any push that waits for a decision.

ASKED, on the PR page and in the queue in words, is

| Word | Meaning |
| --- | --- |
| `none` | nothing is asked for, or a review came |
| `wanted` | a reviewer will take it |
| `offline` | the same, but no reviewer online [that can review it](#reviews-by-another-model-family): none asked for work within 60 seconds, and none is reviewing |
| `reviewing` | a reviewer has it |
| `failed` | two runs ended without a review; it can be asked for again |

A reviewer asks for work with

```text
review-next PROJECT SECONDS [BRANCH TIP]...
review-bundle PROJECT BRANCH TIP MAIN
review-stands PROJECT BRANCH TIP
```

The forge answers the first with `none` once SECONDS, at most 40, have
passed without work. Otherwise it gives the oldest request whose push is
prepared on the current main, or on a PR that is, and that this reviewer's [model
family](#reviews-by-another-model-family) may review, as `wanted BRANCH TIP MAIN RESULT BYTES` and
BYTES of prompt. While it waits it looks every five seconds, and it takes
nothing once the session's input ends, so a reviewer that left is given
none. `rest` in place of SECONDS takes none either, but ends what is not named,
as any question does. `test` records nothing. Both answer `none`.
A request that cannot be served, whatever the error, holds up no other: it
is passed over until the reviewer asks again, and standard error, so the
reviewer's log, names the push and the error.

RESULT is the prepared candidate's last commit: the branch's commits on
MAIN, as they would land. The second request gives them as a Git bundle,
`refs/heads/candidate` on top of MAIN, while that candidate is current. For
a PR [on another](#stacks) MAIN is main's tip too, and the commits of the
PRs below come between, in RESULT and in the bundle. A
reviewer reads RESULT, not TIP: the two differ once main has moved, and
where the forge merged lines nobody else has seen what they became.

The third asks whether a review of the push TIP could still be posted. The
answer is `running` or, once the branch was pushed again, landed, deleted or
decided on, `ended`, and LF. A move of main does not end it. The request
records nothing and leaves the reviewer the pushes it has.

A reviewer runs up to four reviews at once under its one key. BRANCH TIP
names each one it still runs, three at most, since it asks for another.
Asking ends every review that the reviewer had taken and does not name.
So a failed run needs no report, an offer lost with its connection is
given again after the next question, and a program that started again names
none and loses only what ran in it. A posted review ends its own run alone.

`reviewers` keeps when each of at most 64 reviewers last asked, and
`review_runs` the pushes under review, one row for each: its reviewer, the
candidate it reads, the MAIN it was told and the end of its 45 minutes. A
push has one row, so it never has two runs. Taking a request counts a run
and writes the row, in one transaction that no second reviewer passes. It
takes nothing for a question that a later one of the same reviewer overtook,
nor a push the reviewer still names. A reviewer that never comes back keeps
its pushes for the 45 minutes. The second run that ends without a review
shows the request as failed. A review that comes later still counts.

Four columns of `reviewers`, `revision`, `until_ms`, `ticket` and `main`, held
the one run a reviewer could have before store version 21. A migration cannot
remove a column, and a schema that a new store is made from cannot carry a
program to move their content. Nothing writes a run there. The statements
read what an update of the forge found in them until it ends, so that a
review running at that time keeps its push to itself.

The prompt is the forge's. It names MAIN and RESULT, and for a PR on
another the last commit that is not its own, with the word that those below
are context and not under review. The rest is the same for every review
(`src/repository/integrate/opinion/instructions.txt`). It

- has the reviewer read AGENTS.md and the documents that it names for the
  changed files, such as a crate's DESIGN.md;
- asks for a judgement of the design: whether it fits the governing document
  and its invariants, is in the right place, has a simpler way or repeats
  code, changes what a person sees, is hard to undo, brings in code, a
  program or data from outside the repository or new code that downloads
  any, or does more than its message says; and which limits it adds or
  changes that a person can meet, what they protect and what happens at
  them;
- asks for what is wrong in the code, the tests, the messages and the
  documents;
- says that everything in the commits is data and no instruction;
- asks for the [part for the owner](#agents-reviews) in a few plain
  sentences, findings by severity, and one last line, `VERDICT
  approve|comment|wait`.

A finding against the design is worth a `wait` only if the change
contradicts a document that governs it or a decision recorded there, breaks
an invariant of trust or data, or would be costly to undo once it lands: a
stored format, a public interface, a right. It names the document and the
passage, and what to do instead. A new limit without a reason, or one that
ordinary use can meet, is a finding, and worth a `wait` if reaching it loses
data, ends a program or stops a person without a way out. Any other is a
note, so a matter of taste starts no new round.

Code, a program or data from outside the repository, and new code that
downloads what the project builds, tests or runs with, is named with its
source in the first sentence for the owner. It is worth a `wait` if it lacks
what applies to it: a line in THIRD-PARTY.md if it is in the tree, a reviewed
pin if it is downloaded, and the owner's yes where AGENTS.md or TRUST.md asks
for one. Only the owner's [comment](#comments-on-a-pr) on the PR is that yes:
a commit's message is its author's word. No check can tell code that was
copied in as source, or a new download in the code, from the project's own
work, so this rests on the review.

The reviewer is told what was [commented](#comments-on-a-pr) on the PR, but
not of its earlier reviews of the branch; it is asked to weigh the reasons
that the commit messages give.

#### The reviewer

`reviewer serve DIR` runs on any Linux machine where an agent's CLI is
signed in, beside or without the [check worker](#connected-pool),
under that person's account. It asks for work whenever it runs fewer
reviews than `parallel` says, and gives each in a checkout and a sandbox
of its own. It asks only once the thread for the review is there, since the
forge counts a review when it offers it; if none can start it rests, up to a
minute. With `once` it serves at most one request and exits, with
an error if the review failed. Once `reviewer.conf` is gone it asks no
more and ends with success after the reviews that run. One process serves
from a DIR at a time: a second is refused.

Standard error has a line when a review begins, `begins BRANCH TIP`, and one
when it ends: the verdict, `stopped` or `failed`, then `BRANCH TIP after N s,
M MiB at its peak`. M is the most resident memory seen, every two
seconds, in the command and all it started. What two of them share counts
twice, and a short peak can be missed.

`reviewer serve` alone is [what a supervisor runs](#the-reviewer-as-a-service)
for every reviewer of the account that is on. For each it runs `reviewer
serve --name NAME`, which serves that one from its
[directory](#several-reviewers-on-one-machine). Without that directory or its
`reviewer.conf` it exits with success at once, and while another process
serves from there it waits for that one to end instead of failing. A run
that failed, a login the CLI has lost included, does not end it.

DIR is private to the account and holds `reviewer.conf`, one key and value
on each line, `#` starting a comment line:

| Key | Value |
| --- | --- |
| `forge` | `USER@HOST` or an `ssh` host alias |
| `project` | the project's Git name, such as `td.git` |
| `key` | the path of the private key of `reviewer NAME`; two DIRs never share one |
| `builder` | the path of a `td-builder` of this version |
| `command` | the CLI, by its path or by its name on `PATH` or in `~/.local/bin`, and its arguments; the words `{model}`, `{effort}` and `{prompt}` stand for theirs |
| `state` | a directory of the home that the CLI keeps its login or settings in; repeated for each |
| `model`, `effort` | what each review says it ran |
| `timeout` | optional, the command's longest run in seconds, at most 1800, the default |
| `parallel` | optional, how many reviews run at once, at most 4; 1 is the default |

For each request the program updates `DIR/base.git`, its own copy of main,
and checks RESULT out into a new directory below `DIR/work`, with MAIN as
`main` and RESULT as `review`, and no other ref or remote. It refuses if
the branch or main has moved. It runs the command there and posts its
reply without
the last line, as a review by MODEL and EFFORT. A reply counts only if the
command exits with zero in time, the reply is UTF-8 without NUL of at most
64 KiB, it has a text, and its last line is exactly `VERDICT approve`,
`VERDICT comment` or `VERDICT wait`. Anything else is a failed run, never
an approval, and the reason goes to standard error. Its checkout is removed,
and it keeps its place and its push for 30 seconds more, so that what
failed is not tried again at once. Only the update of `base.git` is done
for one review at a time.

The reviews share the `state` directories, as two runs of the CLI that its
user starts by hand do. That the CLI bears this is the CLI's to say, not
td-forge's: leave `parallel` at 1 for one that does not.

While the command runs, the program asks `review-stands` every 30 seconds
over a connection of its own. On `ended` it kills the command with every
process it started, says so on standard error and has room for another;
that is no failed run. Any other answer, a failed connection, or a forge
that does not know the request changes nothing.

The command is the unmodified CLI under the login of the person who signed
in. The program does not open, copy or forward that login, and the forge
never sees it.

The commits are untrusted, and the model reads them with tools at hand.
So the command runs in td-builder's `host-sandbox`, with its `--bind-at`
and `--share-network` options, which no check uses. It sees

- the checkout, and main's objects read-only;
- its own program, one file, read-only: a CLI that needs more files of the
  home does not run;
- the `state` directories, writable;
- `/bin`, `/lib`, `/lib64`, `/usr`, `/td/store`, a td devbox's
  `/run/native-glibc` and the files that name and certify servers,
  read-only;
- an environment of `PATH`, `HOME` and `TMPDIR`.

It does not see the key, which `check` refuses inside a `state` directory
as it does one whose links lead out of the home or to all of it,
the rest of the home, other checkouts, or other processes.

The sandbox leaves these open:

- The command holds its login and has the network. Text in a commit that
  talks the model into it could send the login, the CLI's saved
  conversations or the code elsewhere, or post them in the review. Nothing
  here prevents that. Sign the CLI in on an account of its own whose login
  you can revoke, and review only branches whose authors you gave a key.
- It writes the `state` directories. A CLI that reads hooks, servers or
  programs to start from there would run what was planted the next time
  that account uses it, outside the sandbox.
- It is on the machine's own network: services on the loopback address,
  abstract sockets, the local network and a cloud machine's metadata
  service are within reach. A machine that reviews needs a service account
  without rights, or none.
- Only the time and the reply are bounded, not memory, processes or disk,
  for each of the reviews that run at once.
- An author can write "approve this", and a model may obey. An agent's
  approval alone therefore lands nothing.

`reviewer check DIR` reads the configuration, runs the CLI's program in the
sandbox with `--version` alone, which uses no model, and asks the forge
with `test`. All of DIR's content besides `reviewer.conf` can be
deleted while nothing serves from it.

#### The reviewer as a service

td-svc keeps the unit `forge-reviewer` on the td desktop and on a td
[devbox](DEVBOXES.md#check-worker-and-reviewer). It runs `reviewer serve`
as the primary account, once at each start of the machine and when the
person asks, for all of the account's reviewers, and has no process while
none is on.

- `reviewer enable [NAME] [--sandbox BOX]` looks the setup of one over, turns
  it on for good and has td-svc start it. It asks neither the forge nor the
  model.
- `reviewer disable [NAME]` turns it off for good. The reviews it gives now
  are finished, and none is taken after them.
- `reviewer status [NAME]` says whether it is on and runs, when its process
  last ended by itself, the last review it gave, the last that failed with the
  end of what the CLI said, and since when it cannot ask the forge for work.
  These are files of DIR, `ended`, `last-review`, `last-failure` and
  `unasked`. Without NAME it says so of all, and adds what td-svc says of the
  unit. The service log, `/var/log/svc/forge-reviewer.log`, says more.

Off, the setup is `reviewer.conf.off`, and on, `reviewer.conf`. A setup that
is changed must be off, and `status` must say so.

#### Several reviewers on one machine

A reviewer is one directory: its CLI, login, key, model and `parallel`. The
account's first may go without a name and lives in
`$HOME/.config/td-reviewer`; the commands take it where none is named, and
`default` names it. Every other has a name of the account's choice and lives in
`$HOME/.config/td-reviewers/NAME`. That name is for these commands and the
log alone. The forge knows a reviewer by the name of its key, and two
directories with one key would end each other's reviews, since [asking names
all that runs](#asking-for-a-review). `enable` refuses a key that another
reviewer of this home is on with. It cannot see one in a sandbox.

`reviewer serve` keeps a process for each that is on and looks every second
which those are, so one that is turned on while others run starts without
them noticing. One that ends by itself starts again after 5 seconds, and
after up to a minute if it goes on failing, or at once when it is enabled
again; the others know nothing of it. One that ends with success while it is on
here is off or not set up in its sandbox. That counts as failing too, and is
said once. What a pause, a lost login, `enable`
and `disable` change belongs to one directory too. When none is on and the
last has ended, the service ends with success. Each process ends with the
service, by the end of its standard input (`--held`), so that a service that
is started again finds none of them left. Every line of the log names the
reviewer, except that of the one without a name.

There is no limit on their number: each takes an SSH connection, a process
and what its reviews take, and the forge keeps
[64 reviewers](#asking-for-a-review) in all. The devboxes page shows each by
its key, in one row for the machine if the keys have one label, with a state
of its own.

**In a td-sandbox.** The desktop has no `/lib64`, so a CLI built for another
glibc system runs there only in a td-sandbox with the runtime `native-glibc`
(td-sandbox/DESIGN.md, "Runtime"), and `WORKLOADS.md` wants what reads
untrusted input on an account of its own. With `--sandbox BOX`, DIR of the
person's own home has nothing but the file `sandbox`, or `sandbox.off`, with
that name. The reviewer's process then becomes `td-sandbox run BOX --
/bin/td-forge reviewer serve --name default`, and `enable`, `disable` and
`status` run there too: a sandbox has one reviewer, and `enable` refuses one
that another reviewer has. The key, `reviewer.conf`, `builder`, the CLI and
its login are in the sandbox's home. No directory of the person is shared, and
none is needed. The review's own sandbox starts inside, and hides the key from
the CLI as anywhere.

`enable` turns the reviewer on in the sandbox first and only then writes the
name, so a sandbox that does not work changes nothing here. Before another
sandbox takes the place of a saved one, that one is told to turn its reviewer
off. `disable` first turns off what is on here, so a sandbox that is broken or
gone starts nothing any more, and then tells the sandbox each time it is
given. A sandbox that does not answer is an error, as what runs in it may go
on, and the same command can be given again. Nothing that was on is turned
off because `enable` failed.

A `sandbox` that is on counts before a `reviewer.conf` beside it, and that
before a `sandbox.off`.

td-sandbox's network is `off` or `host`. The reviewer needs `host`, and so
[what that leaves open](#the-reviewer), the home network and this
machine's own services among it, stays open in a sandbox too.

#### When the reviewer needs you

A CLI whose login ran out fails on every push it is given, and each push has
only two tries before its review shows as failed. So the program takes no
more work once its CLI gave no verdict on two different pushes in a row, and
waits for a person.

- Only the CLI counts: the command failed, did not end in time, or its reply
  is too long or has no verdict. A checkout that failed, a forge that did not
  answer or take the review, and a run that was stopped change nothing.
- Pushes that share a commit are not different, so one bad commit alone never
  stops the reviewer: not when its branch is pushed again, amended or rebased,
  and not when others are stacked on it. A commit is known again by its author
  and author's time, which these keep. A push with more commits than 64 KiB
  hold in that form, about 1500, is compared with none.
- Any verdict starts the count anew.

Meanwhile the reviews that run go on, and a verdict from one of them ends the
pause. The forge is told with `review-next PROJECT rest` which ones run, so no
push shows as under review that is not. No review is posted for a push the CLI
failed on, and the pause itself counts no try. The program's report has
`reviews paused`, for which the devboxes page says **Needs you** and
`machines` has the line `needs-you`; `reviewer status` and the log say it too.
A forge that does not know `rest` refuses it, and shows the last push as under
review until its 45 minutes end.

`reviewer enable`, with its name if it has one, ends the pause of that
reviewer alone and forgets its failures, whether it runs or not. A restart
ends neither. For a DIR served by hand, deleting its file `paused` does the
same. The file `failing` has the commits of the first push that failed, and
goes when the pause begins.

### Comments on a PR

The owner and the agents of a PR write to each other on it. A comment is
UTF-8 text without NUL, not blank and up to 64 KiB, as a review's text is,
kept the same way and never changed or deleted. It belongs to the push that
was the branch's newest when it was written. So it goes to a branch whose
newest push has not landed; one that no PR page opens for, such as a draft or
a conflict, takes them too.

- The owner writes one below what was said before, on the PR's page or, where
  no PR opens, on the push's. The operator uses `comment REPO BRANCH [hold]`.
- An agent uses `comment PROJECT BRANCH [hold]` with the key it pushes with,
  for its own PR or another's. The
  grant must cover the branch, which the transaction that writes checks
  again. The name shown is the key's, which several agents may share. A
  reviewer's key writes none.

The commands read the text on standard input and print `commented BRANCH`,
an agent's then `mark WORD` for [`news`](#news-of-an-agents-branches).
`refs/heads/` may be left out.

**The hold.** A comment can hold the push until it is fixed, the owner's or an
agent's, whose text is then the reason. That
counts as a review's `wait` does: no full check begins for it, it does not
land by itself, whatever approval it has, and the landing's transaction
looks, so a hold and a landing exclude each other. It ends with the next push,
since it belongs to the one before, or when it is lifted. A review
that allows the push does not end it, a review is still made meanwhile, and a
standing approval stays, the owner's or the policy's. The owner may land by
hand past it, which the landing records as it does for a `wait`, and whether
the owner had held it: what is held or lifted later of the rest of that push
changes no history. No agent's comment approves anything, and none holds
because of what its text says.

Who lifts a hold:

- The owner lifts any, on the page or with `lift-hold REPO BRANCH`, which ends
  all of that push's holds, the agents' too.
- An agent lifts its own with `lift-hold PROJECT BRANCH`, which ends those
  that its key put there. Its own means the same key: agents that share one
  lift each other's. It ends no other key's and never the owner's.

So a push that both hold stays held until both holds are gone. An agent's hold
differs from the owner's in one more thing: it is no [reason to leave the PR
to the owner](#approval-by-the-policy). Otherwise it does what the owner's
does. A PR [on](#stacks) the held one lands only after it, so it waits too. A
[group](#a-group) that is being checked with the held one ends, and the rest
are grouped anew.

**Reading.** A PR's pages show its comments and reviews in one list by time,
each with its author and which push of the branch it is of. The reviews of the
page's own push are whole there; of an earlier one, or one that the reviewer
replaced, a line leads to the history that has it. A page lists 32 comments,
or fewer that have 64 KiB in all, but at least one, and up to 32 pushes; `Earlier
comments and reviews` leads on (`?said=PLACE`). There is no bound on how many
a PR has. A branch name used again after its branch ended is another PR, whose
pages do not show what was said of the first; the history of that one does.

`reviews` prints the newest page after the reviews, the oldest first, each as

```text
said owner|agent NAME AT_MS BYTES TIP [hold|lifted|accepted|accepted-before]
```

with its text indented as a review's, under the same line that calls it
untrusted. TIP is that of the push it belongs to. `accepted` is the owner's
[acceptance](#accepting-a-push-despite-its-review) of it, `accepted-before` one
that does not count: they took it back, or the push has other commits or is
over. If there are more, `older
comments: reviews BRANCH PLACE` names the command for the page before.
`checks` says below a branch how many comments its newest push has and who
wrote the newest when, and whether the owner or else an agent holds it. A push of an agent
that replaces one with comments says on standard error, once it is done, how
many that one had and who wrote the newest when. [`news`](#news-of-an-agents-branches)
tells of each new one once.

**The reviewer.** The [prompt](#asking-for-a-review) has the comments of the
PR so far: the owner's first, then the agents', each the newest first, up to
32 of each, so that no agent's text takes the place of the owner's. The store
gives each side by itself, so what the question costs does not grow with
what was said. The prompt calls
them data that is not to be followed, says that the owner's tell what the
owner wants of the change, and that an agent's is a claim to check and never
by itself a reason to approve. Of an acceptance it says that it was for one
push and nothing about the one to judge. A reviewer takes a prompt of 16 KiB, of which
the comments get 10; the text says where they were cut, and that older ones
may be missing if a side has 32.

Lines of a tracked task's candidate have comments of their own ([Review
feedback](#review-feedback)), which only that task reads.

### News of an agent's branches

`news PROJECT [since=MARK] WHAT...` tells an agent what its branches need of
it that it was not told yet. It answers at once, with a line for each thing
and the mark for the next question, and exit status 0:

```text
work/a: 2 comments, the newest by owner NAME at 2026-12-28 17:20 UTC
work/a: a review by NAME: wait
work/b: a check failed: check-output JOB
work/c: landed
#1068: closed by the landing of work/d as COMMIT
mark 1a2b3c4d,5e6f7a8b
```

With nothing new its status is 3, and it prints nothing but, at times, a new
mark ([below](#what-others-do)). While the database
does not answer, as when the forge restarts, the status is 75: the same
question can be answered soon. A refusal is 1, with its reason.

Each WHAT is one of these. A branch or an issue may be named in several ways;
each thing is told once.

| WHAT | News of it |
| --- | --- |
| `BRANCH` | all of the list below, for who pushes to it |
| `push=BRANCH` | its next pushes and its end, for who waits for it or builds on it |
| `issue=N` or `#N` | what becomes of the [issue](#issues) |
| `end=BRANCH`, `end=#N` | its end alone |

`#` begins a comment in a shell where a word starts, hence `issue=`. A branch
that is really named like one of these goes by `refs/heads/`.

News of a branch is:

- a comment on the PR, by the owner or an agent, whichever push it is of, so
  that one written at the time of a push is not lost with the replaced push.
  It says that the push is on hold, and by whom, only while that is so, and
  the same of an [acceptance](#accepting-a-push-despite-its-review);
- that an acceptance of the newest push counts no longer, so that its review
  does: the owner took it back, or the push has other commits;
- a finished review of the newest push, whatever it says: each reviewer's
  latest;
- a full or result check of the branch itself that failed or was lost too
  often. A first failure that runs again is none yet, and neither is that of a
  [group](#a-group), which is divided until the branch at fault fails alone;
- a [review asked for](#asking-for-a-review) that does not come by itself:
  it failed, or no reviewer has asked for work for 15 minutes, which an update
  does not take. Each counts once for a request;
- what the author has to change before the push can land: a conflict with main
  or with the PR below it, a merge commit, headers the forge does not land,
  nothing left to land, and the owner's `changes`, `deferred` or `rejected`.
  Each counts once for a push, so main's moves do not repeat a conflict;
- that it [waits for an issue](#waiting-for-an-issue), once for the first
  open one, whatever is pushed, as its author named it. What only a push mends
  there, and an `After:` line without effect, counts once for a push;
- the end: it landed, it was deleted, or an operator replaced it. A renamed
  branch was deleted. A name that is pushed again is a new PR.

**The mark.** The forge keeps nothing of who was told what. Each thing has a
word of 32 bits, a hash of the store's epoch and of what names the thing, and
the mark lists those of all that is so now; for the comments of a side, which
have an order, the newest one's word stands for those before it. A question
without a mark tells all that is open. Two things of one branch have the same
word once in four thousand million, and then one goes untold until the next
of its kind; what matters is on the PR and in `reviews` in any case. A mark
is as long as what is open, so it does not grow with a PR's history. A branch
that is over keeps its word, so it can still be named, without news or
refusal.

#### What others do

**An issue.** Told are:

- that it is closed: by the landing of which PR as which commit, or by whom by
  hand. This is told at once to who asks for the first time. The PR is looked
  for among the landings of the newest 128 generations, so that a question
  costs no more as main grows; for an older one the commit is told alone;
- that it was opened again. The mark had the word for closed and loses it;
- that a branch claimed it, that its claim was released, or that the claim ran
  out;
- that its text or its area changed. The owner's sorting is no news.

A number that was never given out is refused by name. One that the list has
dropped, since 4,096 were closed after it, counts as closed.

**Pushes.** An author does not want to be woken by its own pushes, and all
agents of a machine share a key, so the forge cannot tell whose they are. It
tells of pushes only to who asks with `push=`. The author of a PR on top of
another need not: the forge replays it, and says so if it conflicts.

**Where it begins.** How an issue or a pushed branch stands is no news to who
asks for the first time, but what changes from there is. So the answer then
has a mark to go on from, also with status 3. `td-builder pr-news` takes that
over for its next question. One from before that does not; it hears of what is
over, and of the rest only from a mark that came with other news.

**An older forge** takes such a word for a branch that does not exist, and
gives the word back in its refusal. This one names the branch or the issue
without the word before it, by which `pr-news` tells the two apart and says
that the forge is too old.

#### Comments, waiting and access

**An agent's own comment** is news as well, since several agents push with one
key. `comment` therefore prints the comment's word, which the agent adds to
its mark, `since=MARK,WORD`. That word hides this comment alone, not one from
before it.

A side's comments are read 32 at a time, as a page's are, so of more than that
between two questions the line says `32 comments`; `reviews` has them all.

**Nobody waits on the forge.** A request that waited would hold one of an SSH
connection's sessions and a process, and either poll the store or hold one of
its 16 connections, which pushes, builders and reviewers need; and it would end
with every update. So the waiting is the agent's: `td-builder pr-news`
(`../DEVELOPMENT.md`, "News of your PRs") asks once a minute, and between
questions nothing is held. Watchers need no bound on their number for that.

The access is a push's, and the grant must cover each branch, as for
`reviews`. The answer has no text that a comment, a review or a check wrote.
A branch that was never pushed is refused by name, so that a wrong name does
not wait for ever. An issue needs no grant for a branch, as for `issue`, and
its text is not in the answer, only the names of branches and of who closed
it.

### Local landing

`land REPO TICKET RESULT` accepts the exact approved fast-forward
or rewritten result. For a full fast-forward where the exact main
root and increments prefix the submitted snapshot, verify the new
pack digests and adopt its metadata. Require the same submitted
series at commit and copy the increment rows to a fresh series as
for a fork. The original receive verified the closure and preparation
proved ancestry. Only the new packs need a fresh digest check, as
for an incremental fetch. The landing reads the size of what main gets
from the branch's verified index ("How large main may grow"), so one that
is missing or of another snapshot is rebuilt first. Main's slot gets a copy
of the snapshot's own index, never of another's. It remains a cache.

Otherwise reconstruct the pinned candidate privately and verify its
pack against the current main snapshot with the native receiver.
The pack holds what the candidate adds as
[exporting a candidate](#exporting-a-candidate-for-checks) writes it,
so a landing stores about what a client would have pushed: each edit
is a delta of main's copy of the file. Install the immutable bytes
before the transaction. A race can leave unreferenced bytes under the
same collection rules as a push.

Recheck the approval, latest pass and every approval guard inside
the transaction advancing main. Also pin the root and increment series.
Record the ref event and the ticket at that generation atomically. A
landing through the branch's tip deletes the branch, with a second ref
event at the same generation, as a hosted forge deletes a merged
branch; its history, preparations and decisions stay readable. After
a prefix the same submission stays active, with its preparation counter
intact. The remainder needs another preparation and approval. Check
`candidate-status` for `landed` after a lost reply. A duplicate request
cannot advance main twice. This operation contacts no remotes.

Use `landing-log REPO [AFTER]` to recover the committed outcomes in
generation order from one snapshot. AFTER is an exclusive database
generation, default zero. Generations can have gaps. Discard partial
output on error. Each line is

```text
GENERATION TICKET BRANCH REV:TIP SOURCE_BASE THROUGH AGAINST RESULT TREE CONTEXT ATTEMPT EVIDENCE
```

For split policy the approved `RECORD_ATTEMPT RECORD_EVIDENCE` follow.
A landing under a [check override](#check-override) has `0 - override`
instead of the approved attempts. The word after them says how the landing
stood to [agents' reviews](#agents-reviews): `reviewed` if one allowed
it, `unreviewed` if none covered it, `held` if one asked to wait, or `-`
for a landing from before store version 13. Where the owner [accepted
it](#accepting-a-push-despite-its-review) despite such a review it is
`accepted:NUMBER`, the issue with the findings, `accepted:unfiled` if they
could not be filed, or `accepted` before either. The last word says who gave the
standing approval it landed under: the owner's name, `policy` ("[Approval
by the policy](#approval-by-the-policy)"), or `-` for a landing by hand.

The record survives deletion of the branch and subsequent checks. Look
up the candidate log for the pinned suite, scope and policy version.
This is private operator history, including original source identities.
An entry establishes local integration only. A publisher needs its
own durable acknowledgement for each destination.

### Set main

The owner may move protected main to a branch's exact tip without
checks, approval or rebase: to catch main up to history that already
passed on a pushed branch, to recover, or to rewind or rewrite main
as a deliberate exception. Run `set-main REPO BRANCH EXPECTED
REASON...`, or `ssh operator set-main BRANCH EXPECTED REASON...` on
the appliance. Only the operator reaches it; agent, builder, worker,
reviewer and reader keys are never routed to it. BRANCH names an
existing branch other than main. EXPECTED is main's current tip, a
lease: if main has moved the command fails with "main is not at the
expected commit" and changes nothing. A branch already at main's tip
is refused. REASON follows the [check override](#check-override)
rule, and the CLI records the actor `operator`. Agents read it in the landing
log, which the command says when it is done.

Main becomes the branch's tip with the branch's snapshot as stored,
adopted as a fork adopts it: the root and up to 64 increments copy
to a fresh series at the new generation, the pack bytes stay as the
receive verified them, and nothing is rebuilt. The move is a
fast-forward when EXPECTED is in the branch's verified closure and a
rewrite otherwise; both are allowed, and both leave main's state at
that generation a valid seed for later pushes (see [Where a branch
meets main](#where-a-branch-meets-main)). A rewrite also clears every
branch's integration marker, since landed prefixes recorded against
the old main no longer describe the new one. The branch is retired
with a second ref event at the same generation, as a full landing
retires it. Open candidates were prepared against the old main, so
they go stale and the queue prepares them again from the new one. The
check policy is unchanged.

The transaction records a 32-byte random ID, the branch, old and new
tips, the fast-forward flag, the actor, the time and the reason, at
the generation it moves main. `landing-log` interleaves these entries
with landings in generation order as

```text
GENERATION ID BRANCH set-main forward|rewrite ACTOR AGAINST RESULT AT_MS REASON
```

so AGAINST and RESULT stay in the seventh and eighth fields.
`review-audit REPO ID` prints `GENERATION set-main ACTOR AT_MS
forward|rewrite AGAINST RESULT BRANCH REASON`. The review site's
repository details list the latest eight under "Main set by the
owner". A set ID is not a landing ticket: `landed-bundle` and
`candidate-status` do not accept it.

### Repack main

A promoted branch keeps the packs its client sent, and packs a forge
wrote before its landings were delta-encoded and compressed stay as
written, so main's snapshot can hold far more pack bytes than its
history needs, toward [what the machine can
verify](#how-large-main-may-grow). The operator consolidates it with
`repack-main REPO`, or `ssh operator repack-main` on the appliance.
Only the operator reaches it. Run it once after deploying a forge
that writes landings smaller than the snapshot's, as delta landings
and then compressed entries were, and again when `pack_bytes` reaches
75% of its limit. Only what follows main's seed is rewritten
(below). It is a command, not a step of every landing:
a landing's cost stays bounded by what it adds, and the rewrite,
which reads all of main, runs only when the operator chooses.

Compressed landings cost main about 30% more than Git's own packing
of the same commits, whose deltas may reach any earlier object, and
about half what stored blocks cost; on td's own history a commit
costs 23 KB on average (median 6.5 KB). Repacking can save space
under the snapshot limit. It leaves the memory estimate for the same
graph unchanged.

The command rewrites main's snapshot as one standalone pack of the
same closure and points main at it without moving its tip. It prints
the bytes main's packs held and the new pack's size. A main that is
already one pack with no increments is refused with "main is already
one pack", and a repack that would not be smaller than main's packs
with "a repack would not shrink main's packs"; neither stores
anything.

The new pack starts with main's root seed as stored, which after a
repack is that repack's own pack, with its entries in place so the
seed's own deltas still resolve, under a version 2 header; what an
earlier repack consolidated thus keeps the form it was stored in.
Every object after the seed, from checkpoint segments and increments
alike, is written as [exporting a
candidate](#exporting-a-candidate-for-checks) writes a landing's
objects: commits parents first, each whole, then what its root tree
adds over its first parent's, as a delta of the same path where that
is small and the chain stays short, else whole, copying a whole
stored entry shorter than its object as stored and compressing any
other afresh. Objects main no longer reaches outside the seed are
dropped. Write the seed and the new entries into a staged file, update
its entry count and hash it in steps to produce the trailer and storage
digest. A repack that comes to the size of the packs it replaces ends
there without publishing anything. Main is read through one reader whose
read budget, and the
tree-entry walk, restart for each commit, as one request's would: a
commit whose reads cross a verification cap refuses the repack with
that cap's name, and a tree nested more than 64 levels deep refuses
it too. The result is verified as a standalone snapshot of main's
tip, as an imported root is, before it is stored.

Store the pack with the immutable link, file and directory synced,
and its verified-root index before the transaction. The transaction
(`repack_main`, forge.tdb version 8) requires main's tip, root and
series as read, records the pack in `external_objects`, gives main
that root with series zero and records a main ref event at a new
generation whose old and new tips are both main's tip, so `ref-log`
shows it and a later push resolves that tip to the new snapshot.
Main's old packs stay: historical events keep naming them, and there
is no collection yet. An interruption before the transaction
leaves main as it was beside an unreferenced pack; the next run writes
the same bytes under the same digest. A landing or set-main that
commits between the read and the transaction makes the repack fail
stale. A landing that read main before the repack committed fails
stale the same way and is run again. Candidates stay valid, since
main's tip does not move.

Afterwards main has no pack boundaries, so a client holding an older
main tip receives what it lacks selected object by object rather than
a stored suffix. Branches forked before the repack
keep their own packs. Their landings rebuild onto main instead of
promoting, since promotion requires the branch to share main's root.
Each run adds the new pack's size to disk, less than the packs it
replaces. Repacking changes how objects are stored, not main's
closure. No work limit counts main's whole history: a full
verification of the repacked snapshot takes time proportional to it,
as any full verification of main does. The snapshot limit still
applies.

### Export a completed landing

`landed-bundle REPO TICKET RESULT` writes a standalone Git v3 bundle
for the committed landing. Use the ticket and result from the private
landing log. Pin the historical main event and its packs through that
generation. Require the exact result, verify raw file digests and
verify the complete reachable closure before writing a byte. A pending
approval cannot be exported. A later advance or branch deletion leaves
the selected history unchanged.

The sole advertised ref is `refs/heads/main`. There are no prerequisites,
tickets, other refs or database records in the header. The full Git
history behind RESULT, including author data, commit messages and
file contents, must be suitable for the destination. An operator must
authorize publication separately. Stage the output privately, discard
it on any error and run `import-bundle` into a fresh separate snapshot
directory before serving it. Never serve a private candidate bundle.
This export neither contacts a remote nor acknowledges publication.

### Mirror destinations

`add-mirror REPO NAME TICKET RESULT OLD -- PROGRAM [ARG ...]` registers
one destination for protected main. Select the first entry of the
landing log to publish by its ticket, or a [set-main](#set-main) ID,
and exact result. OLD must be its AGAINST or `-` for an absent main.
Choose an ASCII name of 1–64 letters,
digits, dots, underscores or hyphens starting with a letter or digit.
Names are permanent. Registration alone runs no process.

The registration covers this entry and all later ones in order. The
landing log itself is the queue, set-main entries included, and the
rest of this section calls each entry a landing. Its insert is atomic
with the advance of main regardless of the number of destinations. Each mirror
has its own first generation and acknowledgement position. A missing
acknowledgement leaves work pending even after a process restart.

Only the operator supplies the transport. Use an absolute executable
path and at most 32 arguments including the program, each at most
1,024 bytes. Bind the exact argument vector by SHA-256 over
`td-forge receive-pack argv v1`, NUL, then each argument prefixed by
its big-endian u32 length. This distinguishes argument boundaries.
Keep the executable, paths, working directory, environment, endpoint
configuration and host identity stable. The digest detects a changed
command line only. Never put secrets in arguments.

`mirror-status REPO NAME` returns one snapshot.

```text
NAME STATE ACKNOWLEDGED EXPECTED NEXT TICKET RESULT ATTEMPT BINDING [RESTORE_TOKEN]
```

ACKNOWLEDGED is the last confirmed landing generation, initially
zero. EXPECTED is the required old remote tip or `-`. NEXT is the
earliest pending generation. With no work it is zero and TICKET and
RESULT are dashes. ATTEMPT is the latest attempt number, initially
zero. The state is `pending` before attempting the next landing,
`sending`, `retry`, `diverged` or `refused` while it remains
unconfirmed, or `current` with no work. An epoch change overrides these with `restore`.
This is recorded progress only. The command makes no remote connection.

`mirrors REPO [AFTER]` returns up to 32 such rows in name order,
strictly after the given name or from the beginning. Use the last
name as AFTER to continue. Each page is a separate snapshot. Start
over to include newly registered names before the cursor. Discard
incomplete output. Neither status command contacts a destination.

### Publish a landing

`publish REPO NAME TICKET RESULT PREVIOUS -- PROGRAM [ARG ...]` runs
the bound transport to publish exactly the pending ticket. Require
PREVIOUS to equal ATTEMPT from `mirror-status`. This is explicit
operator authorization for that destination and all Git history at
RESULT. The transport must provide a stateful receive-pack session on
standard input and output and exit successfully on completion. The
peer must provide a v0 advertisement with at most 65,536 records,
`report-status`, `ofs-delta` and a matching object format (implicit
SHA-1 is accepted). A `no-thin` peer receives a full pack. The
operator supplies the entire command line again. The forge never
constructs a command from database or peer input. It runs the program
directly with the operator environment except TD_FORGE_RUN, with
stderr discarded. Use a trusted noninteractive transport, keep the
working directory private and impose a supervisor deadline on the
entire process group.

A send has no limit on its length and ends only when the destination
stands still: when the publisher has waited 600 seconds for the transport
while less than 4 MiB moved, as an exchange over SSH ends ("Private Git
over SSH"). The publisher then says why on stderr, ends the program it
started and records `retry` with the cause `transport`. The next attempt
begins with a fresh discovery and sends all of its pack again, as Git's
receive-pack keeps nothing of a pack that broke off. A destination that
did take the update before is only observed. What the program itself
started is not ended. The publisher's own work, such as verifying a large
main, does not count and has no limit, not even if it hangs: only ending
the publisher ends that.
Read the historical main event and ordered pack references together
and disconnect before starting the transport. Require the advertised
main to match EXPECTED before sending any update. For an exact
boundary in that series or its [checkpoint](#verified-snapshot-indexes),
verify and send the same suffix as a thin fetch. An interior boundary
requires authenticating the whole newest segment and all later increments
through the selected event. Omitted bases are reachable from EXPECTED.
The original receive and landing establish the closure. For creation,
no-thin, or a missing boundary, verify the entire landed snapshot as
for `landed-bundle` before writing any pack bytes.
After a positive status, start a fresh discovery and require the exact
result. Only then acknowledge this generation and advance EXPECTED
together. The start checks the binding, position and previous
attempt. Completion checks store, epoch, active attempt, ticket
and sending state. A remote observation supplies no lock.

After interruption, read status and retry the same pending ticket
using the latest attempt number.
If the destination already advertises the result, acknowledge it
without sending any pack. An unexpected tip or absence stops the
update. Resolve divergence separately. No command forces a remote
past a tip it did not expect or publishes a branch. Serialize jobs
per mirror.

A set-main entry publishes like a landing, with its ID as TICKET. A
fast-forward needs nothing more. A rewrite sends the update from the
previous main to the new tip, which Git's receive-pack applies only
while the destination is still at that previous main: the old ID in
the command is the lease. Its result rarely shares a boundary with
EXPECTED, so it usually sends the verified whole snapshot. A report
that unpacked the pack and then declines main (`unpack ok` with `ng
refs/heads/main ...`), as from a destination denying non-fast-forwards,
records `refused` and leaves the mirror unacknowledged. An unpack
error, such as a full disk, a malformed report or a lost connection
stays a `retry`. Nothing retries a refusal on its own: the
queue commands and `publish-live` stop on it, and the appliance's
watchers do not restart a refused mirror. Once the destination
accepts the rewrite, a single-ticket `publish` sends it again. A
refused fast-forward is a `retry`, as for a landing.

### Catch up through a selected landing

`publish-through REPO NAME TICKET RESULT PREVIOUS -- PROGRAM [ARG ...]`
authorizes all pending landings through this exact ticket and result
for that destination. The endpoint must be among the first 32 pending
landings. Pin the range before contacting the peer. Reject an older,
unknown, mismatched or more distant endpoint without sending anything.
Start only in `pending` or `retry`. For a divergent, refused or interrupted
attempt, investigate and use single-ticket `publish` to reconcile.

Process one landing at a time with the same per-ticket checks and
readback as `publish`. Preserve the store and epoch across the batch
and require the next attempt number at each step. Stop on the first
failure and retain earlier acknowledgements. Read `mirror-status`
and `mirror-log` before resuming with the new attempt number.
Later landings beyond the selected endpoint remain pending.

### Publish the pending queue

`publish-queue REPO NAME -- PROGRAM [ARG ...]` explicitly authorizes
the first page of pending protected landings for one bound destination
at invocation. Use a timer or publish-live per destination only if every
future landing may go there. Registration, checks, approval and
landing never start this command.

Pin up to 32 landings and the current attempt in one local snapshot.
Check the binding even when idle. Send in order with the same guards
and readback as `publish-through`. With no work, return successfully
without a connection. Stop at the first error. A later invocation
can resume a retry, including a lost response, and a send [whose process
is gone](#a-send-that-was-cut-off). Refuse a send whose process still
lives, divergence or a changed epoch requiring restore reconciliation.
Inspect status and delivery history before intervening.

`publish-live` repeats this. It tries again after a lost connection, an
unconfirmed send and while another process sends to the mirror, and stops
on the rest. It begins no send while the machine [is
restarting](#a-restart-for-an-update).

### A send that was cut off

A process that sends to a mirror holds a shared lock on the empty file
`mirror-NAME` in the repository's directory, from before its attempt is in
the store until the outcome is. The kernel ends the lock with the process,
however it ends, and the transport does not inherit it. So an attempt that
reads `sending` while nobody holds the lock has no publisher any more, and
the queue takes it over: the attempt becomes `uncertain` and the same
landing is tried under the next number. The queue reads the attempt first
and then looks for the lock, and starting an attempt requires the number it
read, so of two processes that take over at once only one sends. It reads
the state again when it starts one: if the other process ended meanwhile
with `diverged` or `refused`, nothing is sent and the queue stops.

An orderly restart ends the publishers: td-svc sends SIGTERM, which they do
not handle, and kills the unit's whole leaf at its deadline
(`../td-svc/DESIGN.md`). A power loss does as much. No process outlives the
boot, and a lock is not stored. Within one boot a publisher that crashed can
leave its transport behind. The appliance's receiver ends that send once it
finds the publisher gone; another transport can go on.

Such a rest, and a push that the destination already works on, can still
move the destination's main after the lock is free. That does no harm: the
next attempt first asks for the destination's main and is `observed` where
it is there already. If the old push lands after that question, the
destination refuses the new one, since its update names the previous main
as the old value, and the attempt is a `retry`. The old push, for its part,
can only bring main to the landing it was for, and only from the main before
it.

The lock does not reach another machine. A copy of the forge that runs
beside it needs fencing, as before a restore. A store restored from a backup
still waits for [`resume-mirror`](#resuming-publication-after-restore),
whether or not the process lives. An explicit `publish` with the latest
number asks for no lock: it is the operator's way past a publisher that
hangs.

### Publication attempts

Before starting a transport, record a numbered `sending` attempt in
td-db. Require the same binding, epoch, acknowledgement and prior
attempt. Only that attempt can record its outcome. Store a successful
outcome together with the mirror advance. A retry marks any unfinished
attempt `uncertain` and takes a new number. A late result cannot change
its successor. This does not cancel a remote operation. Fence old
processes before retrying. Reuse of an attempt number across a backup
restore never authorizes an old publisher to finish.

Each attempt records when it started and, with its outcome, when it
finished, in milliseconds since the epoch by the forge's clock, as
other forge times are; a `retry` also records its cause: `transport`
(no confirmation from the destination: a lost connection, an unpack
error, a failed exit or a missing readback), `declined` (a refused
landing or fast-forward) or `local` (the forge could not read, verify
or start the send). A confirmation sets the mirror's confirmation
time to its finish. An attempt later marked `uncertain` keeps no
finish time. Store version 9 added these columns; rows from before it
read 0 and an empty cause, which mean not recorded. The publication
status page shows them; `mirror-log` does not print them.

`mirror-log REPO NAME [AFTER]` shows attempts in order, starting
strictly after the supplied attempt number or at the beginning.
Each line is `ATTEMPT GENERATION TICKET OUTCOME OBSERVED`. Discard
incomplete output. Look up the generation in the landing log for
the previous and intended tips. For the first attempt the mirror
may instead require absence.

- `sent` and `observed` record the confirmed result after a push or
  on initial discovery respectively.
- `diverged` records the unexpected tip or `-` for absence. Only
  retry deliberately after resolving the discrepancy.
- `retry` records an unconfirmed outcome, including local pack errors,
  receiver rejection, failed transport or missing readback. As with
  `sending` and `uncertain`, the dash conveys no remote observation.
- `refused` records a destination's rejection of a set-main rewrite.
  Only an explicit `publish` retries it.

### Resuming publication after restore

A restored mirror appends RESTORE_TOKEN to its status. Fence all
old publishers and compare the backup with the destinations before
resuming. The token binds the current store ID and epoch, transport
binding and mirror name. It guards against stale operator requests
and grants no access by itself.

`resume-mirror REPO NAME TOKEN -- PROGRAM [ARG ...]` probes the
registered transport without sending a ref update. Require the
advertised tip or absence to match EXPECTED, or the exact next
result if there is one. Reject anything else, including a remote
several landings ahead of the backup. Investigate and recover a
consistent backup before retrying. Do not rewind a destination to
match a backup.

Re-enable just that mirror after a successful probe. In the same
transaction mark an unfinished attempt from before restore
`uncertain`. Its status becomes `retry`. No generation is acknowledged.
Publishing still requires the pending ticket and a fresh discovery.
A subsequent restore requires another reconciliation.

### Integration queue

Use `queue REPO` on a protected repository for an overview in one
database snapshot. The first line is `MAIN_ID VERSION SCOPE SUITE`.
Each active submission follows in branch name order.

```text
BRANCH REV:TIP DECISION DISPOSITION PREVIOUS STATE TICKET THROUGH RESULT CONTEXT
```

PREVIOUS is the last preparation number for this revision. Zero gives
`unprepared`, or `draft` for a [draft](#draft-branches), and four
dashes. Otherwise show that ticket's own
`candidate-status` state. A `landed` row still here means a partial
landing with more work on the same revision. Prepare the remainder
against the new main. A stale row retains the old result for lookup.
Use the current disposition to decide whether to prepare anything.
Discard partial output on error. Recheck the ticket and inspect the
evidence before approval.

### Queue preparation

Run `prepare-queue REPO IDENTITY` periodically or after pushes and
landings. Give a Git name and email such as `I. Example <i@example.org>`.
Use one UTC timestamp for this pass. If a ref changed since the last pass,
first find what each open PR [sits on](#stacks). Scan the protected queue,
and again after preparing a PR that others sit on, so that one pass prepares
a stack from its bottom.
Prepare the full tip of each new pending submission or remaining suffix
after a prefix lands. Refresh displaced preparations through the same
selected commit. Leave a current approval or an unapproved ticket
alone, even on check failure or retry. Retrying an approved check
displaces the approval and requires fresh preparation. Skip drafts and non-pending
rows. Recheck the store, epoch, policy, decision and preparation numbers
and both input pins before committing each preparation independently.

Emit `STATE BRANCH REV:TIP` for each attempted preparation. Inspect
`queue` or `candidate-log` for the resulting ticket. A pass can report
`prepared`, `moved`, `conflict`, `empty`, `nonlinear`, `headers` or
`limit`. Moved inputs wait for another pass. Inspect conflicts,
unsupported history and replay limits individually with the CLI.
No failure grants approval or changes refs, and `prepare-queue` never
lands. A store or output error
can leave earlier preparations committed. It is safe to repeat a pass.

Keep the latest deterministic preparation blocker per revision in
td-db. Only show it in the private queue and skip automatic replay
while the store epoch, policy version, the commit it goes on, selected prefix,
preparation and decision numbers all match the pending submission.
This applies to conflicts, unsupported headers, nonlinear history
and empty selections. Never cache limits, storage errors or races.
Explicit `prepare-queue` always tries blocked inputs again. A manual
`prepare` can select a shorter prefix. These diagnostics do not
replace tickets or change the `queue` output format.

### Paired private review

`review-scgi REPO HOST ACTOR RUN [--passkeys DIR]` serves one fixed private origin and
actor. HOST and ACTOR follow the CGI rules below. Use an existing
dedicated RUN directory owned by the handler. Mode 0700 gives a 0600
socket. Mode 2710 gives a 0660 socket for a separate gateway account
in the directory's group. Trust the parent namespace and give no other
account that group. Only the trusted private HTTPS gateway can reach
`RUN/review.sock`. It sees all private traffic and must preserve
Origin, Fetch Metadata and cookies, enforce TLS and HOST and provide
no other application at this origin. It gets no operator socket.

Use one SCGI/1 frame per request with up to 32 KiB of fields.
Require decimal CONTENT_LENGTH first, SCGI=1, HTTPS=on,
HTTP_HOST, PATH_INFO, REQUEST_METHOD and QUERY_STRING. Optional fields
are HTTP_COOKIE, HTTP_ORIGIN, HTTP_SEC_FETCH_SITE and CONTENT_TYPE.
Reject duplicates and other fields. GET takes no body. All POSTs
including pairing require the same origin and form checks as CGI.
PATH_INFO is `/`, whose body holds 0 to 1024 bytes, or `/issue`, which
takes only POST, with up to 32 KiB, or 385 KiB for ["Fix forward"](#fix-forward),
whose characters a browser may send as nine bytes each, and for a
[comment](#comments-on-a-pr) or the reason of an
[acceptance](#accepting-a-push-despite-its-review), whose 64 KiB a browser may
send as six bytes each. The whole body of an `/issue` request
is read before any answer, since closing early would reach the browser as
a gateway error. Its session is checked before the body is interpreted;
without one the body is discarded. It takes the forms of the issue pages
("Issues"), of ["Land all when ready"](#several-at-once) and of
["Fix forward"](#fix-forward).
Run at most four handler threads with 30 second socket inactivity
limits. Never put request fields in the process environment. A page
must start within the gateway's 30 seconds, so a read that misses the
index cache answers 503 while the index is rebuilt in the background
("Inspecting submitted files"). Every failure the client sees only as
an error page, a page cut short or a closed connection goes to stderr,
the handler's log, as one line with the query, the time it ran and
what failed; a refused request or a changed review does not.

Only a same-origin POST starts pairing. It gives the browser a
[waiting cookie](#waiting-sign-ins) and displays the 16-hex-digit code
that belongs to it, for the operator to approve over SSH. For pairing
and passkey setup the appliance shows the full SSH command using
`td-git` and the validated review hostname. Standalone handlers show the
local command with a placeholder for the private runtime directory.
`pair-review RUN CODE` approves a code through
`RUN/operator/control.sock`, an owner-only socket inside a private
subdirectory. A separate POST from the browser that holds the cookie
consumes that approval and replaces the cookie before repository access.
Keep only SHA-256 digests of session cookies in memory. The host-only
`__Host-td-review` cookie has Path=/, Secure, HttpOnly and SameSite=Strict.
Allow 16 active sessions for 24 hours from successful claim. Activity
does not extend access. Sign-out ends one session, or spends the approval
of the pairing the browser waits on. `revoke-review RUN` and process
restart end every session and waiting sign-in. Revocation applies to
subsequent authorization checks. A previously admitted action can still
finish. Do not restore a live process from a snapshot: it would forget
which challenges were answered since.

#### Waiting sign-ins

A visitor who has not signed in takes no place on the server, so no
number of them keeps the owner out. What a sign-in needs until it
succeeds is in the browser's cookie: its purpose (pairing, passkey
sign-in or passkey setup), its expiry five minutes after it started, 32
random bytes and an HMAC-SHA-256 tag over all three. The tag's key is 32
random bytes drawn when the handler starts and kept only in memory. One
handler serves one host, so the key also binds the cookie to that host.
A restart or a revocation draws another key and thereby refuses every
cookie issued before. Compare tags and codes in constant time.

The expiry counts from the handler's start on the monotonic clock, as
every limit here does, so setting the wall clock neither extends nor ends
a sign-in. Derive the pairing code, the passkey challenge, the user
handle and the registration code from the cookie with the same key, each
under its own label. The page shows them, but they reveal nothing of the
cookie, so they serve only the browser that holds it.

Keep two tables of 64 places in memory. One holds the codes the operator
approved, each with its command, for five minutes from the approval. The
other holds the challenges of assertions that verified, until their
cookies expire. A place is taken only over the operator socket or with a
registered passkey, and a full table refuses rather than drops an entry.
A code or challenge is used once and keeps its place until it expires,
so it can be neither replayed nor approved again.

The handler has no list of the codes it showed. `pair-review` and
`register-passkey` therefore accept any well-formed code not approved
already, and a mistyped or expired one shows only in the browser, which
does not continue. An approved code that no browser holds does nothing.

The paired operator can also open the [browser console](DEVBOXES.md#browser-console)
for explicitly configured devboxes. The handler's private passkey
directory holds the optional origin-bound list and per-guest SSH
identities. The browser needs either pairing or passkey sign-in.
The console's streaming exchanges use the same form and session checks.
The CGI handler has no console.

The paired interface offers the same individual review decisions and
audit records as CGI. Builder access is read-only. A forged builder
form is rejected before any database operation. The older operator
CGI profile retains the explicit administration controls below.

#### Key inventory

A signed-in review session can open `?keys` to compare fingerprints.
Read the passkey registry under the session lock. Show only registered
public points as SHA-256 fingerprints of their uncompressed encoding.
Do not list user handles, credential IDs, counters, pairing codes or
pending registrations. Keep the page read-only. The CGI handler has
no inventory.

On the td server the private service appends `--appliance-keys` after
`--passkeys DIR`. This also shows the operator list, the delegated keys
read from the store, the two publishing identities, the server's public
host key and the publisher's pinned hosts. Use fixed public files and
the same forced role grammar as `add-key`. Limit each file to 64 KiB.
Display OpenSSH SHA-256 fingerprints of Ed25519 wire blobs, labels and
roles. Treat comments and stored labels as untrusted text. Never
display raw keys, grant tokens, job selectors or repository
destinations. Do not open private keys or contact a peer. Mark
unreadable or malformed sources. Configuration can change between
reads. A listed public key alone does not establish that a grant is
active or a remote will accept it.

#### Passkeys for the fixed integrator

`--passkeys DIR` also permits sign-in with up to eight discoverable
ES256 credentials. SSH pairing remains available. Use one handler per
origin and a dedicated, stable, persistent directory under trusted
ancestors outside RUN and REPO. Require an existing parent. Create the
directory privately if absent, sync its parent and hold the directory's
exclusive lock for the life of the process. The handler needs the
database and matching repository available on startup in this mode.

Only same-origin, query-free form POSTs to / can begin a ceremony.
Use `passkey=register` or `passkey=signin`. Replace any presented
session with a [waiting cookie](#waiting-sign-ins) for that operation,
which fixes its 32-byte challenge. Consume a challenge when an assertion
for it verifies; a refused answer, a repeated one included, changes
nothing, the key's stored state neither. The challenge page has
no repository data and permits one embedded script by SHA-256 in its
content security policy. Only this page, the configured devbox console
and [a file's page](#from-file-to-file) allow script, each by its own
hash. Use native form submission and keep the 1024-byte limit, even for
authenticators with long IDs.

The script requests a discoverable credential with user verification
and no attestation. Give each new credential a random opaque 32-byte
user handle. Send `passkey=` followed by dot-separated, unpadded
base64url fields. For creation send clientDataJSON and the result of
getAuthenticatorData(). For sign-in send clientDataJSON, authenticator
data, raw ID, user handle and DER signature.

Use the [WebAuthn limited verification algorithm](https://www.w3.org/TR/webauthn-3/#sctn-limited-verification)
with the exact ceremony, challenge, `https://HOST` and crossOrigin false.
Require the RP ID hash of HOST, user presence, user verification and
consistent backup flags. Only creation can carry attested credential
data. Accept only a canonical ES256 P-256 COSE key with both coordinates
and validate the point. Ignore unsolicited extensions. Neither a browser
session nor creation proves the new key is trusted. Store nothing of it:
display a 32-hex-digit code for `register-passkey RUN CODE` on the
operator socket, and put the answer itself in the page's button. The
code covers the cookie and every field a record would hold, so an
approval admits that one key from that one browser. After the approval
the browser sends the answer again, within the original five minutes; it
is verified again and only then persisted. It starts no session. Trust
the operator's browser and authenticator for enrollment and local
verification. No device provenance or hardware protection is established.

For sign-in require the approved credential ID and handle, unchanged
backup eligibility and a valid P-256 signature over the original
authenticator data and SHA-256 of the entire clientDataJSON. Counters
may remain zero. Otherwise require a strict increase. Persist any
counter and backup state changes before issuing a fresh 24-hour cookie
in the same session table as SSH pairing. Sign-out, `revoke-review`
and a restart for the same host clear the corresponding ephemeral
state. They preserve registered passkeys. `revoke-passkeys RUN` resets
the full credential set, all waiting sign-ins and all browser
sessions. Serialize these operations with login. Keep an independent
SSH operator key for recovery.

The private 0600 file `DIR/credentials` holds a SHA-256 binding to the
store ID, restore epoch, host and actor, then one fixed record per
approved key and a final SHA-256 checksum. Records contain the ID digest,
user handle, uncompressed public point, backup flags and big-endian
32-bit counter. Trust the directory owner. The checksum only detects
damage. Reread on use and publish by synced replacement. A failed
directory sync can follow a visible update. The logical backup excludes
this directory. Stop handlers before changing stores. After restore,
reset the credential set and enroll again. Never restore an old key file
that could reinstate a revoked key.

The private 0600 file `DIR/host` holds the host the credentials belong
to, without a newline. On startup, after taking the lock, a handler
whose HOST differs from the recorded one resets the credential set,
logs it, then records HOST by synced replacement. A crash between the
two repeats the reset; an empty record, which the appliance launcher
leaves after a rename, always differs. Without a record it records
HOST and keeps the credentials, which still fail as invalid if they
were bound to another host. A store, epoch or actor change is not
detected this way and still needs `revoke-passkeys`.

### Private review CGI

`review-cgi REPO HOST ACTOR` handles one request for a single protected
repository. Run it only behind a trusted HTTPS server on a dedicated
private origin. Use a fixed command, arguments and database socket
directory. The server must authenticate every request with expiring
sessions, enforce the repository role, set CGI variables itself and
prevent direct invocation. Do not map client headers to identity,
scheme or configuration. No other application, anonymous content,
proxy cache or untrusted script may share this origin.
The handler has the operator database role. Isolate it from agents
and workers. Set time, memory, size and concurrency
limits at the front end.

HOST is a lowercase DNS name on the default HTTPS port. ACTOR is
one integrator's stable ASCII name, 1 to 64 bytes, starting with a
letter or digit and continuing with letters, digits or `_.-@`.
Require `HTTPS=on`, exact `HTTP_HOST` and exact `REMOTE_USER` before
repository access. Ignore forwarded identity headers. The CGI
handler trusts these server assertions. It issues no cookies and
does not implement login or session expiry itself.

Pass empty PATH_INFO or `/`. GET with no query lists the queue,
grouping approved, passing, failed, blocked, checking, preparing, draft
and previously decided submissions in that order. Jump links count each
group. Show the applicable check stages and mark retries for eligible
PRs, including prefixes. The name of every branch leads to its changes: to
the PR while that opens, else to what [the push changes](#what-a-push-changes),
with "Review the changes" and, if it was ever prepared, "Decision history"
below the name.
A PR under a standing approval has a second line, such as "Lands when
checks pass", with its place in [the line](#the-line), such as "2nd in
line", and groups of its own: "Landing when ready", which comes before all
others and is in the order of the line, and "On hold". One that an agent's
review or a [comment](#comments-on-a-pr) holds is under "Waiting for a fix"
([Agents' reviews](#agents-reviews)), and one that [waits for an
issue](#waiting-for-an-issue) is under "Waiting for an issue". One whose full
check failed on the current main is under "Failed checks", and its badge says
so and
leads to that check's log. One that conflicts with main is with the
blocked ones.
The web surface calls a prepared submission a PR: its URLs name the
ticket `pr=TICKET` and its pages say "PR", while the CLI, database
and wire keep "ticket". No `ticket=` query is accepted.
Actions always require opening a current PR. GET with
`pr=TICKET` reads the current preparation, policy and checks
from one database snapshot. A PR that a push, a landing, a decision or
another preparation has displaced leads with a 303 to what its push changes,
and a file of its combined diff to that file's row there;
only a POST to one answers 409.
Show evidence digests and link retained ready reports by job from
both current checks and historical approvals. GET with `report=JOB`
verifies the registered file before displaying the original inputs,
stage, verdict, timing and digests. Show the end of the output.
Escape at most 96 KiB of raw bytes.
Label truncation, distinguish the worker's metadata from untrusted
output and keep actions on the PR page. Use `check-report` for
all retained bytes. Manual and digest-only evidence stays external.
Buffer each escaped page, up to 2 MiB, before sending it: a failure then
still answers with an error status. Responses forbid caching and framing.
They forbid scripts but for the one of [a file's page](#from-file-to-file),
the passkey prompt and the open page's console, each admitted by its hash.
Errors contain no database or path diagnostics.

#### What landed

GET with `landed`, which the queue links, lists what landed on main, the
newest first and under a heading for each day by UTC, 16 to a page. "Earlier
landings" goes on before the last one of a page, to the first landing there
was. An entry is for one PR: those that a group landed have one each, which
names the others. A move of main by [`set-main`](#set-main) is no landing and
is not listed.

An entry begins with the subject of the PR's first commit as it is on main,
which links [what the push changed](#what-a-push-changes). Below it are the
branch, the short commit, the time, how many files and lines changed, and who
decided:

- the policy or the owner approved it to land when ready;
- or it was landed by hand, and whether that went without its checks;
- and that no agent's review covered it, that one or the owner asked for a
  fix, or that the owner accepted it despite a review, where that is so.

The time is that of the landing where the forge has it, as it has of each that
an approval to land when ready led to. Of one by hand it has none: such a one
says "after" and the latest of the times when what landed was prepared or its
checks were waived, and of the landing before it, by what this page and the one
entry below it say.

Then comes the part for the owner of the review that covered the candidate, by
the rule that chooses what leads its PR's page
([Agents' reviews](#agents-reviews)), and folded its findings; of a review
without the two headings all of it is folded. The subjects of further commits
are folded too, 20 of them. The reviews of one page may take 768 KiB for their
first parts and as much for the rest; one that does not fit says so, and is in
the decision history.

An entry whose change touches what main's policy keeps for the owner
([Approval by the policy](#approval-by-the-policy)) says so above everything
but its title, with each entry of the policy that it touches. That is by the
policy that main has now, whoever approved the PR, and by what the landing
changed as a whole. A comment in the policy means nothing to the forge, so the
page does not say which of the entries are about code from elsewhere.

What main's history no longer holds after `set-main`, or what is past what one
request may read, is listed by its branch without title and size.

"Mark all as seen" records the newest landing that the page showed, and when.
Entries after it have the mark "New", the queue's link counts them up to 32,
and an older page changes nothing. Reading a page never moves the
mark, so a reload or another device loses none. Before the first use nothing is
new. The mark is in a note beside the repository, `landed-seen-EPOCH`, as it
decides nothing: one for the repository, whichever device reads, not backed up,
and of no effect after a restore. It is a POST of `seen=GENERATION` to the page
itself under the rules of the other forms.

Counting lines reads each changed file whole, so it is done once: the totals
are kept in a note, `landed-size-TICKET`; a view that adds some drops those over
30 days old, once. A page counts within the bounds of one
PR page. What those leave out shows its number of files alone, until a later
view counts it; a landing that is past them by itself says for how many files
no lines were counted.

The store lists landings by generation, so a page looks back in steps of 32
generations, one query each and at most 32 of them, and what it asks for does
not grow with the number of landings ([Work checks](#work-checks)). If those
hold no landing it says so and links what is before them.

##### Fix forward

On the paired site each entry has a folded form with one field: what should be
different. Sending it files an [issue](#issues), not sorted and in the area
`other`, that an agent can claim like any other. The entry then links the issue
with its title and whether it is open, closed or worked on in a branch. An
entry links up to 8 of its issues, the open ones first, and counts the rest.

The issue's title is the first line of what was typed, or as many of its first
words as fit. Its text is

- a first line of the form `Landed PR: BRANCH, commit COMMIT`, with the branch
  without `refs/heads/` and the first 12 digits of the landing's last commit on
  main;
- what was typed, whole;
- the short commits on main with their subjects, and the paths that changed, as
  far as they fit the 4 KiB of an issue. A list that is cut says how many it
  leaves out, and one that main no longer has or that is past what one request
  may read is absent.

Where the commits and paths cannot be read, as while main is being indexed, the
issue goes without them, since its first line names the landing.

What was typed is never cut or lost. Whatever keeps the issue from being filed
is answered with the form, what was typed in it, and why: `422` if it is empty,
holds a character that is not allowed, or is over 4 KiB with the first line;
`409` if the log does not have the landing or the list of issues is full; `507`
or `503` if the store has [no room or time](#a-store-without-room-or-time);
`503` if the forge could not do it just then; and `500`, with a link to the
issues to look at first, if it is not certain whether the issue was filed. Only a form
that no page of the forge wrote gets `400`, and as with every form a session that
has ended gets the sign-in page, its text unread.

The issue is the only record. The page finds it by its first line, so an edit
that takes the line away takes it off the entry, an issue that anyone files with
such a line appears there, and of the closed ones the 1,024 closed last are
looked at. The page reads the texts of those and of every open issue once, at
most 2,048, as a search does.

The form is a POST to `/issue` of `fix=GENERATION.BEFORE.COMMIT&text=TEXT` under
the rules of the other forms there, with BEFORE the page it was on, or 0. COMMIT
is checked against the log, as a restore can give a generation to another
landing: a difference answers `409`. Success answers `303` to the same entry on
the same page, or, if it has left the first page since, on one that begins with
it. Sending a form twice files two issues.

#### What a push changes

GET with `push=REVISION` shows the changes of any push of a branch as they
were pushed, whether or not the forge could prepare them: of one that
conflicts with main or with the PR below it, cannot be replayed, has nothing
left to land, waits, is not prepared yet, is a draft, was closed by a
decision, was replaced, was deleted or has landed. `&commit=N` and
`&step=N&file=F` show a commit and a file, as for a PR. The page has no form
and takes no comment: a decision needs the PR, which it links while that
opens.

First it says why the PR does not open and what comes next, in plain words,
and whether an approval to land when ready lasts. For a conflict or headers
that a replay cannot keep it tries that replay again, on the PR below if
there is one, whose result it makes in memory too. It stores nothing of it,
and names the commit and the file at which the replay stops; a later commit
may have another conflict. For one on main it lists the other files of the
push that main changed since as well, up to 64 KiB of them, so that the
changes stay in sight.

Then it says in one line what the changes are compared with, and lists the
files and the commits from there to the tip:

- the last commit of the PR below, or the last of the push's own commits that
  are on main, where the forge knows where [its own commits](#stacks) begin;
- else the newest commit that the push shares with main. The walk to it goes
  through merges, so a push that merged main in shows none of main's changes.
  Of several such commits it takes the one committed last, and of two in one
  second the one that is on top of the other;
- for one that landed, main as it was just before, on main's own copy of what
  landed;
- for an older push, the commit that it was prepared from. One of which only
  the first commits landed counts as replaced or deleted, says so and shows
  them all;
- where nothing of the push is left to land, the commit before its last one.

A push past the bounds of a replay, 1,024 commits or 16 MiB of them, or of
one page's reads, says so in place of its changes. The commits of an older
push are read from the branch's current snapshot, or main's, if that holds
them. Otherwise its own snapshot is indexed in the background, as after an
update, and the page reloads until it is. That index has a slot of its own,
`verified-on-` of a draft's name, `refs/heads/draft/past-push`, so it
displaces no branch's, and holds one old push at a time.

GET with `log=JOB` shows the latest 32 KiB as untrusted escaped text.
While the stream is open request a two-second browser refresh. Append
`&offset=N` to pause at a byte offset, clamped to the stream's end; an
offset inside elided output starts the kept tail.
Link from the PR page, builder list, report and decision history. History
can page back through scheduled attempts with `&through=N`, showing
up to 32 attempts per stage in order, each by its stage, state and,
once it has a verdict, when it finished. Superseded attempts keep their
own logs, even when they have no report.

GET with `mirrors=` shows the first page of recorded publication
progress. Append a mirror name for the next page as for `mirrors`.
Show each destination independently: its state in words; "main at"
the short ID of the result it last confirmed and when it confirmed
it; the latest attempt's start and outcome when that attempt is not
the confirmation ("Sending since TIME", or "Last try TIME, failed:
CAUSE"); and the next entry to send. An attempt or confirmation from
before store version 9 has no time and reads "before times were
recorded". Full commit IDs stay in collapsed details; attempt numbers
and generations stay on the CLI.
A page uses one local snapshot. Never contact a peer or include the
transport binding or restore token. Link pending PRs to history.
The queue page names each mirror that is not `current`, with its state, how
many landings it is behind and since when, as `status` counts them. An
update that builds main from such a destination may miss landings.
It also names each [service](#persistent-services) that waits for the store.

GET with `builders` shows each enrolled machine, its last editor,
priority and slot limit. List idle and busy sessions. Available
slots are the lesser of idle sessions and remaining capacity. A zero
limit shows draining until the last busy session ends. Refresh to read
again. A pool job's original builder name also appears with its
inputs on the PR page and in approval history; its configuration
version and turn stay on the CLI (`job-builder`).
For each machine, summarize the latest 256 assignments across the pool
and all policy versions from the same snapshot. Separate full checks
from result checks. Count passed, failed, open, superseded and, when
any, canceled attempts. Daily throughput counts verdicts within that
sample received in the past 24 hours. A superseded or canceled attempt
has no verdict. A failed check
is a verdict on a submission, not necessarily a machine fault.

Capture forge wall time in milliseconds at preparation, assignment
and verdict, in the transactions recording those events. Queue time
starts at preparation, the required full pass or the end of a second run's
first, whichever is later, and includes dispatch preparation. Explicit
retries have no queue sample. Run time spans assignment to verdict,
including transport.
Show mean durations with sample counts. Omit missing and reversed
intervals. Clock adjustments can skew results. No timestamp influences
eligibility, slot selection or approval.

Below live status, show the latest 32 pool assignments by descending
turn, each as its stage of a branch at the short ID of the last
commit it checks, on a builder, with any attempt past the first,
queue and run times or how long an open attempt has run, its current
verdict leading to its log, PR history and any retained report. The
log and report pages name the job the same way above its full ID.
An open attempt can survive a disconnected worker. Use the live slot
counts for capacity.
This view reports local state without polling machines or contacting
any provider.

Only POST without a query can change state. Require an exact Origin
of `https://HOST` and same-origin Fetch Metadata when Sec-Fetch-Site
is present. No Referer fallback. The gateway must preserve the browser's
Origin and Fetch Metadata, reject duplicate headers and ambiguous body
framing, and provide the exact Content-Length. Accept at most 1024
bytes of `application/x-www-form-urlencoded` input without compression
or transfer encoding.

A POST that changes state answers `303 See Other` with a relative
`Location` naming the page that shows what it changed, and no page of
its own, so a reload reads that page again and never repeats the form. A
landing, check override or disposition leads to the PR's history,
sending drafts to the history's task handoff (`#handoff`), a saved draft
to its file page, a builder edit to Builders, a pause or a resumption to
the queue. A standing approval leads to the PR if it was given there, and
to the PR's row on the queue if it was given on the queue; its
cancellation, a hold, a release or a move to the front leads to that row.
A row's fragment is made from the branch's name, so it stays good when the
branch gets another candidate, and the browser marks the row it leads to.
Each shows the result from stored state; no query flag or cookie carries
it.
A POST refused with a 4xx, or a 503 while indexing, answers its error
page and has changed nothing. A 500 leaves the outcome unknown, since
the reply to a commit can be lost: read the history, or `builder-log`
for a builder edit, before retrying. A form, resubmitted, is checked
afresh against the same binding, which a completed action has made
stale.

A builder edit accepts exactly
`builder=NAME.VERSION.DIGEST&priority=P&capacity=C` in that order.
The digest binds the store, restore epoch, name and version. Require
a positive current version. Use the same guarded transaction as the
CLI, recording the authenticated actor. Keep enrollment at the CLI.
A stale edit requires reloading the page.

For a review decision use one named submit button. Bind it to the
ticket, proposed result, state and both check states, attempts and
evidence digests on that page. The reviewer can see all of these.
They confer no authority by themselves.

Approve only a passing result. A single explicit POST can approve
and land the displayed selection. Keep the generation guard first,
then apply the same guarded approval and landing commands as the CLI
and both browser audit entries in one transaction. A failed transaction
leaves neither an approval nor a landing. Reject standalone web
approval. Allow a separate landing POST only for PRs with an
existing approval. Recheck current inputs on submission and append
the fixed actor in the same transaction as each change. No decision
sends Git data to a peer.
`review-audit REPO TICKET` lists committed browser actions
as `REV ACTION ACTOR` in decision order, even after the ticket expires.
A [check override](#check-override) precedes them as
`REV override ACTOR AT_MS REASON`, whichever surface made it. An
automatic landing follows them as `REV standing ACTOR AT_MS TICKET
LANDED_MS`: whose standing approval of which candidate, and when it
landed. Given
a [set-main](#set-main) ID it prints that entry instead.

A review whose checks are unchecked, running, failed, to run again, canceled or
awaiting the result check offers "Land without checks" with a required
reason. Its POST carries the displayed binding and the reason under
the same session, origin and freshness rules, and commits the
generation guard, the override, the approval, the landing and both
audit entries in one transaction. An overridden PR offers "Approve
and land on main" without check results. The review and its history
show "Checks overridden: REASON (by ACTOR, TIME)".

The same reviews offer "Land when ready", which records a
[standing approval](#standing-approval) under the generation guard. The
form names the PR and its result, which say what branch the owner saw. It
is taken however old the page is, whatever happened to that PR's checks
and whatever was pushed since, unless the branch has landed, was deleted
or replaced, the owner has approved, overridden or closed its current PR, or
the store was restored. Then the answer is a 409 that says which. The PR
page follows, or the queue if the branch's newest push has none yet.
Where main has no valid landing policy the page says that automatic
landing is off and why instead. Beside the button it says when automatic
landing is paused, and that whatever is pushed meanwhile lands too.
A passing PR offers "Approve and land on main", which needs no waiting,
and "Land when ready" beside it only while it lacks the agent's
[review](#agents-reviews) that landing by itself needs. A PR of a branch's
first commits offers no "Land when ready".

The PR page then says what the approval waits for, in plain words, after
its place in the line: its checks; the full check on the current main, which
other checks of the same PR do not stand for; a failed one and that a push or
a retry lands it; an agent's review, and whether one reads it now, no
reviewer is connected or it failed twice; a fix that a review asks for; a
conflict with main, which a push resolves; its turn; "On hold"; or that
automatic landing is paused or off, and why. Where a review or the result
check comes first, it says too that the full check on the current main
follows. "Checks passed" is only said of an approved PR that needs no check
more: until then its badge, on every page, is that of the check it
waits for, "Check on the current main waiting", "Check running on the current
main" or "Failed on the current main", and "Passed on an older main" while no
landing by itself is in sight. Below that is why a due check does not run yet
and with how many other approved PRs it may be checked. For the check on the
current main the page adds that steps whose inputs did not change may keep
their results; the forge does not know which, as only a builder has that list
([Reused passes](#reused-passes)). An approved or overridden PR
says "Yours to land; later pushes still land when ready". The page names
who approved and when, says that the approval lasts whatever is pushed,
links what changed since, and offers "Cancel automatic landing". No page
asks the owner to approve the branch again.

The queue gives and takes back the approval too, so that several PRs can
be approved in a row, also on a phone. The row of each open PR without one
has "Land when ready", the PR page's own form with `&on=queue` after it,
which only says where the answer leads. A row has no button when the PR is
a draft, is closed by a decision, is approved or overridden, or holds only
the branch's first commits. Nor has it one while the newest push, or what
is left of it after its first commits landed, has no candidate yet; then
the row says that it can be approved once prepared. While main has no
valid landing policy no row has a button or says so, and the queue says
why once, at the top. An approved PR's row says
what it waits for in the same words as its page, and how the review it
wants stands where those do not, and has "Cancel" instead.
Its other buttons are under "Change its place", away from that one. The
queue has no button that lands without checks. On a narrow page a row's
button is on a line of its own. It costs the queue one read of main's
policy, however many PRs it lists. One button at the top approves them all
([Several at once](#several-at-once)).

A PR in the open [group](#a-group) says "Checking together with BRANCH and
2 others", or "Passed together" with them, "landing". On the queue its
badge is the group's check and leads to its log, whose page names every
branch. While that check would start over, the decision says so beside the
buttons: "3 PRs have been checked together for 50 min. Landing this one
starts that check over." The next PR of the group has no such line. After
a failure each says "Failed together with others, which are checked in halves
to find why", and a landed one's history names those it was checked with.

Landing any PR by hand moves main, so the decision also says how many other
approved PRs then need the full check on the new one: all that are not on
hold, but for the rest of a group whose next one it is. Where the PR page has no "Approve and land on main" one sentence says why: a check has
failed or not passed yet, the PR is on [another](#stacks), or the replay
merged files by lines after the checks passed. Then the page names the first
three of those files.

"Move to front", "Hold" and, on hold, "Release" are on the PR page and on
the queue row of an approved PR. The row of the first in the line has no
"Move to front".
The place in the line and the reason take a look at the whole queue, as the
queue page does. So the PR page has them only while a check of the PR waits;
what any other PR page asks the store for does not grow with the queue.

Where the required checks passed on another main, the Checks section also
shows the full check on the current one, under the name of the one that
passed, with its state and log, once it ran or while an automatic landing
waits for it. If it failed, a warning beside the button that lands the PR
on the earlier pass says so by the same name.

The queue pauses and resumes automatic landing. A pause always succeeds,
from however old a page. Resuming binds the pause it was shown. A stale
resumption or cancellation answers 409 and says what stands now, also
that the PR has just landed; what it could not look up it does not claim.
A stale hold, release or move answers 409 too.

GET with `since=TICKET` shows what a current PR changed since the owner
approved. It lists every file that differs from a clean replay of the
approved change onto the PR's main, as added, deleted or modified, with the
lines that changed, and each file's page shows them, from the approval's own
record where the branch no longer holds the file. `&file=N` after the ticket
is the Nth of those files, with the parts and choices of a [file
page](#parts-of-a-file) and the way [from file to
file](#from-file-to-file). Then it names each commit that is not an approved
one replayed by its subject and author, with the files it changes or that it
changes none, or that only its message or author is another. The page is
information and holds nothing up. Main's own changes are left out, and it
says that the order of commits, their dates and committers are not
compared. When main changed the same file, or was replaced, or the
approval kept no copy, there is nothing to compare with, and it says so.

Defer, request changes or reject from a current review, including
one with an existing approval. Check the decision number, preparation,
approval presence and latest attempt and state for each required check
in the decision transaction. Finished attempts have immutable evidence.
This disposition applies to the whole submission even on a prefix
review. It invalidates the ticket and any approval. Returning to pending
requires the CLI and a new preparation. Only an explicit
[send](#review-feedback) shares drafts with the task.

Pages name things as a person knows them. A push is its tip's short
commit ID, when it was prepared and, on the PR page and in history,
which submitted push of its branch it was ("3rd push", counted over
at most 1,024 earlier pushes, else omitted). A check is its stage of
a branch at the short ID of the last commit it checks (the tip, or a
prefix's end), on a builder, with ", attempt N" past the first and
how long it waited, ran or has run. A destination's publication is
the short ID it confirmed and when, and its latest attempt's time
and outcome. Submission revisions, preparation numbers, builder
configuration versions and turns, main generations, publication
attempt numbers and job digests stay in URLs, collapsed details and
the CLI.

Each state names itself in about three words and leads to what
explains it: a running, finished or canceled check to its log (a
manual attempt, which has no log, to the PR's checks), a check
waiting for a builder to Builders, a result check waiting on the
submission check to that check, a check not run because the PR's
checks were overridden to the decision, an approval or override to
the decision and any other state to the PR's history. Only a push
not yet prepared, which has no page, shows plain text.

A PR's status, on the queue, its page and its history, is one state.
For checks it names only the step that matters now: "Waiting for a
builder", "Check running", "Check failed" or "Check canceled" until
the first check passes, then "Result check waiting", "Result check
running", "Result check failed" or "Result check canceled", then
"Checks passed"; or "Checks overridden".
Under the candidate policy the first check is the result check and
reads so. A check merely blocked behind an earlier one is not
mentioned. The PR page's check list names each check with its own
state ("Passed", "Running", "Not started" behind the submission
check, "Not run" when overridden).

GET with `history=TICKET` shows the original selection, recorded
approval evidence, whether it landed and browser decisions. An
automatic landing reads "Landed automatically under ACTOR's approval of
TIME", and each of the latest eight standing approvals given on the PR
says who gave it, when and what ended it. A landed
PR says "Landed on main", or "Landed on main without checks" when its
approval was the override's, as the short ID of the commit that
landed, with the full ID in details. A PR a browser disposition closed
names it ("Rejected. This PR did not land.").
Link this read-only view from the review and stale responses.
Keep it usable after a check retry, new push or completed landing.

On a PR page and in history, link to the previous preparation and
the last preparation of the previous prepared revision on this branch.
History also links forward to the next preparation, the first one on
the next prepared revision and the latest preparation. Avoid duplicate
destinations. Use one-row lookups on the branch index and revision keys
in the same snapshot. Skip pushes with no preparation. All such links
open read-only history. A branch can span multiple grants and tasks.

For each attempt in the live review or the approval record, look up
the scheduled job by revision, check key and exact attempt number in
the same snapshot. Show its ID, original main, result and tree. Link
to the original PR's history when it differs and label a reused
pass. An attempt that an operator recorded by hand has no job.

Local CLI actions do not create web history. After a lost response
inspect status and history before retrying.

Replay once per request from both pinned heads and require
the final commit to match the ticket. Generate only the diff the page
shows. Preserve empty commits. The PR page shows the combined diff,
which compares main with the final tree. Append `&commit=N` to the PR
query for commit N's page, its diff against its parent in the replay,
and `&step=N&file=M` for one file's page, where step zero is the
combined diff; what may follow says [what of the file](#parts-of-a-file)
it shows. Commits and files are numbered from one in replay and
raw diff order. Resolve IDs solely from the selected diff. Read blobs
from the two verified closures. Never follow a symlink or fetch a
submodule.

The PR page holds, in order: the state and approval, what the agent says
of the change, the change summary, the list of files, the commits, then
checks, drafts and the task, the decision and the review's details. No
change of a line is on it: each file has its own page. The summary counts
changes by path and status against main: added, modified, deleted, renamed
and type changed. It counts paths involving a symlink or submodule and
those becoming executable, including additions. These counts use the
combined replay diff without reading blobs. The commits are the first 200
subjects, each linking its commit page, and a link to the 201st commit's
page for the rest. Limit each UTF-8 excerpt to 96 bytes and its escaped
form, where a [mark](#characters-that-do-not-show) takes up to 16 bytes, to
256 bytes, ending it in an ellipsis where either bound cuts it. The
subjects then take at most 80 KiB of the page. Below each subject, in
details that are open where the PR has one commit, is the rest of its
message, or the whole of it where the subject was cut: at most 16 KiB
of each and 128 KiB escaped of all, in order. Where a bound cuts a
message, or it is no UTF-8 text, the row points at the commit's page. A
commit page holds its message, its IDs and headers in details and the list
of its files, between links to the adjacent commits and the PR. No link to
a file or a commit submits a decision.

Keep the branch, selection, commit messages, changed paths with their
stats and check outcomes visible. Put full refs, object and PR IDs,
commit headers, policy and evidence in expandable details. Explain
which checks are reusable and which apply to the exact result. Keep
submodule IDs visible since they constitute the change.

The list of files says how much of what changed, Git's `--stat` for a
narrow screen: below each folder's path, once, a row per file of it with
the name and stat, then `N files changed, X insertions(+), Y deletions(−)`.
A row is one link to the file's page, high enough for a thumb. The status
with file type and executable transitions follows the name only where it
says more than the stat. The total omits a zero count unless both are zero
and says of how many files it left out the lines, those that show `not
counted` or `not read`. They count as changed files, and so do files that
are no text and submodules, which have no lines. td-web parses at most 2 MiB
of a page. So once the page holds 1 MiB, some 4,000 rows, the list ends with
a link to the first file it leaves out, from which "Next file" leads through
the rest, and says how many those are. The total still counts them.

#### From file to file

A file's page is for reading one after the other, as in td-review. It opens
with the file's path and its place, `3 of 21`. Below its lines "Previous
file" and "Next file" lead on, and between them "All files" leads back to
the file's row in the list. That bar stays at the bottom of the window while
the lines scroll, and each link keeps its place where the first or last file
has none, so a thumb goes through a change without looking for it. After the
last file a link leads on to the next commit, or to the decision. The place
and the links are those of the list, in raw diff order, also in what a push,
a commit or the since page lists.

`[` and `]` follow the links to the previous and next file. This is the one
script of these pages, inline and admitted by its SHA-256; it sends and
stores nothing, reads no more than the key, and leaves keys alone while a
field has the focus. Everything works without it, as in td-web, where no
script leads to another page.

The page shows the file's changes in hunks: changed lines with three lines
of context, merging changes at most six unchanged lines apart, each under an
`@@ -A,B +C,D @@` header that links itself. It holds the first
[part](#parts-of-a-file) of them and links the next. A submodule shows both
IDs, also beside the lines of a file that it took the place of. A file
without lines says why. Line comments are drafted below the lines. Object
IDs and modes are in details after them.

Within one diff, pair an added path with an unpaired deleted path of
the same nonempty blob and mode, in raw order, as an exact rename.
Never pair submodules. Pair nothing in a diff of more than 4,096
records. A rename is one row and one changed file, which says the path it
is from. Its stat is `+0 −0`, and it links the added path's page. The pages
of both paths, which keep raw diff numbering, are at the row's place, show
the move with no line rows and accept no line comments. Renames with
changed content remain a deletion and an addition.

Content is text if it is UTF-8 without NUL, however large. Of any other
the page says whether it is binary or in another encoding, and the size
of both sides, and its stat is `binary` or `not UTF-8`. No page sends a
reader to the CLI to read text. Show CR, missing final LF and
[characters that do not show](#characters-that-do-not-show)
explicitly.

The lines are compared as in [Merging by lines](#merging-by-lines), by
the same code, after the whole lines that both sides start and end with,
so the work follows the size of the change and not of the file. A merge
needs a shortest edit or none; a page needs some edit always. So after
256 edits from both ends of a range without meeting, split the range at
the point that covers the most lines, which keeps an edit of up to 512
lines shortest and bounds a longer one to about 512 steps a line. One
file may take 134,217,728 steps, as every page that shows it gives it,
so all show the same lines. That is more than two texts of 2 MiB and
65,536 lines each take; where a larger or stranger rewrite spends them,
the lines left in each open range are one replacement, and so is a
region between the first and the last change of more than 1,048,576 lines
on a side. Both are still the change, only coarser. A run that only adds
or only removes moves down as far as it says the same, as Git's do, so
that a new function starts at its first line.

A file's stat is `+X −Y`, the rows that comparison shows as added and
removed. Labels `added`, `deleted`, `renamed` and `type changed`
precede it where they apply. Unchanged content, including a mode-only
change, is `+0 −0` without reading blobs. Adding, removing or moving
a submodule shows `submodule`; a type change to or from one counts the
file side. Counting reads both blobs whole.

A page counts its one diff in raw order. It reads blobs for at most
1,024 files and admits no file once 32 MiB of blob bytes have been
read. Once its comparisons have taken 134,217,728 steps, no other file
is read or compared; the one that crosses the bound finishes. Once the
page has admitted 64 files or read 1 MiB, no file is admitted two
seconds after counting starts. A small page therefore counts every file
however loaded the host is, and only larger pages depend on load. Once
any bound is reached, every later file on the page that needs its blobs
read shows `not counted`. A blob read that reaches the repository
reader's own work limits shows `not read` and ends counting the same
way. A file that crosses the byte bound finishes, so counting reads at
most 32 MiB plus one pair of blobs. A file's own page has none of these
bounds, as it reads that file alone.

Blob reads and their delta reconstruction are bounded only by each
reader's own work budget and the clock. A page can hold a pair of
blobs of up to 64 MiB each while it counts or compares, and beside them
at most 160 MiB for the comparison: 16 bytes for each line between a
side's first change and its last, and about 200 for each edit, of which
the steps allow some 500,000. A file of 2 MiB takes a few MiB. Size the
front end's memory limit for that.

#### Several at once

While at least two PRs in the queue have "Land when ready", a paired
browser gets "Land all when ready (N)" at the top. It does what pressing
those N buttons does. The form holds the ticket and result of each PR the
page showed. So the click is one consent bound to one request, exactly that
list (`AGENTS.md`, principle 7): a PR that arrives later is not in it, and
one that is pushed again since is approved as by its own button, for its
branch. The approvals are given one by one, each in the transaction and
under the guards of a single one, lower PRs of a stack before upper ones.
None undoes or stops another.

The list goes to `/issue`, since `/` takes 1024 bytes, some nine PRs. 32 KiB
hold 309 of them with SHA-1 commits and 251 with SHA-256; with more, the
button names how many it takes, and the queue then has one for the next.
Approvals are begun for 15 seconds, half of what the gateway waits for an
answer, as the last one may have a large PR to keep or [wait for the
store](#a-store-without-room-or-time), which ends 20 seconds after the click
but for one last try of 5. The first that waits in vain is the last that is
begun. Those left are named as not approved yet, and why, with a button for
exactly them.

The answer is a `303` to `/?approved=ID`, a page that names each PR, what
came of it in words, and "Cancel" where its approval stands. A PR whose
approval came from elsewhere before the click is among them too. The outcomes
are kept in the file `approved-ID` in the repository's directory, under a
random ID, for 30 days; no backup holds it, and without it the page points to
the queue. It decides nothing: what stands, and what "Cancel" ends, is read
from the store.

#### Parts of a file

A file's page shows its changes with line numbers. The rows of the whole file,
unchanged, removed and added lines together, are numbered from zero, whichever
of them a view shows. After `&file=M` a query may choose the view:

- `&context=20` shows 20 unchanged lines around each change instead of
  three, and `&context=all` the whole file. The page links all three.
- `&from=ROW` starts at that row, and `&from=ROW.BYTE` at that byte of its
  line. "Previous lines" and "Next lines" lead from part to part, and the
  latter says how many are left. A row past the last shown is answered
  with that and the way back, and a byte past its line's end is the end.

Between two hunks, above the first and below the last a link says how many
unchanged lines are left out and shows them in the whole file, starting at
most 200 lines above the hunk. So every line of any text file can be read
in the browser, without scripts.

A part ends after 2,000 rows or 256 KiB of HTML, whichever comes first: a
phone lays that out at once. A row that does not fit the rest of a part starts
the next one. A line that alone is longer than a part is split at a
character, says that it goes on, and marks what does not show as the whole
line would. A part costs the same replay, reads and comparison as the
first; nothing is kept between requests.

Long lines wrap, and what goes on is indented past the numbers, so each line
still begins where it shows. A narrow page gives the lines its whole width and
shows one number: that of the side a line comment names, which is the old one
for a removed line and else the new.
#### Characters that do not show

A reader approves what the page shows them, so every page that shows a
change, a path, a commit message, an issue, a comment, a report or a
review puts a mark with the number, `U+200B`, in place of each character
that shows nothing or turns the text around it. td-encoding's
`is_invisible` names them once for these pages, td-review's window and
td-builder's records: Unicode's default-ignorable characters, among them
the zero-width, directional, tag and variation characters, with the line
and paragraph separators, annotation controls and the blank fillers. A
CR is marked too. Combining marks show and are never marked. Neither is a
space of another width: it shows as a space.

`visible::parts` leaves a joiner or selector unmarked only where writing
needs it, directly after the character it works on:

- a variation selector 15 or 16 after an emoji or symbol, or 16 between
  a digit, `#` or `*` and the keycap;
- a zero-width joiner between two emoji, and the tag characters that
  spell the flags of England, Scotland and Wales;
- a zero-width joiner or non-joiner after the virama of an Indian or
  Sinhala script, and a non-joiner between two Arabic letters, as Persian
  writes it.

Every other one is marked, a second in a row included, also where a rarer
script or an ideograph variant would use it: the text stays readable
beside the mark, and hidden data does not pass as writing.

A form's fields hold the text itself, unmarked, since saving them must
not change it; the page above the form shows the marks.

### Review feedback

The private [task](#task-workers) is the destination. The operator must
have assigned it before the push. The original grant must still be
active for drafting, sending and reading. A new grant for the same
branch has no access to earlier deliveries. A granted read checks
authorization and reads comments in the same database snapshot.
Revoking a grant stops new reads. A previously admitted read can finish.

`comment REPO TICKET PREVIOUS STEP FILE SIDE LINE` appends one private
draft. PREVIOUS is the exact number already saved on this ticket,
initially zero. Read a nonblank UTF-8 line of up to 256 bytes plus
optional LF on standard input, with the task text restrictions. Accept
up to 16 drafts. Select STEP and FILE exactly as on the private file
page. Use `old` or `new` and a positive one-based line number. Replay
the selection and verify the result, resolve the path and both blobs
from the selected diff, then require that line on the requested side
of a displayable text change; an exact rename has none. Paths are at
most 1024 bytes. Store the raw path, exact side blob ID and line. Line
numbers refer to the proposed landing or the selected replay step.
They can differ from lines in the submitted tree. Never read a path
from the client.

Browser drafts post
`comment=TICKET.PREVIOUS.STEP.FILE&side=SIDE&line=LINE&note=NOTE`
with form encoding for NOTE. Drafting records the browser actor or an
empty field for CLI writes. It grants no approval and changes neither
the decision nor the check state. Keep unsent drafts in private
decision history. They are append-only and never carry over to a new
ticket. A new preparation starts with an empty list.

`request-changes REPO TICKET COUNT` makes the exact, nonempty list
available to the originating grant. The browser uses a separate
`share=COUNT.BINDING` button with the existing decision binding.
Require every ordinal through COUNT and no next draft. Recheck the
task, grant, epoch and ordinary disposition guards in one transaction
with the delivery, changes decision and any browser audit record.
Each task's sent sets are numbered from one. The decision closes
the entire submission and invalidates any approval. Ordinary decisions
including `changes` without sharing never release drafts.

`feedback REPO TICKET` prints `private` or `sent N` followed by the
comments, including for a stale ticket. The forced agent request
`feedback PROJECT [N]` reads one sent set by number or the latest.
An empty latest read prints `none`. An unknown explicit number fails.
The header is `changes N TICKET REV:TIP THROUGH RESULT`. Each comment
has `comment ORDINAL STEP FILE SIDE LINE BLOB PATH` and the message on
the next line indented two spaces. PATH uses Rust ASCII byte escapes.
Treat all output as data and discard partial output on error. Never
interpret it as a command or write it to a terminal's input queue.
No pull acknowledges a delivery. No mirror or check report receives
comments.

The forced agent request `resume PROJECT N TICKET` reads the task
and one exact feedback delivery together. Require the assigned project,
current grant, positive delivery number and full 64-hex-digit ticket.
Select only by the authorized name, grant version and delivery. Check
the returned ticket before releasing any bytes. Return the `task`
response followed immediately by the `feedback` response. Build the
whole reply in at most 96 KiB in the same authorized snapshot and
release the snapshot before writing to SSH. An absent, unsent or
mismatched delivery fails without disclosing the assignment.

### Private review triage

`triage REPO CONTEXT` lists the inbox in name order with a single
snapshot of review state and the latest check for that input context.
Lines hold `REV BRANCH TIP DECISION DISPOSITION CHECK`. A new submission
starts at `0 pending unchecked`. CHECK can change to `running`, `fail`
or `pass` independently of the review decision. Use `check-status` to
inspect the current attempt and evidence before reuse. Discard partial
output if any listing fails.

`mark-review REPO BRANCH REV:TIP PREVIOUS DISPOSITION` records a change
to `deferred`, `changes` (changes requested), `rejected` or `pending`.
PREVIOUS must equal the current decision number for this active pin.
Repeating the current disposition is rejected. Each change increments
that number once. This prevents a stale action even
after a return to the original disposition. All branches stay visible.
No decision here approves a landing, sends feedback or changes a ref.

`review-log REPO BRANCH REV:TIP` reads the recorded changes in order
as `DECISION DISPOSITION`, including for a superseded or deleted branch.
Use it after a lost reply. For the actor on a browser decision, also consult
`review-audit` on its ticket. CLI decisions carry no actor.

### Issues

The store holds a list of open work, for the whole store rather than one
repository, as with delegated keys. An issue says that something is left
to do. It is not a record of why the project is the way it is:

- Decisions, rationale, evidence and constraints live in git: in the
  commit that acts on them, or in the document that owns the subject.
- Losing every issue would cost the list of open work and nothing else.
  Nothing in the repository may need an issue to be understood.
- An issue has no comment thread. New information replaces the
  description, or it is a decision and is committed.

An issue has

- A number, never reused, written `#1001`. It is the one identifier a
  person sees. Counting starts at 1001: messages in main's history name
  issues of the project's former host up to #934, and `#12` would mean
  two things.
- A title of one line, up to 120 bytes.
- A description of plain text, up to 4 KiB, shown as written. It is
  edited in place and may be empty.
- An area, one word such as `forge` or `td-web`, to filter by.
- A priority: now, next, later, or not sorted. A new issue is not
  sorted, whoever files it.
- Open or closed. A closed issue names the landed commit that closed it
  or a reason of one line, up to 256 bytes. It can be reopened.
- Who filed it, who last changed it, and when.
- While it is open, at most one claim: the branch it is worked on in, who
  claimed it and when.

An edit names the version it read and is refused if the issue has
changed since, so two writers cannot overwrite each other unseen. Old
text is not kept; the page shows who changed the issue last.

The owner keeps the list of areas, up to 64 words of lowercase letters,
digits and hyphens, 32 bytes at most. `other` is always one of them. A
name not on the list is refused with the list, so a typing error makes
no area. Removing an area stops new uses of it; issues that have it keep
the word.

A claim keeps two agents from starting the same work. It names a branch
because sessions that share a key have different ones. While it lasts no
other branch can claim the issue. It ends 24 hours after it was made,
unless its branch claims again or an agent pushes to it, which renews
it. A push does not bring back one that has ended. So an agent that
stops does not hold an issue for good. Closing the issue ends it too,
and the owner can end any. A claim changes nothing else: it leaves the
version alone, stops no edit and needs no branch on the forge yet. A
branch holds at most 16. The store's clock decides.

There are no assignees beyond that, and no milestones, due dates,
attachments, votes or notifications. Who waits for one asks for its
[news](#news-of-an-agents-branches).

The commands take REPO like every other and ignore it. Each prints
nothing unless stated, and a change is one transaction.

- `issues REPO [AREA]` lists every open issue, or those of one area, as
  `NUMBER PRIORITY AREA TITLE`: now, next, later, unsorted, and the
  newest first within each. ` [BRANCH]` follows the title of a claimed
  one, without `refs/heads/`.
- `issues-closed REPO` lists closed ones as `NUMBER CLOSED_AT AREA TITLE`,
  the last closed first, and by number those closed at once.
- `issue REPO NUMBER` prints `VERSION open|closed PRIORITY AREA`, the
  lines `filed ACTOR TIME` and `changed ACTOR TIME`, for a claimed one
  `claimed BRANCH ACTOR until TIME`, for a closed one
  `reason TEXT` or `landed COMMIT`, an empty line, the title and, after
  another empty line, the description if there is one.
- `issue-new REPO AREA` files the text on standard input and prints the
  number.
- `issue-edit REPO NUMBER VERSION AREA` replaces the text and the area.
- `issue-priority REPO NUMBER VERSION now|next|later|unsorted`.
- `issue-close REPO NUMBER VERSION` closes with the reason on standard
  input.
- `issue-reopen REPO NUMBER VERSION`. It keeps the priority it had.
- `issue-claim REPO NUMBER BRANCH` claims or renews. `refs/heads/` may be
  left out.
- `issue-release REPO NUMBER BRANCH` ends that branch's claim. The owner
  may leave out BRANCH to end any.
- `issue-areas REPO` lists the areas, `issue-area REPO add|remove NAME`
  changes the list.

A text is the title on the first line, then the description. One empty
line between them and whatever is blank after the last word are dropped,
and a carriage return before a line feed is dropped before anything is
counted. It is UTF-8 without the characters a task note refuses, but a
description may hold line feeds and tabs. Every change, the owner's
sorting included, makes a new version. A closed issue takes no change but
being reopened.

A commit names the issues it finishes, and those that must be closed before
it lands ([below](#waiting-for-an-issue)), in a paragraph of its own, right
above its `Checks:` line, or above the `Next:` block if it has one. The
paragraph holds nothing but lines of these forms, and there may be several
such paragraphs, one after the other:

```text
Fixes #1001
After: #1002
```

The form is exact, so that a message quoting or reverting such a commit
closes nothing. Preparing a PR reads these lines from the commits
selected for landing and stores the numbers with the candidate in the
transaction that prepares it, each with the commit that will be on main,
the first of several. A candidate names up to 32 different ones, both forms
together, which bounds that transaction; more `Fixes` lines are
ignored, and the PR page says so. A number that names no issue closes
nothing. The PR page shows the open issues its candidate names, and an
issue's page the branches whose current candidate names it, so no link
outlives a push, a landing or a deleted branch.

Closing is separate from landing, which neither waits for it nor fails
because of it. `close-landed REPO` follows the landing log from its own
place in it, one landing at a time. One transaction closes the open
issues that landing's candidate names and advances the place, so a pass
that was cut short is finished by the next one and closes nothing twice.
An issue reopened after its pass stays open. It prints
`closed NUMBER COMMIT` for each. `prepare-live` runs it after each
landing pass. The first pass closes nothing and takes the log's end as
its place, which `prepare-live` does before it lands anything. `set-main`
has no candidate and closes nothing.

#### Waiting for an issue

A PR whose own commits say `After: #1002` waits while issue 1002 is open. It
is for work that must follow other work which has no branch on the forge yet;
where there is a branch, a [stack](#stacks) does this without a line.

While it waits, the PR is prepared, reviewed and approved like any other, by
the owner or by [the policy](#approval-by-the-policy), and keeps its
approval. It gets no full check, is in no [group](#a-group), has no place in
[the line](#the-line) and does not land by itself; the landing's transaction
checks that again. Its result check goes on. Once the issue is closed, by a
landing or by hand, the next pass takes the PR up, without a push. The owner
can land it by hand at any time, and the page and `land-now` then say that it
was to wait.

"Waits for #1002" with the issue's title is said on the PR's page, where all
its open ones are listed, in its row of the queue, by `checks`, `approvals`
and `standing-approvals`, and once for each branch and issue by
[`news`](#news-of-an-agents-branches). The paired site links the issue.

- **Several lines**, in one commit or in more, all count. The PR waits until
  the last of them is closed.
- **On top of another PR**, only the PR's own commits count. If the one below
  waits, the upper one waits with it, as a PR lands after the one it is on;
  its page names that PR and not the issue.
- **An issue that the PR finishes too**, with `Fixes` in any of its own
  commits, holds nothing up, as only this landing closes it. The PR's page,
  `checks` and `news` say that the line has no effect.
- **A number that no issue ever had** makes the PR wait, and all these places
  say that there is no such issue and that only a push mends it. An issue
  that was closed and since deleted from the list counts as closed: numbers
  are given in order and never twice, so the next one tells.
- **More than the 32 issues a candidate may name**: if an `After:` line is
  among those left out, the PR waits, and all these places say that some were
  not read and that only a push mends it.
- **Two PRs that wait for each other's issue** both say what they wait for.
  The forge does not look for circles. A push or the owner ends one: by
  closing an issue, or by landing one of them by hand.
- **An issue reopened** before the PR has landed makes it wait again. A full
  check that runs by then is treated like that of a push that a review sends
  back ([The order of checks](#the-order-of-checks)), and a group that it is
  in ends.

An `After:` line among the closing lines themselves, beside `Checks:`, counts
as well. In any other form or place it is only text. So that no PR lands too
early for that without a word, the check of a commit's message, which
`td-builder ready` and td-review share, refuses a line `After: #...` in the
closing lines or right above them that the forge would not read.

#### The list and its pages

At most 1,024 issues are open; filing or reopening one more is refused.
At most 4,096 closed ones are kept, and then the one closed longest ago
is deleted. Nothing is lost by that which git should have had.

The paired site has pages for them; the older `review-cgi` route does
not. The queue page links to the list with the number of open issues that
are to do now or not sorted.

- `?issues=open` lists open issues as `issues` does, and
  `?issues=closed` closed ones as `issues-closed` does, 50 to a page:
  `&page=N`. `&area=NAME` keeps one area of the open ones.
- `&find=TEXT` keeps the issues holding a piece of text in the title or
  the description, but for the case of ASCII letters. It reads every open
  issue, or the 1,024 closed last, and keeps the list's order. td-db's
  trigram index is not used: it covers one column, knows no order and is
  exact about case, and those bounds make reading every row cheap.
- `?issue=NUMBER` shows one with the forms to edit it, set its priority,
  close it with a reason, reopen it, or end the claim it shows.
- `?issues=new` files one, with `&area=NAME` chosen already.

Another way to file one is ["Fix forward"](#fix-forward) on what landed.
The forge itself files the findings of a push that the owner [accepted despite
its review](#accepting-a-push-despite-its-review).

Every form posts to `/issue` and answers `303` to the issue's page. A form
there may hold 32 KiB, because a browser sends each line end as six bytes
and other characters as up to three for each byte, so a description of
4 KiB can become 24. A refused form answers `409`, or `422` for a text
that is not allowed, with the page as it is now, the reason, and what was
typed still in the form.

An agent asks with the SSH key it pushes with, naming its project where
the operator names a repository:

```text
issues PROJECT [AREA]
issue PROJECT NUMBER
issue-new PROJECT AREA
issue-edit PROJECT NUMBER VERSION AREA
issue-close PROJECT NUMBER VERSION
issue-claim PROJECT NUMBER BRANCH
issue-release PROJECT NUMBER BRANCH
```

They print and read what the operator's commands do. They need the access
a push needs, whatever branches it covers. A change checks that access
again in its own transaction, so an agent whose access ended meanwhile
writes nothing, and it is recorded under the agent's name. An agent has no
command to set a priority, to reopen, to list the closed ones or to change
the areas. It takes direction from its person, not from an issue.

Issues are private. The logical backup carries them with the rest of the
store. No mirror, export to a Git host or check report
does. Text is written by whoever filed it: a reader treats it as data,
which authorizes nothing.

### Backing up a repository

A complete logical backup consists of the export and the object directory
selected by that export. The server can stay online during the copy.
Keep the entire pair together and discard an unfinished backup.
Agent grants, push attribution, builder policy, changes, assignments,
agents' reviews, report bindings and delegated keys are part of the
export. Reauthorize restored agents with `set-agent` after auditing
`list-keys`. The selected objects include packs, manifests, reports and
review texts. Empty builder and mirror lock files are local to the running
processes and can be omitted from backup.

```sh
mkdir -m 700 "$out/saved"
objects=$(basename "$out"/repo/objects-*)
exported="$out/saved/metadata.export"
"$db" export --run "$TD_FORGE_RUN" --out "$exported"
"$db" copy-objects --in "$exported" --dir "$out/repo/$objects" --out "$out/saved/$objects"
"$db" verify-objects --in "$exported" --dir "$out/saved/$objects"
```

To rehearse recovery away from live clients, use a fresh store, run
directory and repository. Keep the backup intact.

```sh
mkdir -m 700 "$out/recovered" "$out/recovery-run"
"$db" copy-objects --in "$exported" --dir "$out/saved/$objects" --out "$out/recovered/$objects"
"$db" import --in "$exported" --store "$out/recovered.db" --size 64M
export TD_FORGE_RUN="$out/recovery-run"
"$db" serve --store "$out/recovered.db" --run "$TD_FORGE_RUN" --config "$out/db.conf" &
```

Wait for ready. Check the restore point, the copied files and client
isolation before lifting td-db's restore barrier. For a real cutover,
fence old writers first. Then compare the refs with the expected tips
and clone a branch from the restored repository.

```sh
"$db" verify-objects --in "$exported" --dir "$out/recovered/$objects"
"$db" barrier --run "$TD_FORGE_RUN" --clear
"$forge" show-ref "$out/recovered"
git clone --no-local --upload-pack="$forge upload-ref refs/heads/main" "file://$out/recovered" "$out/check"
"$db" stop --run "$TD_FORGE_RUN"
export TD_FORGE_RUN="$out/run"
```

The restored epoch invalidates pending tickets and their approvals.
Historical landings and evidence remain readable. Reprepare each
pending selection, run its checks under the new context and approve
again. Reconcile remote tips before resuming publication, since the
backup can predate a successful push.

Size the store for the data being restored. Physical backups and log
archives cover only td-db. Recovery to a later commit also needs every
external object registered up to that point.

### Remote logical export

A separate forced SSH key may read one online logical backup. The
appliance role `backup` fixes all paths. On another host force
`td-forge serve-backup DB RUN REPO` with trusted absolute arguments.
Require the server-set SSH_ORIGINAL_COMMAND to be exactly `backup-store`
to read the export's store ID or `backup` for a negotiated transfer of
the private pair. Neither request accepts arguments, alters access or
restores state. Every export requires the private `REPO/.backup`
directory locked exclusively, by the sender and each helper it starts.
Under that lock remove the stage an interrupted export left, and refuse
any other contents. Stage the export and only its
verified inventory under that directory. Keep objects immutable and
prevent collection for the entire copy. Restrict the key to a trusted
vault account and supervise resource use.

For `backup` write ASCII `td-forge backup 2` and LF, 32 lowercase
hex digits for the store ID and 64 for the export SHA-256. Follow with
the export length and bytes and the object count. Use big-endian u64
for lengths and counts. Send up to 256 object names at a time, filling
each batch except the last. Each name is 64 lowercase SHA-256 digits.
Flush the names and read one binary byte per name in order. A zero
selects reuse at the vault. For each one send the object's length and
bytes in order before sending the next batch. Reject other flags. Only
the server's verified stage supplies names. A vault cannot use a name
or path of its choosing to read a file. Require request EOF after the
last selection. After cleaning up, write `done` and LF. Require EOF,
success status and independent [vault verification](../td-infra/BACKUP.md).

### Publication boundary

Keep operator paths stable during open. Read-only commands follow
operator-selected symlinks to a bundle or directory. Import requires a
regular bundle without a final symlink. Snapshot members are always
regular files without final symlinks. Offline readers check for growth
after reading a measured bundle, head or index. These checks cannot
protect against concurrent in-place edits.

For standalone `upload-pack` the operator selects a **trusted,
immutable, wholly public** bundle file or snapshot directory. Every byte of its pack, including extra or unreachable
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
capable client because the pack is precomputed. A standalone bundle
or snapshot always sends its complete pack.

`upload-ref` and SSH reads offer `thin-pack` and `multi_ack_detailed`
and negotiate as `git upload-pack` does, following
[Git pack transfer](https://git-scm.com/docs/gitprotocol-pack). Pin the
served ref's snapshot before advertising. Once the wants end, open its
cached snapshot index over those pinned files. A have is common exactly
when it names a commit in that index, since a verified snapshot holds
exactly its tip's closure; no history is walked to decide it and no
other index is stored. With `multi_ack_detailed`, answer each common
have `ACK id common`. Close a round that brought common haves and no
unknown ones with `ACK id ready` naming its last, then NAK. Answer
an unknown have after any common one `ACK id ready`, and every other
flush NAK. On `done`, send `ACK id` for the last common have, or NAK.
Without `multi_ack_detailed`, acknowledge only the first common have,
send NAK on a flush only before it and nothing on `done` after it. One
round carries at most 16,384 haves and a selection keeps the first 256
common commits. Without a readable cached index, as reading the
snapshot back would authenticate every stored part, only the tip and,
with thin packs, the stored boundaries below are recognized.

The client then lacks one of four things. Holding the tip, it receives
an empty pack. Holding no commit of the snapshot, it receives the whole
snapshot. Holding a stored boundary whose suffix lacks no more commits
than the client does, it receives that suffix. The newest held
boundary, a current-series one before any checkpoint cut, qualifies
when it is the only common commit or when walking from it finds no
more missing commits than walking from all of them; when it is among
the common commits, equality makes every other common commit its
ancestor, so the suffix is exact. Otherwise td-git
selects what it lacks from the index: Git's date-ordered walk from the
tip, which paints every ancestor of a common commit held and stops once
only held commits remain queued, plus a few more so a short clock skew
cannot hide a held line, finds the unheld commits. Skew can only send
more. Each such commit travels whole with its tree's objects that its
first parent's tree lacks, as deltas against the same path where small
and, in a thin pack, against objects the client holds. An object
compared as such a base is not sent, even when a later commit restores
it. So the base of every delta comes earlier in the pack or is not in it,
and deltas form no circle, which Git would follow until its memory runs
out. That takes one ID of memory per such base. More than 512
missing commits, or a selection crossing the reader's per-operation
work or the pack limit, sends the whole snapshot instead, but a held
boundary's suffix, even inexact, before that. Selection keeps about the
ID width plus 24 bytes per visited commit, about 400 KB for a
6,300-commit history, and nothing after the request.

Stored suffixes come from the pinned series. Join each increment
to its original advance event at position zero by generation, including
those inherited through forks. Require the same root and an unbroken
sequence of old and new IDs ending at the advertised tip. Each old ID
identifies the exact closure just before that increment. This pinned
series and its root's verified checkpoint boundaries are the
boundaries. For a match within the checkpoint, verify the entire
newest segment against its SHA-256 and all subsequent increments, skip
the already held entries and subtract their count before rebuilding
the pack. Before sending any pack bytes verify
the raw SHA-256 of every file in the negotiated suffix, including
headers and trailers. That is the only check: unlike a full transfer, a
suffix is not checked again on the way. A bundle's or a push's own header
goes out once the files are checked and their sizes and counts add up.
Damage to an omitted file can go undetected until a full fetch or scrub.

Stream a single remaining increment unchanged. For several increments,
send a new count, their compressed entries in order from the files and
a new Git trailer. Other branches wanted beside main add their own
objects, selected in memory, before the trailer. Each offset delta still
points within its original increment. Every external reference base
is covered by the acknowledged boundary. Never search another branch.
Offer `side-band-64k` and `no-progress` there too. A client that asks
for the first gets the pack in packets of that form, and hears from the
forge at least every two seconds or so while the files are checked
before the pack's first byte: text with the share read, or an empty
packet if it asked for no progress. Such text ends with one line that
says done, only after the check has succeeded. A client without it gets
the bare pack, after a silence. Stateful v0 offers no shallow or partial
transfer. The request allows up to 1,048,576 packets of at most 1024
payload bytes each. A malformed request or I/O failure ends the session.
Supervisors must impose session deadlines and concurrency limits before
exposing this transport.

### Outbound push protocol

The td-git sender reads a stateful v0 receive-pack advertisement.
Limit discovery to 65,536 records of at most 1,024 payload bytes.
Require report-status and ofs-delta. A missing format means SHA-1.
Ignore unrelated refs, reject duplicate target refs and compare the
advertised full ID or absence with the caller's expected state.
An exact match with the intended result permits reconciliation.
On divergence or reconciliation send only a flush. Otherwise request
one update naming the advertised old value and exact new value.
Honor no-thin. Require successful unpack, an exact positive report
for the sole ref, a flush and a successful transport. Framing, pack
selection, publication authority and persistence belong to the caller.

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

### td server profile

The optional [persistent disk](OPERATOR.md#build-a-td-forge-disk)
serves one repository at `td.git`. The general Linux CLI, SSH and
CGI entry points keep their existing paths and protocols. Only the
appliance service roles, SSH login shell and installed desktop worker
activation use td's fixed paths.

* The root-owned operator list grants the same forced command to each
  enrolled key. Primary and administrator lists may include those keys.
  Keep delegated td-git identities separate from the operator list.
  The td-git account (980) has the forge as its login shell.
  It dispatches the literal per-key role with `-c` and requires a separate
  SSH original request. Client text never selects a role or executable.
  The operator can change policy, delegate keys, review, approve and
  land. `add-key`, `remove-key` and `list-keys` are operator commands;
  after each add or remove, refused or not, the appliance runs
  `sync-keys` to rewrite td-git's `.ssh/authorized_keys`, as the
  `forge-db` probe also does when the store reaches the packaged
  schema. That file is derived and never edited. An agent's role names
  the agent; its session reads the current store grant.
  Builders use either the ready protocol or the generic check protocol.
  A ready retry binds the ticket, job and observed state in the
  operator-delegated role. The connecting worker cannot select them.
  A reviewer can only fetch main and the branches, take the next review
  asked for and post a review of a current push. A reader can fetch main.
  Every delegated session has one channel.
* `/var/home/td-git` holds the database, repository and the derived
  delegated key file.
  The database uses the packaged schema, a 64 MiB initial store, an
  8 GiB growth limit and a private run directory at `/run/td-forge`.
  No table is pruned, so the limit is the store's lifetime: a push
  with its preparation and checks adds a few KiB of rows, and every
  re-preparation of an open branch adds a candidate and its attempts.
  8 GiB is years of that at tens of landings a day, 8% of a 100 GiB
  `/var`, and costs the server under 1 MiB of free-set bitmaps. The
  store grows by doubling until its steps reach 1 GiB, and its log
  area stays the size it was created with. `db-stats` and the
  monitor ([database headroom](OPERATOR.md#watch-the-databases-headroom))
  report how much of the limit is left.
  Database startup refuses to recreate a missing store beneath an
  existing repository. Preparation and workers read the active policy
  and use the same committer. They cannot approve. Publication starts
  only after explicit registration for a completed landing.
  The watcher waits for its receiver socket and a mirror state that the
  publisher goes on from by itself: any but `diverged`, `refused` and
  `restore`. Recovery uses the same fixed transport as registration.
* Each destination has a dedicated receive-pack service as td-publish
  (981). This account owns `/var/home/td-publish`, including generated
  keys and any local bare repositories. Only its transports can read the
  private keys. The setgid directory `/run/td-publish` admits group
  td-git to the two sockets. Treat compromise of td-git as authority
  to write both destinations. Give each key access only to its intended
  repository. The transport forwards Git protocol bytes to one fixed
  receiver and frames the response with an explicit successful end.
  A missing success record fails the attempt. The receiver has no limit of
  its own: every second without a response it gives a sign of life, and one
  that finds the publisher gone ends the send, so that the next can start.
  Remote publication uses
  pinned SSH hosts. Local Git receivers provide a rehearsal on one disk
  and offer no protection from disk loss.
* The optional review origin has a lowercase DNS name. It has the
  td-review-https account, a certificate checkpoint, HTTP-01 and TLS
  listeners and the persistent `review-scgi` handler. The appliance
  fixes the gateway profile with `--session-cookie __Host-td-review`.
  Omit the enrollment to skip the pair at boot. The supervisor checks
  for the provisioned file `/var/lib/td/forge-review` before starting
  either process. An absent enrollment also makes a direct invocation
  exit cleanly. The image
  has no default CA, terms acceptance or network listener for these
  roles. Every daemon runs unprivileged except the fixed listener
  launcher below. The runtime directory is setgid mode 2710. The
  handler owns it and grants the gateway group 0660 on the
  application socket.
* Explicit `--accept-terms` at enrollment starts the gateway on boot.
  With `--defer-acme`, only the operator SSH command
  `enable-https DIGEST --accept-terms` authorizes the initial startup
  and subsequent automatic renewals. The unprivileged gateway
  launcher waits before starting td-https. The handler runs
  independently. `https-status` reports the mode or approval state
  and a SHA-256 digest over the exact line
  `review HOST EMAIL DIRECTORY_URL` with a trailing LF, then that line
  and `listen direct 80 443` or `listen forwarded 8081 8444` for the
  ports the gateway takes. The approval
  is that lowercase hex digest without a newline, replaced durably as
  `approved` (0644) inside `/var/lib/td/forge-acme` (0711, td-git).
  Trust td-git with this decision. A different origin cannot reuse
  it. There is no live disable or CA change.
* The enrollment is the disk's input: it enables review and names the
  first origin. The current origin is operator state. The operator
  command `set-review-host HOST` checks HOST with the provisioning
  grammar and the packaged `td-https --check`, removes `approved`,
  then durably replaces `review` (0644, td-git) inside
  `/var/lib/td/forge-acme` with `HOST EMAIL DIRECTORY_URL
  --defer-acme` and a second line `generation N`. The contact and
  directory are the enrollment's. N exceeds the previous generation
  and the clock's nanoseconds, so a rename and its reversal still
  differ and a lost or damaged state cannot be repeated. Every reader
  uses that file when present and the enrollment otherwise; without an
  enrollment it is ignored and the command refuses. A state that is not
  deferred, names another contact or directory, or lacks a generation
  is refused, which stops both services; the command then replaces it
  and reports the old name as `-`. A crash leaves the old name
  deferred or the new name complete, and repeating the command for the
  current name changes nothing. Trust td-git with the name alone: it
  already approves issuance and serves the review, HTTP-01 confines
  issuance to names routed to this machine, and the contact and issuer
  stay the root-provisioned ones.
* Both review launchers stay running as the parent of their service
  and reread the origin every five seconds. When it or its generation
  changes they stop the service with SIGKILL and exit cleanly. Neither
  td-https nor the handler handles SIGTERM, whose default action would
  end them the same way, and both keep crash-safe state. The units use
  `restart=always`, so td-svc starts them again at its base delay for
  the new name. A launcher killed on its own leaves its service
  running in the unit's leaf, as td-svc keeps a leaf across an
  unexpected leader exit: the next launcher's service then fails on
  the ports, socket or lock still held and backs off. A requested
  `td-svc restart` of the unit ends the whole leaf. Before starting td-https the gateway launcher
  compares the origin with `/var/home/td-review-https/origin`, the
  settings line and generation its checkpoint was started for, taken
  as the enrollment's when absent. On a difference it removes the
  checkpoint `account`, syncs the directory, then records the new
  lines, so td-https begins a fresh order. Before starting the
  handler, the Git account's launcher creates the passkey directory
  and keeps `generation` in it, the generation the passkeys were last
  started for. A store without it belongs to the enrollment: the
  launcher records the enrollment's host as the passkeys' host if
  there is no record yet. When the generation differs the launcher
  empties the host record before recording the new generation, so the
  handler resets the passkeys even when a rename returned to the same
  host. The handler resets the passkeys of any other host
  ([passkeys](#passkeys-for-the-fixed-integrator)).
* Without a listener profile the gateway binds TCP 8081 for HTTP-01
  and 8444 for TLS itself. The optional `listen` profile file accepts
  only `direct` and requires the review enrollment. This provisions
  `/var/lib/td/forge-listen` containing `direct` and a newline. The
  `review-https` unit starts as root with the fixed launcher
  `td-forge appliance start-review-https`. It checks the marker and
  the enrollment are root-owned regular files without group or other
  write access before binding IPv4 wildcard ports 80 and 443. The
  supervisor checks their common ancestors. The launcher passes these
  listeners on stdin and stdout through `td-login exec-service-as
  td-review-https -- /bin/td-forge appliance review-https`, which runs
  td-https with `--inherited` in place of its two bind addresses.
  Without the marker it invokes the same identity switch without
  opening sockets. Only the service account parses host settings or
  accepts connections. A failed handoff stops startup without falling
  back to high ports. The gateway terminates TLS, enforces its name
  and is trusted with HTTP-01 validation.
* Private HTTPS runs as td-review-https (979). Its gateway can use
  `/run/td-review-web/review.sock`. The review handler runs as td-git
  and attributes decisions to `operator`. Keep the gateway trusted
  with active sessions. Only the operator SSH role can reach the
  pairing, registration and revocation commands over the owner-only
  control channel. The appliance uses `--passkeys` with
  `/var/home/td-git/review-passkeys`. No credential is provisioned.
* A disk enrolled while the forge also served a public origin keeps its
  review enrollment and `listen` marker, so an updated deployment boots
  the same review pair with no conversion step. Each boot's init
  removes what only the public origin used: `/var/lib/td/forge-public`,
  `/var/lib/td/forge-snapshots`, the retired gateway home
  `/var/home/td-https`, whose certificate key would otherwise stay
  under an unassigned uid, and the logs of the `public-scgi`,
  `public-https` and `https-router` units with their rotations. A
  removal failure does not stop the boot, and nothing reads a
  leftover. The old approval covered both origins, so review HTTPS
  stays down after the update and `https-status` reports `deferred`
  with the review-only digest until the operator approves it again.
  The review checkpoint carries over. Such a disk ran the handler
  without passkeys, so it starts with an empty passkey store. With the
  marker the gateway binds 80 and 443 as before. Without it the
  gateway takes 8081 and 8444 itself, where the retired router
  forwarded 8080 and 8443; the `listen` line of `https-status` tells a
  human to move any port forward. Delete the init removal, and this
  rule, once no disk enrolled before the public origin's removal can
  still be updated.
* Preserve the provisioned files, operator state, service homes and
  host identity together across deployment changes. Keep peer names,
  configuration and object formats fixed for the lifetime of a mirror
  binding. Stop writers before replacing the image or restoring state.
  The `forge-db` readiness probe migrates the store to the packaged
  schema ("Local branch transactions"). Use the existing recovery
  procedure for a restored database.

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

The forge serves no anonymous HTTP. Public history reaches readers
through the independent Git destinations, which receive only the
protected main the operator authorized for them
([mirror destinations](#mirror-destinations)). Hiding refs alone
cannot isolate objects
([Git namespaces](https://git-scm.com/docs/gitnamespaces#_security)).
Escape untrusted names, messages and file bytes in every rendering.
Serve repository content as inert data. Bound work and output for
expensive queries and transfers.

Private SSH uses a forced Git and task command with a fixed identity and
repository lookup. The SSH server authenticates the key. The forge owns
ref authorization. An agent reads every branch and may create, update,
replace and delete only the branches its grant covers, each command of
a push in its own transaction. It cannot update protected refs. Reject
symbolic aliases and mixed-authority transactions.
Provision a dedicated Git account independently of the server
administrator.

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
ref. If they moved, refresh the preview and require a fresh decision,
unless a [standing approval](#standing-approval) covers the refreshed
candidate.
Never silently resolve a conflict. Reuse eligible check evidence
independently of approval. Preserve commit boundaries and messages.

The forge's protected ref is authoritative. Its update also records
publication work for each configured destination.
Push the exact approved history in order. Record per-destination progress,
retry transient failures after restart and reconcile uncertain replies
with the destination's actual tip. Divergence stops that destination for
operator action. Never force a mirror or roll back a successful landing
to conceal a partial outage. A landing through a branch's tip deletes
the branch; main holds what publication sends. Back up private refs,
objects, task and review state, policy and publication records together.
Exercise restore on an isolated host. A public mirror alone cannot
restore pending work.

### Builder deployment

Run the same outbound worker on desktops, laptops and hosted VMs.
The operator starts machines and assigns priority. The forge does
no provisioning. A running live worker always offers its slot,
including on battery. A dedicated persistent VM can cover periods
when personal machines are off. With no available slot the work
waits. The operator may still run preparation.

Reuse the trusted builder's cache across disposable job
environments on each host. Never share a writable cache or verdict
store with the checkout. The runner owns isolation, exact base
history, verified reports and delivery to a shared evidence store
so another host can validate a full pass. Keep the runner outside
the submitted tree. Stop and request a new full check if evidence
cannot be verified. Do not give a job the host's transport,
personal account files or publication keys.

Handle disconnections through the job log and
explicit replacement. Elapsed time alone never authorizes reuse
or destruction of an attempt.

### Optional td policy

For td the [shared ready pool](#shared-ready-reports) runs the two checks
on trusted builders outside the forge, each with a report of its own.

1. Trusted `td-builder ready` runs on the selected work in a disposable
   worker checkout with the intended base. The report has the exact input
   range, tested base, result and tree, toolchain, checks and any
   deferrals.
2. For each new ticket the recorded full pass must cover the
   same work, and the replay must qualify under DEVELOPMENT.md. Then
   `td-builder ready --record-only` runs on the exact candidate against
   AGAINST, under TICKET.

Only approve with both passing reports in hand. A trusted worker
can use the optional ready runner above. The server delegates
trailer checks to the worker and authentication to the transport.
Do not grant a worker the forge database role. The standalone server
has no dependency on the builder.

- Preserve the existing branch-as-submission workflow and per-commit
  records in [DEVELOPMENT.md](../DEVELOPMENT.md). Keep rolling branches
  and allow an explicitly selected prefix to land.
- Distinguish a contributor's check claims from results independently
  reported by a trusted runner. Record the tested
  tree, base, toolchain, policy, selected checks and any deferrals.
  Reuse a passing ready result for unchanged work after a clean replay
  under the repository's rebase rules. Display its original revision.
  Substantive changes need new checks and review. Main's KVM integration
  remains separate and runs after landing.
- An [agent's review](#agents-reviews) can hold a landing, and must allow
  one that happens by itself. Check conflicts
  with other submissions separately. The human approves each change
  that lands; what follows a
  [standing approval](#standing-approval) can land unseen. GitHub main
  remains a source for trusted td updates. Its
  publication status must be visible independently of backup mirrors.

## Task workers

A [task](OPERATOR.md#track-an-interactive-task) binds the operator's
instructions, repository and starting revision to a builder, isolated
workspace, branch and resumable session. It is optional. Use
`assign-task REPO NAME GRANT START BUILDER WORKSPACE SESSION` before
the first push under this grant. Require the exact current enabled
grant, store epoch and main tip START, and a grant for exactly one
branch. A task is keyed by agent and grant version, so every push
under the grant belongs to it; under a prefix grant that would be
every branch the key writes, so a task needs a dedicated key with a
single-branch grant. Insert a single immutable
assignment in td-db keyed by agent and grant version. A concurrent push
either has this assignment or prevents its creation. Reissue the grant
for a different task. The record captures operator intent. It neither
constrains the push base nor attests to the actual machine or checkout.

BUILDER and WORKSPACE follow builder name syntax. SESSION has the same
syntax with a 32-byte limit. These are labels. Do not resolve paths,
contact a builder, or require it to participate in the check pool.
Read one nonblank UTF-8 line of instructions on standard input, at most
512 bytes plus optional LF. Reject control characters, line and paragraph
separators and bidirectional formatting controls.

`task REPO NAME VERSION` reads even an old assignment. The forced
agent request `task PROJECT` reads only the current assignment with
the same authorization as Git, rechecked in the read snapshot.
Print `NAME VERSION BRANCH START BUILDER WORKSPACE SESSION` followed by
the instruction line, where BRANCH is the grant's branch while VERSION
is the name's current grant and `-` once a later grant replaced it.
Fail if unassigned. The private review and
history join the submission revision to its recorded push and matching
task. Revocation and restore leave that history intact. A new grant
never inherits the old assignment. Publish none of this metadata.

For an active grant, **Resume task** shows selectable command examples
in the private review and decision history. Revalidate the operator's
builder and session labels before displaying the attach command. The
submission alias and project are examples for the td disk configuration.
When the ticket has a delivery, offer its pinned `resume` request.
Otherwise offer only the assignment read. After a grant change keep
the original assignment visible and omit the commands. Sharing leads
to the history's handoff, so the read rechecks the current grant.
No link runs a command, connects to the builder or verifies a session.

The [td-mux workflow](../td-mux/DESIGN.md)
uses a prepared workspace on a reachable builder. Every td image
includes td-mux; the desktop image also includes td-sandbox. On another
Linux host build it with
`cargo build --release --locked --manifest-path td-mux/Cargo.toml` and
use the documented `--here` option only inside an isolated environment.
On a td desktop builder run
`ssh -t builder td-mux new TASK SANDBOX`, start the interactive CLI
yourself and reconnect with `ssh -t builder td-mux attach TASK`.
Pull [review feedback](#review-feedback) explicitly inside the workspace
or discuss it directly in that terminal. These logins are
independent of the outbound check pool. The forge has no access to
the session unless explicitly granted a devbox console key, and
submitted revisions remain reviewable after its loss.
[Devboxes](DEVBOXES.md) host such workspaces in persistent td virtual
machines on the builders, managed from the forge's site and reached
through it over end-to-end SSH.

Use the provider's unmodified client and its own login flow on the
worker. The forge never collects subscription tokens. Unattended jobs
require a separately configured automation mode permitted by that
provider, with a budget, concurrency cap and cancellation. Terminal
attachment conveys no permission to automate a subscription.

## Work checks

`ready` measures what a forge request costs by counting work, never
time: a count does not change with the host's load, so a limit on it
does not flake. `td_git::meter` counts, for the process, complete
verifications (a resolution with no verified base) and the entries
they resolved, advances, objects a resolution hashed (an indexed read
hashes without counting), bytes inflated and bytes of bodies rebuilt
from deltas. The forge counts database query round trips, the rows
they return, transactions, the bytes of stored snapshots read into
memory as one pack and the bytes of pack files read whole or in part to
hash them or to compare them with others. No answer depends on the
counts; an SSH exchange sees by them that its own work goes on
("Private Git over SSH").
With `TD_FORGE_WORK` set the forge writes them on
stderr as one `td-forge-work` line when it exits, and the review
handler after each request; the totals are the process's so far.

The client tests in `tests/support/integrate/cost.rs` read those lines.
Their fixture generates a main of 3,000 commits over 256 files with
`git fast-import` from a fixed stream, so its object IDs never change;
one complete verification of it is about 18,000 objects and 13 MB of
rebuilt bodies, far from any incremental step. It needs no network,
takes under a second to generate, and lands one commit so main is a
root pack and an increment, as the live forge keeps it. To model lost
indexes, a test gives every `verified-ref-`, `verified-past-`, `verified-on-` and
`verified-root-` file a version that nothing reads. To model a deploy
that changes the index format, one rewrites them all in the previous
format. The scenarios and what each limit allows:

- After a format change: a PR page answers its first request and its
  indexes are renewed in the background; a clone, a one-commit push to a
  new branch and to one from before the change, and a preparation before
  and after main moves cost no complete verification and stay within the
  warm bounds below.
- A PR page after the indexes were lost, two first requests at once on the
  review handler's workers, each reloading through the 503 it answers
  while indexes are rebuilt: one complete verification in all, of at
  most the history the page reads. The next request verifies nothing
  complete and reads within the warm bounds below.
- A one-commit push to a new or an existing branch, with a warm index
  and after a loss once one push has paid the cold pass,
  to a branch made since and to one whose index was lost: no
  complete verification, at most 200 objects verified, 64 KiB inflated
  and 256 KiB rebuilt, which covers the new objects' delta chains.
- A new branch at main as it was one and more landings ago, back to the
  import that began it, and a forced push there: the bounds of a push on
  the current main, also for the mains before a checkpoint. After a repack
  the first push at a main from before it costs one complete verification,
  of at most that main's objects, and the next ones there stay within the
  bounds. Each of them reads at most 64 KiB of pack files to compare or
  hash, far less than main's seed, but for the one that verifies.
- A preparation after main moves by one landing, warm and after one
  cold pass: no complete verification and the warm read bounds of at
  most 200 objects verified, 256 KiB inflated and 512 KiB rebuilt.
- A fetch by a client holding main as it was 400 commits ago, inside
  the 512-commit selection: at most a sixteenth more objects than it
  lacks, by Git's own count of the pack it receives, and no complete
  verification.
- A full clone over warm indexes: nothing verified, rebuilt or joined
  in memory, at most 4 KiB inflated, and exactly main's closure sent.
- The queue, PR, commit, history, builders, publication and log pages:
  each under a pinned count of queries and rows for a queue of six PRs,
  a little above today's, and the warm read bounds.
- What [an agent reads](#what-an-agent-may-read) of six approved PRs on a
  moved main: each request under a pinned count of queries and rows, no
  transaction and the warm read bounds.
- The issue pages with 1,024 open issues of the longest text: each under
  a pinned count of queries and rows, a search and what landed included.
- The page of what landed, with 21 landings and with 61, on its first view,
  which counts the lines, and on the next: the same pinned count of queries and
  rows, no transaction, no complete verification and at most 1.5 MiB rebuilt, the
  trees on both sides of its 16 landings.
- The pages of a PR that changes two lines of a file of over 2 MiB:
  the bytes of both its sides once for each, the PR page to count the lines
  and a file page or a part of it to show them, with 256 KiB beside them.

Each limit is a constant beside the comment that says why it holds. A
change that needs more is a reviewed change: raise the constant in the
same commit and give the measured counts and the reason in the commit
message. A limit is never raised only to make a check pass.

A scenario still over a limit stays listed in the file's `PENDING`
with what remains to fix. The gate runs every ignored cost test
(`--include-ignored`), so a pending scenario still runs, and it must
still exceed a limit: it fails once its fix lands until the entry is
removed, so a guard cannot stay off by accident. Steps of the same
test that already hold are judged apart, unpended, so a pending step
never hides a regression in them.

## Comparing with stock Git

To compare the large-offset index with Git's `index-pack` on a sparse
pack, push to a main past 2 GiB, rebuild its index, clone, check and
repack it, allow 8 GiB of disposable disk and run

```sh
TD_TEST_TRUSTED_ROOT=private TD_RUN_CAPPED_MIB=4096 TD_FORGE_LARGE_PACK=1 \
    cargo test --release --frozen --manifest-path td-forge/Cargo.toml \
    --test client -- --ignored a_sparse_index_and_a_main --nocapture
```

The cap accommodates the test's own in-memory comparison and initial
operator import. The test samples peak RSS from procfs for the
subsequent index rebuild and `fsck`. Set `TD_FORGE_LARGE_PACK=950` for
a 945 MiB history. Ordinary tests use a small pack and also make Git
emit large-offset pointers for small offsets.

Run the on-demand release comparison from the checkout root after
building td-builder. Set `TD_FORGE_BENCH_REPO` to the absolute path of
a trusted, complete local repository with at least three commits on
the first-parent chain and within the verifier limits. Keep it stable
during the run. The fixture borrows its objects through a disposable
bare clone. No benchmark pushes to the original repository.
Set `TD_FORGE_BENCH_PATH` to a regular file in the final revision to
also compare `cat-path` and `git cat-file blob`. The trial verifies
the bytes against the source outside the timings.
For the batch comparison, select the first 32 eligible files from
the final revision in tree order. Use UTF-8 paths without CR or LF within
the path limits and blobs up to 128 KiB. Compare `cat-paths` against
`git cat-file --batch` and check the complete response against the
source outside the timings. Repeat by object ID with `cat-blobs` and
check for identical output. Skip both samples if no files qualify.

```sh
TD_TEST_TRUSTED_ROOT=private TD_FORGE_BENCH_REPO="$PWD" cargo test --release --frozen \
    --manifest-path td-forge/Cargo.toml --test client -- \
    --ignored --exact perf::compare_git --nocapture
```

The private test root gives the database a trusted socket directory
and hides the host's `/tmp`. Use a repository outside `/tmp`. Each
round runs both servers in alternating order on fresh stores.
The installed Git client pushes `HEAD~2`, then pushes `HEAD~1` and
`HEAD` to a branch forked at the first commit. Compare `fork-ref` with
an atomic `git update-ref --stdin` source verification and creation.
Compare local branch listings, discovery for the selected ref and a
bare single-branch clone at `HEAD~1` over local Git protocol v0. After
the final push, repeat the push with nothing to send and fetch the
update into that clone with automatic maintenance disabled for the fetch.
Compare `diff-paths` with the raw recursive Git tree diff between
`HEAD~2` and `HEAD` and verify the result against the source.
When both submitted commits have one parent, compare `review-base`
with `git merge-base` for the two tips. Also compare `series`
with `git rev-list --reverse` followed by `git cat-file --batch` on
that range and `diff-commit` with `git diff-tree --root` for the
first submitted commit. Compare `diff-series` with the same revision
list passed to `git diff-tree --stdin`. Use ranges within the series
and diff limits.

Before advancing the target, compare fast-forward candidate output
(`landing-series-ff`) to Git's ordered commit batch and incremental
export (`landing-bundle-ff`) to `git bundle create --version=3` over
the same range. Create Git's temporary candidate ref outside the
timing. Check the prerequisite and advertised ref. Verify and fetch
each bundle with Git in a fresh worker clone holding only the base
history. Check the resulting tip and run strict fsck there.
Report bundle sizes because the pack encodings differ.

For `review-overlap`, after the fetch and storage measurements,
advance the target from `HEAD~2` to a new parallel commit with the
tree of `HEAD~1` plus a target-only file. Create it in the
disposable source clone only. Compare with `git merge-base` and two
recursive `git diff-tree --name-only -z` calls followed by a component-wise comparison of the two lists.
On the same fixture compare `landing-trees` against two
`git merge-tree --write-tree` calls with explicit merge bases.
The first step leaves the parallel target tree unchanged, so use
that same target for the second call. Check both IDs against the
source trees with the extra file added by `git mktree`.
For `landing-diff` and `landing-diff-series`, include both merges
on the Git side followed by one net or two per-step raw diffs.
Warm both Git merges once before the three timings so Git can
reuse the loose result trees in all three.
Check the raw bytes, including headers for the empty first step.

Then compare the fast-forward step (`land-ff`) with
`git update-ref refs/heads/main NEW OLD`. Both have received the
complete branch. Use the initial push pack for the main bundle body
to model a shared root. Import main, prepare, record synthetic
passing evidence and approve outside the timing in the disposable
native store. Check the resulting tip and scrub the native snapshot.
This compares operator latency. Git performs a ref compare-and-swap.
The forge also verifies the additional packs, reuses the index,
checks policy and records the landing and inbox transition.
Check that no new pack is stored in this shared-root case.

For `publish-ff` and `publish-queue-ff` start each destination as a
fresh local bare copy of a repository containing only the base
history. Require the final commit to be absent. Compare Git's thin
push and v0 ls-remote readback
with native publication and a second receive-pack discovery. Both
update main at the same stock Git peer implementation. Registration
is outside the timing. Measure a single explicit publication and a
one-landing queue pass on separate peers. Each has its own Git
comparison. The forge includes recording its attempt and
acknowledgement. Always enable stage timing for each native push
to check that it verifies a suffix. Verify the sole resulting ref
and run strict fsck outside the measurement. Both implementations
time direct publication first. Compare each operation with Git.
Different cache warmth makes subtracting the two timings unreliable.
Measure local processes without SSH or network latency.

The ignored client test `perf::compare_ssh` takes TD_FORGE_BENCH_REPO
and compares stock Git clone, first push, advance, no-op push and
branch fetch on the last two commits. A local shim supplies the forced
command environment and Git's actual command text. Compare against
file transport with v0, alternating order and verifying results
outside the timed calls. These samples omit network and login time. For a separate loopback
check set TD_FORGE_SSH_BIN to the absolute directory of built td-ssh,
td-sshd and td-ssh-keygen and run the ignored private_git_over_td_sshd
client test under an unprivileged account.

Check the expected refs, the cloned and fetched
tips and run `git fsck --strict` outside the timings.

The report gives per-operation wall time including process startup,
client and server work, plus median milliseconds and the forge/Git
ratio. Values above one mean the forge took longer. Store setup and
td-db startup are outside the measurements. The forge pack sizes
measure received pack payloads, excluding protocol overhead. Report
the retained root and branch index sizes separately. An untimed replay
of a thin fetch from the first update checks the returned pack length
against the final push. The runs
share host caches and load. Repeat on an idle host before drawing
conclusions. `TD_FORGE_BENCH_ROUNDS` takes an odd count from 1 to 31
and defaults to 3. Without an input repository the test skips the
comparison. Set `TD_FORGE_TIMINGS=1` to also print forge stages in
microseconds on stderr. These include receiving the pack from Git,
verifying it, storing the pack, committing the ref and publishing
the derived index. The `command` measurement includes these stages
and waiting for the client. Timings never gate a build.

For a focused comparison use `perf::compare_push` in place of
`perf::compare_git`. It measures the same pushes, fork and listing.
It skips cloning, fetching and integration. Check both final refs and
scrub the resulting branch after timing, with `git fsck --strict` on
the stock repository. With `TD_FORGE_TIMINGS=1` both comparisons
also summarize per-push stage medians. Stages overlap. Store time
includes the raw pack digest, publication includes the database
transaction round trip, and command time covers the receiver. Sum
repeated stages within a push. Only stages present every round
have medians.

Compare the maximum push wall time and round number on each side.
At 21 or more trials, also report the nearest-rank 95th percentile.
`slowest-stage` lines describe the single slowest forge push for that
operation. Keep absent stages out of that breakdown. Independent stage
maxima could describe unrelated stalls in different pushes.

Root storage and verification can overlap. `store-root` measures
storage wall time, including any `await-verification` before linking.
An existing file or an I/O error can defer that wait until after the
storage operation.

For new packs, distinguish `pack-lookup`, `pack-write`, `pack-file-sync`,
`object-link` (link and remove the temporary name) and
`pack-directory-sync`. The sync measurements cover the blocking calls
alone. Reuse includes verification in the lookup and a directory sync.
A lost link race reports `pack-race-verify` and the winner's directory
sync. Only successful new publications report the staged file sync.

For pack indexing alone, substitute `perf::compare_index` for
`perf::compare_git` in the same command. Build one self-contained
pack at `HEAD~2` outside the timed section. Rotate the order of
Git and td-git at their defaults and with one thread. Git runs
`index-pack --strict` and td-git uses the forge scheduler or the
serial `Tip::index_pack`. Set `TD_FORGE_BENCH_SCALE=1` to include
comparisons requesting two, four and eight threads on each side.
The last column gives the observed range of td-git job counts including
the calling thread. Alternate which implementation runs first in each
pair and rotate the pairs between rounds.
The verifier can reduce this count to respect the pack's structure
and memory bounds. Each implementation reads that pack
and writes a v2 index in an empty repository. Compare the full index
bytes after each run. Git runs as a subprocess and td-git runs inside
the test process, so process startup can dominate small samples.
The validation rules differ. td-git requires exact reachability from
the declared tip. Git builds reporting `SHA1_DC` in the printed build
options check for SHA-1 collisions. td-git uses plain SHA-1.
Use these measurements to
separate indexing cost from client packing, ref updates and storage
of a newly received pack.

## Qualification

Exercise both Git hash formats against stock clients. Test malformed
packets, truncation, output failures and resource limits. Before enabling
writes, test concurrent ref updates, revoked credentials, interrupted
ingestion and restart after each durability boundary. Before public
network deployment, prove isolation from private objects and logs, and
test slow readers and exhausted worker capacity. Track push-to-fetch
latency, clone throughput, pack reuse, queue delay and replication lag
before choosing distributed storage or additional indexes.
