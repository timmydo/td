# Shared build cache and local sources

How td's host caches and landed worktrees are kept and reclaimed, what a
new worktree reuses, and
how a recipe built from the checkout's own trees is identified.
`DEVELOPMENT.md`, "Seed tables", gives the regeneration commands a change
runs; read this for disk space, cache or worktree collection, or before
changing local-source staging.

# Concurrent recipe builds

On a persistent cache miss the builder takes a file lock, then checks the
cache again. A builder that still misses holds the lock through the build
and publication. A waiter checks the receipt, registrations and outputs
against its own inputs. On a hit it releases the lock before copying
the outputs into its own scratch tree, so waiters can stage in parallel.
If the first builder exits without publishing, the next can build. Warm
hits skip the lock.

The first three hex digits of the derivation's SHA-256 select one of up
to 4096 reusable files in `build-cache.realize-locks/` beside the shared
cache. Unrelated misses with the same prefix can wait for each other.
Collection leaves these files in place. The separate store commit lock
still covers publication alone.

The builder names the recipe and lock on stderr when it starts waiting
and reports elapsed waits of at least one second. With
`TD_TIMING=1` it logs every acquisition as `[timing] realization` with
the recipe, digest and wait in milliseconds. The recipe's `persist` time
includes this wait.

# Reclaiming the shared build cache

The shared work dir under `~/.td/build-daemon/ladder-shared-v1` keeps
every output every worktree has built. Collection keeps what each
worktree's last runs needed and nothing else; there is no age window.
Every build records, under `gc-roots/`, per worktree and per target, the
store basename of each rung as its `STEP` line names it, so a build
stopped or failed part way keeps what it finished for its retry; a build
that completes replaces the record's outputs with exactly the rungs it
named. A build-run memo hit records that memo and the trees it names,
and a check's verdict memo is recorded under the check when a pass
writes it, a memo hit reads it, or a branch run defers to it. A target
the worktree builds again therefore stops rooting what it no longer
names; one it never builds again stays rooted as last built. A record
that would say what it already says is not rewritten.

Normal builds, checks (including verdict memo hits) and boot preparation
attempt that collection before taking the shared ladder lock, whenever a
record has changed since the last completed sweep. It takes the ladder
exclusively without waiting; a live build defers it to a later invocation,
and failed or deferred sweeps do not advance the shared completion stamp.
Cleanup failures warn and leave the requested operation running; automatic
reports go to stderr. No host scheduler is needed. Until some record names
an output, nothing in the cache is collected. This is not a byte cap: what
the worktrees' last runs needed can still fill the disk, and cleanup runs
only when td is invoked.

A record's worktree is gone only when git has removed it: the directory
is absent, and so is git's administrative directory for it (recorded with
the roots) from a `.git/worktrees/` that is itself visible, or that
directory's name now belongs to a worktree elsewhere. A worktree
deleted by hand stays live until `git worktree prune` removes that entry,
a main checkout is never gone, and a sweep that cannot see the repository
(the check sandbox sees only its own worktree) judges nothing gone. A gone
worktree's record still roots until a live worktree's record of the same
build or check is at least as new or already names all it names, and of several
gone ones only the newest does, so removing a worktree does not collect
what its successor is about to reuse. So a key no live worktree builds
again keeps its last gone record, one per key. Records that are never
judged gone (a main checkout, a root that is not a git checkout, the old
path of a `git worktree move`) root until their record is replaced;
removing their directory under `gc-roots/` releases them. A record from
a newer td-recipe-eval stops every sweep until this one is as new.

To see what a sweep would reclaim, or run one on demand:

```text
td-recipe-eval gc-store --dry-run
td-recipe-eval gc-store
```

`gc-store` keeps the closure of every recorded output over the cache's
reference graph — what a recorded output references stays with it — with
the receipts whose outputs all stay and the memos a record names, and
removes the other rows, trees, receipts and memos. The seed store is not
touched.

It holds the ladder exclusively, as `clear-store` does: it waits for the
running builds, checks and boots that hold it to finish and blocks new ones
while it runs, so run it when builds are quiet. A check whose verdict memo
hits never takes the ladder, and its read of that memo may overlap the memo
reaping; nothing worse than a record naming a removed memo comes of it. A
missing root costs a rebuild, never a wrong build: the cache is
content-addressed, and a missing rung cold-climbs on its next use.

# Collecting local source snapshots

Run `td-recipe-eval gc-seeds --dry-run` to count the local source
snapshots eligible for removal. Omit `--dry-run` to collect them all.
Both commands wait for the shared build area to be idle and hold it
exclusively during the scan. Run a full pass at a quiet time. The
report gives snapshot and filesystem entry counts and file blocks in
bytes. Reflinks can make that larger than the physical space freed.

Normal builds, checks and boot preparation also attempt a small batch
before taking the build lock. This is independent of output-cache
collection. A successful automatic pass suppresses another for two
minutes. Busy builds or seed publishers defer the attempt without
waiting. A batch stops after 32 snapshots or after finishing a snapshot
at least 250 ms into the scan. A slow filesystem or a large tree can
take longer. Cleanup errors warn and leave the build running.

Only directories with a store digest and a declared local source key
are candidates. Collection holds both the exclusive ladder lock and
the seed commit lock. It protects compiled pins and every registered
basename in every seed database, including other pin tables and
private run databases. A database read failure stops collection.
An unregistered snapshot qualifies after two days without changes to
its root directory. Re-interning a local snapshot refreshes the inode
change time at most hourly by setting its access time. This keeps its
modification time and content address stable. Older builders do not
refresh this timestamp. A collected snapshot is staged again from
the checkout on demand.

Collection renames a snapshot out of its canonical location before
deleting it. Interrupted removals remain under a private `.seed-gc-`
name for a later pass. Source checkouts, pinned downloads, build
roots, databases and build outputs stay in place.

# Cargo registry archives

Cargo registry archives are downloaded once per host, not once per
worktree. The vendor warms (`td-feed warm crate`, `crate-local`,
`crate-lock`) still publish each recipe's closure into the worktree's
`.td-build-cache/crate-vendor/RECIPE/vendor`, but take each locked
`NAME-VERSION.crate` from `~/.td/crates` when a copy of it, opened without
following links, hashes to the lock's checksum, and put there each crate
they had to fetch once it has passed both the index and the lock check. A
crate taken from there is checked against the lock alone, since it passed
the index when it was fetched; a stale, foreign or partial file, a link or
anything not a regular file is refetched and replaced, never used. These
copies, and the vendor set's from them, use `copy_file_range`, which
btrfs serves by sharing extents when the worktree and the cache are on
the same filesystem, so there a worktree's crates take no space beyond
the cache's; elsewhere it copies. Either way the copy is hashed before
it is published, and a clone is copy-on-write. Like `~/.td/sources` it
has no override and is not collected (delete it to reclaim the space);
unlike it, no sandbox binds it. Without a HOME nothing is shared.

The locks of td-net and td-crypto name only local crates. The host
preflight verifies the empty external source sets. They require no
registry archives or downloads.

# Compiled libraries

Cargo names a path crate by its absolute path, so nothing it compiles in
one worktree is fresh in another, and each standalone crate's `target`
compiles its own copy of every td library it uses. The Cargo groups of
`ready` and `affected-checks --run` therefore set td-builder as Cargo's
`RUSTC_WRAPPER` (`builder/src/rustc_cache.rs`), which keeps each td library
they compile in `~/.td/rustc-libs-v1` and hands it to the next compile of
the same content, in any crate or worktree of the host.

A library is keyed on the compiler and its driver library, every argument,
and the bytes of each library it links; an entry then lists each file and
environment variable the compiler says it read, by content, and all must
match. The checkout's path is replaced throughout, and the compiler is given
a crate hash and file suffix taken from the key and told to record source
paths relative to the checkout, so two worktrees compile one content to the
same bytes.
Panics and backtraces in a td library therefore name `td-std/src/lib.rs`,
not an absolute path. Restored files are checked against their recorded
SHA-256 and copied, which btrfs serves by sharing extents.

Only a library is kept: never a test, binary, build script or procedural
macro, nor one that printed a warning, read a variable naming the checkout
(`CARGO_MANIFEST_DIR`, `OUT_DIR`), read a file changed since the compile
began, or lies outside the checkout. The wrapper knows the arguments Cargo
gives such a compile; with any other it runs the compiler untouched.

Only the preflight lines that are themselves a `cargo` command use the
cache, and the test binaries they run do not inherit it.
`TD_CHECK_FULL=1` turns it off, as does a compiler wrapper set in the
environment; one in a Cargo config file is replaced for these commands. A
Cargo command run by hand, stage0, the evaluator, the `no-std` checks, the
crypto builds, recipes and images never use it: it can only change what a
preflight tests on this host. Like the verdict journal, which can already
say a crate passed, it is the user's own, and code a branch's tests run
could write it.

Forge mode (`CHECKS.md`, "Forge mode") therefore never reads the host's
cache. Its run keeps one of its own, `forge-rustc-libs` beside the views
of its crates (`CHECKS.md`, "What a step sees"), which it creates as its
Cargo groups start and removes when they end. If anything is there already the run says so and compiles every
library. No other run, branch or push can reach it, and each distinct
library is still compiled once in every check. An error in the key could
hide a failure there as on any host; `TD_CHECK_FULL=1` compiles without it.

A run sweeps the host's cache at most every six hours, dropping entries
unused for three days and then the least recently used past 8 GiB.
Deleting it costs only compile time.

# Composed release state

`./build-server-image --from-release` keeps each signed release's replay
floors and object cache in `~/.td/server-releases/PROFILE-ROOTDIGEST`
(`td-svc/DESIGN.md`, "An image from a signed release"). td-net holds the
object cache to 2 GiB, for each profile and root. Nothing collects the
directories. Deleting a `cache` child costs only a download. Deleting
`state` loses the replay floors.

# Local-source staging

A recipe built from the checkout's own trees (a `local_source`, with any
sibling `local_source_trees`) is pinned differently from a fetched seed:
DECLARATION-only, by `seed/local-source-roster.txt`, which the evaluator
and td-builder both compile in. That table records only which key stages
which paths — never a content hash — because a local source's bytes are
the checkout itself, so a committed hash would go stale on every ordinary
edit to a staged tree. Instead, both the evaluator (interning a seed) and
td-builder (independently re-deriving a `--auto` map/db entry's identity,
straight from the repository root, using the identical exclusion rule and
staging shape) re-derive a local source's identity LIVE from the working
tree on every run. An ordinary edit inside a staged tree therefore needs no
table regeneration and moves no row; only adding, removing, or renaming a
`local_source`/`local_source_trees` declaration does, and the
`local-source-roster` preflight reds naming the stale key until the table is
regenerated (`DEVELOPMENT.md`, "Seed tables", gives the command).

A key must never appear in both tables; td-builder refuses that outright,
naming the key, on every path that gates one (the keyed seed db, the
separate local-source seed db below, and a `--auto` map entry alike). The
recipe catalog declares the local-source roster, including each recipe's
sibling trees.

A local source's registration lives in its OWN per-run, disposable seed db
— never in the shared db keyed by `seed/seed-digests.txt`'s digest. That
keyed db is authenticated wholesale for every worktree still on the same
digest table; since a local source's identity does not move with that
table, an interned local-source row there would poison the shared db on
the very next ordinary edit to its staged tree, for every later
`build-plan`, on every worktree sharing the table. td-builder therefore
refuses a local-source-roster row outright if it ever finds one in the
keyed db, naming the key, and the runner interns a local source only into
its own run's separate db, removed once that run's `build-plan --auto` has
read it.

The root `TD_AUTO_REPO_ROOT` names for a `--auto` re-derivation is
anchored to the checkout td-builder was built from — its own committed
roster must be byte-identical to the one compiled in — but this is a
sanity check on an already-trusted input (the same convention
`provision_auto_vendor` uses for a rust step's committed `Cargo.lock`),
not a cryptographic proof: it catches a stale td-builder or a directory
that is plainly not the repository, not a purpose-built directory
carrying a copy of the roster.

Local-source staging excludes entries named `target`, `.git`, or
`DESIGN.md` at every depth, including sibling trees — for BOTH the
evaluator's intern and td-builder's re-derivation, from the one shared
`td_engine::local_source` implementation. Those entries are absent from
the staged build input, its content address, and the recipe-check memo
fingerprint. Design documents must not be consumed by these builds.

Staging also leaves out the top-level `tests` directory of each tree in
`TESTS_EXCLUDED_TREES` (today `td-forge`), wherever a recipe stages it,
from the same three places. Its target build compiles binaries alone,
and `trees_staged_without_tests_build_nothing_from_them` holds that the
rest of the tree embeds nothing from `tests/` (and computes no embed
path and declares no conditional path module), that its manifest names
no test target, build script or `tests` path in any spelling, and that
no recipe, recipe fixture or evaluator check body names its tests. An
edit there runs the Cargo preflights alone. The rule is not general: the
VM fixture runners compile `td-svc/tests/pair_vm.rs` and
`td-authd/tests/launch_vm.rs` from their staged trees, so a tree is
listed only once its tests are known to feed no recipe.

Other files, including README documents and licenses, remain pinned
inputs, and the checkout's dirty and untracked files are included
exactly as tracked ones are — a build reads what is on disk now, not the
last commit. Editing `DESIGN.md` alone selects no checks; the profiler
design is the exception and retains its runtime-contract checks.

# Reclaiming landed worktrees

The builder runs local worktree reclamation after a successful fetch/run
cycle of `main-integration run` using `origin`, at most once a day. It
keeps seven days of idle worktrees. Run the same cleanup independently,
including on a machine that runs no integration loop:

```text
td-builder worktree-gc --idle-days 7 --dry-run
td-builder worktree-gc --idle-days 7
```

Each pass also fast-forwards the repository's top-level checkout (its
primary worktree) to `origin/main`, since nothing else moves it and a
session started there reads its instructions. It does so only when that
checkout is on `main`, has no staged, unstaged or untracked change
(ignored files do not count), no Git operation in progress and no live
recorded td-builder run ("Stopping a run" in `DEVELOPMENT.md`), and
`origin/main` strictly contains its `main`, and then with
`git merge --ff-only --no-overwrite-ignore`, which refuses rather than
replace a local file. Otherwise it prints one line saying why it left
the checkout alone: a dirty tree, another branch, a detached HEAD or a
`main` with commits `origin/main` lacks. `--dry-run` reports the
fast-forward without making it. `td-builder sync-main [--dry-run]`
fetches and does only this, for a session to run when it starts.

The command fetches `origin/main` and checks that HEAD landed: every
commit reachable from HEAD is on main, either as an ancestor or, for a
branch the forge rebased at landing or someone cherry-picked, as a commit main lacks
for which main has, since their merge base, a commit with the same
verbatim patch id (whitespace included) and the same whole message, and
whose own change main's tree already holds in place
(merging the commit onto main from its parent leaves main's tree as it
is), since a patch id ignores where a hunk applies. None of them may be
a merge, since no patch id covers a merge's own resolution, and an empty
commit lands only as an empty one with its message. A landing amended on
the way, even only in whitespace, its message or the place of a change,
or squashed, retains the tree, and so does one main later reverted or
rewrote over the same lines, or one its author reworded before landing.
Each diff's options are given on the command line where they could
narrow it (relative paths, submodules, context). Unlanded
private HEAD reflog and worktree-ref commits, by the same rule, retain
the tree unless they also survive in the retained branch's global
reflog; ordinary amendments remain recoverable there after removing the
worktree. It keeps primary and invoking checkouts, main, rolling
workstreams, locked worktrees, and any tree with uncommitted or
untracked files or a Git operation in progress. Local and remote branch
refs and their reflogs are retained. `--idle-days 0` disables the age
check; `--dry-run` still fetches but removes no trees.
Idle age is the newest
mtime or ctime anywhere in the checkout (ignored build output included)
or its private Git metadata. Reads alone do not restart the age, and
GC's own directory reads do not make a tree active.

Before removal it inspects every visible thread belonging to the
worktree owner (any real, effective, saved or filesystem UID), checking
cwd, root, executable, open descriptors and file mappings for paths
under the checkout or its private Git directory. Other users' processes
are outside this maintenance check. An unreadable owner process retains
the tree. A procfs mount using `hidepid` is refused because it may omit
processes entirely. Run from the host PID namespace. The integration
runner Git-locks its own detached cache tree. It repeats the checks and
lock listing before `git worktree remove`, without force. This is
maintenance of trusted local checkouts during a quiet period; an
uncooperative writer can start after the last check. A Git lock is the
way to reserve an otherwise idle tree. A repository-wide file lock
prevents overlapping builder GC passes. A pass unlocks it before
closing it: the lock belongs to the open file, and a child forked
meanwhile holds a copy of that until it execs.

# Build output of idle worktrees

Builds leave gigabytes behind in each worktree. `ready` therefore begins,
also with `--record-only`, by removing the build output of worktrees of
this clone that nobody uses. It is on by default; `git config --local
td.cargoCacheGC false` turns it off. A forge guest and a check host do not
run it. Run it by hand, over all worktrees, with

```text
td-builder worktree-gc --landed-caches --dry-run
td-builder worktree-gc --landed-caches
```

which also says why each other worktree keeps its output, and of one that was
used lately when, by what, and for how long that counts. A worktree
loses it an hour after the last use if its work is over: it has landed, by
the rule below, and the worktree is clean, with no Git operation in
progress. Any other loses it three days after the last use, changed files
or not, since only build output goes. In both cases

- nothing in it and no file of its private Git metadata changed for that long,
  and in the second no program in its build output ran, as the disk noted (a
  mere `git status` is no use);
- it has no Git lock and no recorded run that still goes on;
- no process of its owner uses it, looked for as above: a shell or an
  agent that is open there keeps it.

If the disk of the clone has less than 40 GiB free, the command goes on,
after all that, with the worktrees unused for at least a day, the longest
unused first, until what went makes up for what lacks. It goes by the
sizes of the folders, so a dry run names the same ones. Files that share
their blocks free less than their size, and the next pass takes more. A
check of the forge needs 32 GiB, and builds go on beside it. No worktree
used within a day loses anything unless its work is over or, as below, only
waits for its check: a night is no end of work, and a disk may note only
one run of a program a day. The pass of `ready` does not do this, as it is
too short to compare all worktrees.

If that is not enough either, worktrees go whose push only waits for its
check, the largest first and again only until there is room. The caller
names those pushes in the environment variable `TD_WAITING_PUSHES`, a line
`COMMIT refs/heads/BRANCH` for each. The forge's worker sets it, for this
command alone, to what the forge tells it (`td-forge/DESIGN.md`, "What a
machine reports"); without it this step does nothing. The list is only
advice. The worktree itself must stand at exactly that commit on exactly
that branch, be clean, with no untracked file and no Git operation in
progress, and be unused for an hour, and all the rules above hold for it
too. Its work is done, so what goes costs a compile only if the push comes
back. The log says of each that it "waits for its check".

What goes is build output that the next build there makes again by itself
and without the network, release outputs included:

| Folder | Made by | What it costs again |
| --- | --- | --- |
| `target` at the root, in `net` and in top-level `td-*` crates | Cargo | compiling; `td-builder` itself first, as Cargo runs tests through it |
| `crypto-target` | `td-builder`'s builds of the crypto crates | compiling |
| `target` and `home` in `recipe-eval` | `td-builder`, for the recipe evaluator | compiling it |
| `native-vendor` | `td-builder`'s offline Cargo builds, from the archives in `crate-vendor` | unpacking |
| `crypto-rust-VERSION-HASH` | `gate-crates crypto-portable-prepare`, from the archives it is given at each call | unpacking |
| `native-vendor-N-N`, `crypto-home-N-N`, `crypto-portable-N-N` | a run that was killed | nothing |

All but the first are below `.td-build-cache`. The list is `OUTPUT` in
`builder/src/worktree_gc.rs`, and whatever is not on it stays: scratch,
review traces, logs, verdicts, `crate-vendor`, whose archives may need the
network, `crypto-artifact-HASH`, which is a result that people cite, and
`stage0`, which is small. Each folder must be a real directory; no
symbolic link is followed. A `target` must carry Cargo's tag, so one that
only holds a copied `td-builder` stays. If Git tracks a file in a `target`
or in `.td-build-cache`, or does not ignore them, all stay.

The primary and the invoking checkout, code and branches stay. An agent
that returns to such a worktree compiles again. Lock the worktree with Git
to keep its folders, for instance where a script runs a program from them.
Each pass names the folders that it removed with their sizes, and a dry run
those that it would remove.

Work counts as landed here when none of the commits main lacks is a merge
and main has, since the merge base, a commit with the whole message of
each. Removing a worktree asks for the same patch in the same place too,
since a wrong guess there could lose work. Here it costs a rebuild. The
stricter rule would keep most folders: a landing on a newer main can
change a patch, and any later change to the same lines hides its place.
A landing with a reworded message is not found by either.

A worktree whose HEAD is a commit of main has no work to judge, and may
have been made for work to come. It counts as landed only if the reflog of
its branch, or of HEAD where it has none, shows a commit made there and
the newest of them has landed. Otherwise it waits three days, like unlanded
work.

An automatic pass begins at most once an hour in a clone, and starts on no
further worktree after four seconds. The next goes on after the one it
stopped at, so each has its turn. It prints only what it removed.
It does not fetch: a landing counts once this clone has it. A busy
repository GC lock leaves the pass to the next push.

The command ends with a line `build-folders MIB BRANCH` for each worktree
that keeps some, the largest first, or with the folder's name where no branch
is checked out. That counts a file with several names once in all, and shows
what to remove by hand. Other cleanups need not wait for the count.

A check worker of the forge runs the command over all worktrees once an
hour, and when its disk lacks room for a check, in the clones it is given
(`td-forge/DESIGN.md`, "Room on the disk").

Two rules are laxer than for removing a worktree, as nothing is lost. A
process that the kernel hides from its own user, such as ssh-agent, does
not keep the folders. And a removal that is interrupted leaves a `target`
without fingerprints, which Cargo builds anew, or `cleared-N-N` in place of
a folder below `.td-build-cache`. A later pass removes both.

# Idle Cargo caches

A linked checkout can retain its history and still release old compiler
caches. To preview eligible files across the local repository, run

```text
td-builder worktree-gc --cargo-cache-only --idle-days 2 --dry-run
```

Omit `--dry-run` for a one-time sweep. This mode does not fetch, remove
worktrees or require a landing. The default age is seven days. Two days
is the minimum. The reported sum of file blocks can exceed the physical
space reclaimed where files share storage.

To enable a sweep with a two-day idle threshold at most once a day in
this clone, run `git config --local td.cargoCacheGC true`. Disable it
with `git config --local --unset td.cargoCacheGC`. The first local
`ready` with selected checks attempts it before forwarding to the check
host. A busy repository GC lock or a cleanup error leaves the checks
running. After a complete sweep a timestamp in the common Git directory
suppresses further automatic sweeps for 24 hours across worktrees.
There is no timer or background process.

The sweep skips primary and invoking checkouts, worktrees with recent
private Git metadata, and trees with tracked
or nonignored files in the target paths. Worktrees must be registered
under their canonical paths. Rolling and unlanded branches are eligible.

Git locks and recorded runs reserve caches. The cache-only sweep makes
one exception for a Claude agent under the primary checkout's
`.claude/worktrees/agent-a…`. Its Git lock must name that agent and
predate the current boot by both modification and inode change times.
The recorded PID must be gone. Every remaining run record must also
predate boot and identify a different boot. The sweep reports these
locks and leaves them and the run records intact. The ordinary idle and
compiler lock checks still apply. Whole-worktree cleanup respects every
Git lock.

The sweep looks under Cargo-tagged `target/debug` at the root, in
`net` and in top-level `td-*` crates. The same rules cover the default
crypto Cargo cache at `.td-build-cache/crypto-target/<host>/debug`
for x86-64 Linux GNU and musl. The host directory must carry the tag.
Vendor trees, custom target directories and host build scripts outside
the triple directory stay untouched. It requires all three lock files
used by the host Cargo (.cargo-lock, .cargo-build-lock and
.cargo-artifact-lock) and takes their locks without waiting. A missing
lock file skips that target. Both modification and inode change times
must be old enough.

In top-level `td-*` crates the sweep also checks Cargo-tagged native
fixture build directories at `target/td-native-fixture/<sha256>/debug`
(`TESTING.md`). With separate build and output directories Cargo keeps
only `.cargo-build-lock` in the build directory. The sweep requires
that lock and skips the fixture if its disposable `out` target exists.
The same age and artifact checks apply.

Cargo before 1.101 puts the output of every unit in one folder, `deps`,
and what it remembers of each in `.fingerprint/PACKAGE-HASH`. Newer ones
have a folder for each unit, `build/PACKAGE/HASH`, with `out` and
`fingerprint` in it. The sweep knows both, and both in one target: it
judges `deps` and the units' folders each by itself.

- In `incremental` it takes the completed rustc session lock without
  waiting and leaves sessions with unfamiliar entries in place.
- Before pruning artifacts it removes idle library and test fingerprints
  whose executable, rlib and rmeta are already absent. Each must have
  matching dep-info beside where those were and exactly the four expected
  regular files with no other hard links, or a fifth with what the
  compiler said. This leaves newly orphaned fingerprints for a later sweep
  and keeps dry runs consistent. Removing these small files can release
  filesystem metadata even when the data space they occupy is small.
- When the whole `deps` directory is idle, or the `out` of every unit, it
  removes hashed executables, rlibs and metadata there with matching
  compiler dep-info and file headers, in a unit's folder only those with
  its own hash. Symlinks, files with multiple hard links and what a build
  script wrote are excluded. The sweep also keeps `td_crypto` test
  executables because a direct mail test can still launch its TLS peer
  after the Cargo build locks drop.

Named debug binaries, also where Cargo keeps their other name, release
outputs, source files, Git history and review logs stay in place. The next
build of an affected crate may need to recompile it.

Use this in trusted development checkouts. The locks coordinate with
builds. They cannot protect against a writer replacing a directory during
the sweep. Lock a worktree with Git to reserve its caches.
