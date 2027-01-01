# How checks are selected, reused and scheduled

`DEVELOPMENT.md`, "Ready", gives the pre-push workflow. This document is
the mechanism behind it: how `ready` and `td-builder check` reuse earlier
passes, scope the recipe checks to a branch's changes, defer work to
main, share the per-user check host, and record the signals they send.
Read it when a check ran or did not run unexpectedly, or before changing
any of these mechanisms.

# Host preparation and sandbox gates

`td-builder check` expands the requested goals and their dependencies and
applies `TD_CHECK_DISABLE` before preparing the selected gates. The host
runs compiler work. The gate sandbox gets the worktree, the static stage0
store item and a PATH pointing at a nonexistent directory. It gets no
host toolchain. Sandbox gates read the placement under
`.td-build-cache/stage0` in this checkout. An alternate `TD_STAGE0_BASE`
is rejected because the sandbox cannot assume access to another cache.
A request combining host-only goals with integration goes directly to
the oracles after the host preflight.

* `cargo-test` runs the host Cargo preflight. Plain `check`, `check-engine`
  and an explicit `cargo-test` request select every workspace and roster
  command. A branch that already ran the preflight keeps its path-selected
  commands and reader closure. The preflight enforces allocation and lock
  policy, formatting, frozen tests and Clippy, native fixtures, offline
  crypto wrappers and declared no_std checks. The workspace tests must
  report a positive passing count. The roster supplies the crate and
  action for each command. Selection, grouping and scheduling use those
  fields. The rendered command remains the execution and journal format.
  Only individual commands get preflight verdicts. No aggregate gate
  pass can turn a narrowed run into full roster coverage.
* `stage0-cold-start` makes a fresh placement in a private user and mount
  namespace, hiding any existing `/var/guix` behind an empty directory.
  Its canonical path must match the warm placement. Both host stage0
  builds disable local ThinLTO because LLVM can give promoted symbols
  different names across build directories. The sandbox checks
  the cold ELF and sentinel, compares both self-only closures and probes
  absent, invalid and populated reference-scan seeds and re-placement.
* `recipe-rs` runs the recipe tests for the static control-plane target
  with the evaluator build's compiler and linker settings. The tests
  must report a positive passing count. The sandbox
  checks the placed release ELF and exercises `list`, `emit` and rejection
  of an unknown `build-run` target.

The two stage0 builds of `stage0-cold-start` are the only two of one
compile in a run, and both are needed: equal bytes from two independent
builds are what the canonical path compares. The evaluator's release build
and the tests of `recipe-rs` are other compiles, of another crate and of
another profile. Each of the four takes, beside the request's own grant,
idle memory of the host's pool at 2 GiB for a build job, up to one job for
each CPU, and returns it when Cargo ends (`compile_grant`,
`builder/src/check_memory.rs`). In a check guest that is all of the pool
while the request holds nothing but its base, as it does once the
preflights ended: five jobs on 16 GiB and eight on 24 GiB with eight CPUs,
where the base alone pays for one and two. Elsewhere, and beside the
preflights, one base and one gate grant stay free for a peer. It never
waits for memory, and a build job changes no output. The loan is bounded
twice: it holds the pool's tokens, which leave out the host's reserve, so
no other work is admitted to the same memory, and it is given only while
that much is really available. A build job is counted as 2 GiB, as in every
other grant.

The hosted sandbox portions of `stage0-cold-start` and `recipe-rs`
each request one 1 GiB memory token. These gates are blocking.
The `build-recipes` prelude, `sandbox-hardening` and
the current store checks each use one token too. They exercise prepared
tools and small fixtures. The process and descendant tree limits both
respect that smaller grant. The runner names these gates individually
so new gates default to the standard grant used by `recipe-checks`.
Host provisioning failures stop the request.
Exit 69 from a gate follows the same failure rules as any nonzero exit.
Individual recipe checks can still report genuine host gaps. A partial
recipe run names them and emits `[td-gates-skipped:re#469]`. The journal
scans raw log bytes and withholds a pass on that marker or a read error.

# Measuring the check loop

Run the usual `td-builder ready`, `td-builder affected-checks --run` or
`td-builder check`. Look for `[check-time]` on stderr. Each process
reports elapsed milliseconds at completion, including failures. The
client's wall time is the end-to-end measurement from dispatch, excluding
any initial Cargo build of td-builder. Queries, help and record-only runs
are excluded.

The `io`, `cargo_workers_io` and `gates_io` fields report host-wide
Linux I/O pressure during the matching wall, Cargo worker and gate
intervals. The builder samples cumulative `/proc/pressure/io` counters
at the boundaries. Each object gives `some_ms` (at least one task
stalled on I/O) and `full_ms` (all non-idle tasks stalled on I/O).
Compare each with its own interval, for example `gates_io.some_ms`
with `gates_ms`. Full stalls are included in some stalls. Other work
on the machine contributes to both. A missing phase, unavailable
reading or counter reset yields `null` and no stderr fields for that
interval. These measurements never affect scheduling or verdicts.

`cargo_workers_cpu` gives what the machine's processors did while the
Cargo workers ran, from `/proc/stat`, summed over the processors:
`total_ms`, and `idle_ms` of it with nothing to run, waits for storage
included. In a check guest, a large idle share means that more lanes or
build jobs would help if memory allows. It is `null` where it could not
be read, and stderr then has no `cargo-workers-cpu` fields.

The history also records host-wide `disk` deltas from `/proc/diskstats`
over the whole invocation. Divide `write_ms` by `writes` for mean write
request time in milliseconds when the count is positive. Use `read_ms`
and `reads` likewise. Concurrent requests overlap. Compare `write_bytes`
and `read_bytes` across similar runs, allowing for delayed writeback
and unrelated activity. Count only whole NVMe namespaces and sd, vd
and xvd disks, excluding their partitions and stacked mapper devices.
An unavailable sample, changed device list, reset or overflow gives
`null`. The sampler accepts up to 16 such disks in under 16 KiB of input.

`btrfs_start` and `btrfs_end` describe the filesystem containing the
working directory. They report logical data and metadata totals and
usage across profiles, plus the global reserve size. For an early
warning compare `metadata_headroom_bytes` (metadata total less used
and the full reserve, floored at zero) with previous runs. This
estimate excludes potential new block groups and cannot account for
all pending reservations or transient lows during a run. It does
not measure unallocated device space or guarantee a write will fit.
Unavailable or mixed data/metadata readings give `null` independently.

Standalone `build-with-budget` runs use the same history. On the host,
`plan_wait_ms` covers compiler grant acquisition after base admission
and `plan_grant_mib` is the resulting compiler budget. Compare the host
interval with gate waits to spot overlapping image builds. A nested
wrapper reuses its parent's grant and adds no timing row.

For history across worktrees use `tail -n 30 ~/.td/check-time.jsonl`.
Each line carries the same run ID as stderr, the process start time
(`at`, Unix seconds), command, role, success flag and timings. Group by
`run` even when concurrent runs interleave. Compare like commands and
separate successes from failures. In a typical ready run read the three
rows from the outside in.

The `cgroup` field records the process's observed `session` or
`builders` leaf under its own td workload account, or `admin-build` for
the dedicated source update worker. Other placements and unreadable
membership give `unknown`. At startup the check host
in a native development sandbox writes its own membership through
`/run/td-builder-join` and verifies the move before spawning workers.
The client stays in `session`. Compare client and host rows for the
same run to check deployment. A missing mount leaves the host where it
started. A failed move is logged and checks continue. Placement alone
does not imply that the kernel enforces any I/O limit.

- The client covers local validation, selection and forwarding.
  Subtract the hosted ready wall time from `forward_ms` to estimate time
  outside the hosted command, including queueing, startup, transport and
  teardown. An empty local selection has no host row.
- Hosted ready repeats validation and selection, then runs preflights
  and the selected targets. Within `preflight_ms`, `cargo_setup_ms`
  includes the worktree lock, journal lookup and scheduling.
  `cargo_workers_ms` measures all parallel lanes together. Within it,
  `cargo_db_wait_ms` measures time blocked behind another worktree's
  td-db-server tests. `cargo_db_run_ms` covers the Cargo test command
  itself, including compilation and failed attempts. Both are zero
  when the command is skipped or reused. Compare
  `cargo_reused` with `cargo_selected` to distinguish warm and cold runs.
  An early failure can leave selected commands unattempted. The
  `cargo_host` prefix identifies the binary-keyed host journal key,
  including the builders and environment. Zeroes indicate no key.
  `cargo_misses` counts the plan before execution. After a failure,
  later commands in the group can count as misses even if never
  started. Unreached planned hits count in neither field. A forced run
  counts all commands under `forced`.
  Otherwise the categories are exclusive, in this order.

  - `unavailable` means no worktree lock, journal, tree or host key.
  - `empty` means no lines read for this key, including read errors.
  - `blocked` means a fail or interrupted-run marker on this tree.
  - `affected` means a compared tree had a pass, but the selection
    could not clear this command for reuse.
  - `not_compared` means passes existed only outside the comparisons
    that succeeded, including unmapped changes and the search limits.
  - `no_pass` means no standing pass in this host journal for the command.
- When hosted ready ran its targets beside its preflights ("Targets
  beside the preflights"), its `targets_ms` lasts until both phases
  end and so covers `preflight_ms`; the check's own row, under the same
  run, gives the targets' wall time.
- Inside `targets_ms`, the hosted check reports provisioning of stage0
  and the evaluator (`stage0_ms` and `evaluator_ms` within
  `provision_ms`), host work in `preflight_ms`, warming inputs and
  computing the journal key, then
  `gates_ms` for the sandbox. See the worktree's
  `.td-build-cache/gate-timing/run-*.log` for individual gate spans.
  A hosted gate records an `ADMIT` row with the elapsed nanoseconds
  spent acquiring its memory grant and the grant size in MiB. Run
  `td-builder check gate-timing-report` to see these as `WAIT_MS` and
  `GRANT_MIB` alongside execution time in `SECONDS`. A dash means no
  admission data. Waits exclude time before a worker picks the gate
  and can overlap other gates. Only execution time sets priority and
  timeout estimates. See the recipe-check history below for cache
  misses. Runs requesting the
  post-landing tier use `check integration` as their command. Its
  oracle time is included in wall time and broken down separately in
  the recipe-check history.

These spans nest. Adding them counts work multiple times. Zero can mean
a skipped phase or less than a millisecond. History is best effort and
append-only. Missing or unwritable HOME, interruptions and a host request
at its environment limit can leave incomplete groups. No check reads it.

## Cargo command timings

Match the `run` in `~/.td/check-time.jsonl` to the first field in
`~/.td/preflight-verdicts-v1/command-times`. Each tab-separated row
records one completed command, including failures. The fields in order
are run ID, zero-based lane, start offset in milliseconds from the
start of Cargo workers, elapsed milliseconds, verdict code (zero for
pass), tool access, tool milliseconds, consumer milliseconds and the
canonical command. Starts follow any database lock wait. Commands in
different lanes can overlap.

For native compositor tests, `build` identifies the caller that built
the tool and `lookup` includes any wait for that same build. Consumer
time includes Cargo preparation, test execution and any fixture checks.
Both intervals are within the command's elapsed time. A dash means the
command did not reach the tool. Values below one millisecond round down
to zero.

Reused commands have no row. Recording is best effort under the same
worktree hold as the scheduling estimates. Commands with tabs or line
breaks are omitted. After the file exceeds 2 MiB, the journal keeps the
newest complete lines fitting in 1 MiB. No scheduling or verdict decision
uses these rows.

## Host tool placement

`stage0_source` and `evaluator_source` report `local` for a worktree memo,
`waited` for a memo found after taking the placement lock, `shared` for
a copy from another check, `built` for a compile, `failed` for a placement
error and an empty string for a skipped placement.

On a local miss, the host check prelude can reuse the last successful
static build of each tool in `~/.td/check-tools-v1`. Each slot has a
single writer and at most one temporary file. This uses the same trusted
user as the local build caches. HOME and the cache directories must
be owned by the current user and deny group and world writes. Sharing
requires a matching control-plane target and checkout-relative source
digest, including repository and ancestor Cargo configurations. The
release evaluator build starts with a cleared environment like stage0. The
copy must match its SHA-256 and pass the static
ELF check. Stage0 also needs existing lineage for the copied tree before
it may execute. Each checkout retains its own store, database, binaries
and memos. A cache miss falls back to the normal build. Standalone
placement commands, `TD_CHECK_FULL` and forge mode do not consult the
shared slots, and forge mode does not consult the placement memos either
("Forge mode").
For `stage0-cold-start` both stage0 builds must come from this checkout.
The warm baseline ignores shared slots and rebuilds any worktree memo
whose origin is shared or unknown. This keeps toolchain and path
differences out of the exact comparison. The evaluator can still reuse
a shared build independently.

With `--resume` (including `ready`), the cold leg can reuse one independent
compilation from this checkout's `.td-build-cache/stage0-cold-compile-v1`.
It still hides Guix and provisions the tools. In addition to the shared
slot's input checks, the key binds the checkout path, provisioned PATH,
invocation paths, resolved paths and contents of Cargo, rustc and the C
compiler, and the running warm builder's digest. The checkout and cache
directories must be user-owned without group or world write access.
Only a cold build identical to that builder can populate the slot.
A hit needs matching bytes, a static ELF and prior
builder lineage. Every run places into an empty store and database and
runs the sandbox checks. Plain checks, forge mode and `TD_CHECK_FULL=1`
compile the cold leg from scratch, dropping the old binary before the
attempt. Use `TD_CHECK_FULL=1` after host changes such as a sysroot
update that may leave the compiler executables unchanged.

# Reusing passes

## Gate verdict journal

`stage0-cold-start` and `recipe-rs` always inspect the artifacts from
this run. Neither uses a gate verdict. For the other sandbox gates,
`ready` gives `td-builder check` `--resume`, whose journal
(`.td-build-cache/gate-verdicts/`) keys each pass on HEAD's tree, the
dirty diff and untracked files, the recipe-checks scope, and the bytes of
the td-builder whose gate bodies ran it. HEAD's tree, not HEAD: no gate
reads history or a message, so a run stopped to amend a commit message
and started again runs only the gates it had not passed. A gate that
runs first drops its pass under every key, so a rerun that fails or is
stopped leaves nothing to resume, and a pass with unprovisioned checks
inside it is not journaled. Forge mode ignores `--resume` ("Forge mode").

## Preflight Cargo profiles

The host Cargo groups and `net-test` default to line tables for
backtraces and no incremental compilation. Cargo's test profile
inherits these dev settings. This limits disk use across standalone
crates and worktrees at the cost of recompiling more after some edits.
Direct Cargo commands, isolated crypto builds and release profiles
keep their own settings. For full debug information and incremental
rebuilds, run

```text
CARGO_PROFILE_DEV_DEBUG=2 CARGO_PROFILE_DEV_INCREMENTAL=true td-builder ready
```

The Cargo groups also take unchanged td libraries another crate or worktree
compiled, in forge mode only another crate of the same run
(`BUILD-CACHE.md`, "Compiled libraries").

These defaults override Cargo config files. Explicit environment values
take precedence and enter the Cargo groups' host key. The network tests
run separately and do not use the verdict journal. When a selection
includes both `cargo-test` and `net-test`, the dispatcher runs the
network tests after a successful Cargo preflight. Its repository-wide
format verdict covers both, including when reused. A forced run executes
the format check once. A selection with only `net-test` still runs its
own format check.

## Preflight verdict journal

The cargo preflights (each crate's tests and clippy, the workspace's, the
format check) share one journal per host, `~/.td/preflight-verdicts-v1`,
and say which they reused. Each command's verdict is recorded against
the worktree's content as a git tree (the worktree's index with every
tracked and unignored untracked file as it is added over it, written
through a private copy beside the real index), so any worktree of the
repository can diff against it: `fail` before the command runs, and
again if it reds, then also on each tree whose pass vouched for it here;
`pass`, as its group finishes, once it passed on content unchanged since
the run began. A command whose newest verdict on this tree is `fail`
runs, and no pass on any tree answers for it. Trimming ages verdicts out
oldest first, a `fail` with the rest. Otherwise it is not run again when it
passed on this host on this tree, or on a comparable tree whose
changed paths leave it out of the Cargo selection. Forge mode reads no
verdict from the journal ("Forge mode", "Reused passes").

For journal comparisons a document (`.md`) inside a roster crate counts
as any other file of it, even when branch selection ignores it. Tests in
td-photo and td-pdf read their designs. The owner, whoever reads the
file, the workspace and formatting still run for that comparison. Any
other document, such as `AGENTS.md`, owes the workspace, formatting and
the crates that may read it ("What a crate's legs read"). Every other
path must map to a check; one that does not, or that the narrowing does
not recognise, prevents reuse. An unknown command carries only on the
identical tree.

Of the newest 64 trees with a standing pass, the eight
nearest are weighed. A host file is trimmed to its newest 4 MiB once it
holds twice that. The key adds what picks and configures the toolchain:
the `rustc` cargo would run, `cargo`, `clippy`, `rustfmt` and `cc`
versions, every `CARGO_*` and `RUST*` variable but those that set only
parallelism or output and those `cargo run` sets for the td-builder it
starts, `TD_RUST_HOME`, `TD_CC_HOME` and the memory cap, every cargo
config that exists above the repository or in `CARGO_HOME`, and which
`dav1d` (for td-photo's decode oracles) is first on `PATH` with its
`--version` output, or that there is none. Commands are journaled with
this td-builder's path spelled `td-builder`.

Each command is journaled under one of two keys, which differ in how
they name the builders: this td-builder and the test runner
(`target/release/td-builder`, which the repository's cargo config runs
tests through).

- An engine-keyed command is a plain `cargo test --frozen` or
  `cargo clippy --frozen` of one roster crate whose canonical line is
  the line it runs, names no builder, and whose crate is not
  builder-coupled. Its key holds both builders' engine fingerprints
  (`td-builder engine-fingerprint`): the digest of every builder source
  outside `engine_set::HOST_ONLY` and `engine_set::SCHEDULES`, plus the
  engine's and the files it
  includes. A runner is asked for its own; one that cannot answer is
  keyed by its loaded segments. The key also holds
  `PREFLIGHT_RECORDER_DIGEST`, the digest of the host-only code that
  judges, records and keys a verdict or decides which key a command
  takes (the group runner, the journal, the content tree, the host key,
  the coupling scan; `PREFLIGHT_RECORDER` lists them), which
  `the_preflight_recorder_digest_is_pinned` holds to those sources. In
  a comparison under this key a path under `builder/` is set aside:
  with nothing else changed every such command is cleared, otherwise
  the rest narrow as usual, and the nearest trees are those with the
  fewest other paths.
- Every other command, the workspace's, the format check, the crate
  drivers and every leg of a coupled crate, is binary-keyed: its key
  holds both builders' loaded segments. Two worktrees' builds of the
  same sources differ only in local symbol names, which the loader
  never reads, so they share passes; builders built from different
  sources do not. A comparison under this key whose paths include one
  under `builder/` clears no coupled crate's leg.

A crate is builder-coupled when its comment-stripped sources, with
every file they include but another roster crate's own sources, name
`td-builder`, `td_builder`, `TD_BUILDER` or a path into or ending at
`builder/`, joined in a `concat!` or split across literals; when they
hold a bare `"builder"` beyond two pinned ones (td-compositor's launcher
word and td-authd's refused selection); when its manifest does in
either quoting; or when it cannot be scanned completely. A crate that
reads a coupled crate, by the reader graph or by naming its directory
in that expanded text, is coupled too. The workload builder's join
socket path, `/run/td-builder-join` ended by a quote or whitespace, is
not a name. If the roster or its reader graph cannot be read, every
crate is coupled.

Why an engine-keyed pass survives a builder change its engine and
recorder do not see: what decides its verdict is the crate's own files,
the toolchain and host the key holds, and the code that runs, judges and
records it. `host_bin::run_preflight_line` spawns it with
`host_bin::preflight_environment`, `host_bin::preflight_status` judges
it and `run-capped` runs its tests, all engine code under the
fingerprint; the rest is under the recorder digest. Other host-only code
decides only whether the command runs, when, with how many jobs, and
what this run reuses: the command line it spawns is the journal's own
key, and its schedule changes no verdict. A reader's narrowing decides
only its own reuse, as it does under either key.
`engine_sources_never_name_a_host_only_module` holds that no engine code
names a host-only module, that no host-only module uses a linkage
attribute or `unsafe`, and that none calls a process-state mutator
(environment, directory, descriptors, namespaces, mounts, session,
limits, priority) whose effect a spawned command would inherit, but the
`stage0-place-without-guix` body, a verb run in a process of its own.
The reader graph the coupling closure walks is the one narrowing already
trusts for every crate under either key.
An uncoupled crate neither runs a td-builder nor reads a builder file,
so a builder path cannot reach it except through those binaries.

The journal lives outside `~/.td/build-daemon`, which build sandboxes bind
writable; without a HOME nothing is shared. Cargo tests run unsandboxed
as the user, so any branch's test code could write a pass every worktree
on the host then reuses; the journal is the user's, like the rest of
`~/.td`.

A run holds a lock in `.td-build-cache/preflight-verdicts/` throughout,
so a second run in the worktree waits. Other worktrees can run in
parallel. A red recorded after a concurrent pass still outweighs it. A gate
does not recheck the content, so do not edit a worktree under a running
`ready`. The journals do not see the rest of the host; `TD_CHECK_FULL`
runs every gate and preflight and compiles every library, forgetting each
gate's pass and marking each preflight `fail` on this content before it
runs.

## Live job output

The forge ready child sets `TD_CHECK_FORGE_LIVE_LOG=1` to forward
Cargo, native test, provisioning, gate and recipe-check output as it
arrives. Partial lines can arrive before the command exits and parallel
jobs can interleave. Recipe checks opt into the evaluator's existing
live build-plan progress. Commands that buffer their own output still release
it in batches. The normal CLI keeps grouped output.

Keep the verdict inputs independent of the displayed stream. Count
passing workspace and evaluator tests on the command's own output.
Scan recipe sentinels on the original streams, including across read
boundaries. Follow gate logs with an independent reader and drain its
unread tail at completion. Keep the complete file for the gate's
partial-coverage check. The checkout-built runner must support the
flag for gate output to arrive incrementally.

## Preflight lanes

The preflights run as cargo groups, one per crate, one for the
workspace and one for every `no-std` check (`DEVELOPMENT.md`, "Which
libraries build without std"), up to a quarter of the CPUs (at most four)
at a time. The `no-std` checks share one probe, so a dependency is
checked once a profile rather than once for each library above it, and
each still has its own verdict; a failure does not stop the ones after
it, as it does in the other groups.

Hosted, the request's base grant, or the twin of it the preflights run
on beside the check targets, pays for one lane, with as many build jobs
as it pays for at 2 GiB a job (and no more than the CPUs the targets'
jobs leave, over the lanes). When that is one job, the lanes may number
half the CPUs the targets leave, still at most four.
Each further lane borrows that lane's tokens, all or none and without
waiting, from those no request holds beyond one base and one gate grant,
and none under memory pressure.

When the pool lends too little to beat the base grant split between
lanes at a job each, the run takes that split. While more groups remain,
a worker that ran a command returns one loan at the end of its group and
tries to borrow it again if the current lane count exceeds the width
that split could support. Groups answered entirely from the journal skip
this step. The same reserve and pressure checks apply. If the pool
cannot renew the loan immediately, the worker reports the return and
retires for this preflight. Other workers go on meanwhile with their
existing job counts. Each lane that finds no group left returns one
borrowed grant, so the lanes still running hold what they need beyond
the base. Groups a journaled pass answers in full take no lane.

The lanes share their build jobs through one jobserver
(`builder/src/affected/shared_jobs.rs`), named in `CARGO_MAKEFLAGS`:
each running cargo has one job and takes the rest while it compiles, so
a lane that is testing leaves its own to the others. A lane takes its
jobs out before it returns its loan. While other lanes' builds hold them
it keeps the loan: between groups it runs on without the renewal above,
and at its end it waits for them. A finished lane leaves its job to the
others when the run has no loans, and also in a Forge guest, whose run
keeps the loan that pays for it. When the check targets finish before
the preflights, the jobs their grant pays for join the shared ones and
speed up a build already running. Without a jobserver each cargo keeps
its lane's job count. An inherited one is never used.

A Forge guest serves one request, so its lanes keep back nothing for a
peer:

- They may number half the CPUs whatever a lane's jobs, at most four.
- Beside the check targets they borrow all but one gate grant of what the
  targets' base and its twin leave. A gate thus always finds its grant,
  whether it asks before the lanes or after them. A guest with 16 CPUs
  runs four lanes of two jobs on 40 or 48 GiB, and two on 28 or 32 GiB.
- Without targets beside them they leave only what the first lane needs
  beyond its base: with eight CPUs four lanes of one job on 16 GiB, four
  of two on 24 GiB, whose pool lends no twin, and two of one on 8 GiB.
  The guest then borrows 2 GiB for each CPU still without a job, while
  the pool lends it, and shares those jobs between the lanes.
- A lane refused its loan asks again until the pool lends it, the targets
  having ended or memory being free again, or until no group is left. The
  run starts with the lanes it has, and plans none its pool can never pay
  for.
- A loan is kept to the end of the run, not returned between groups.
- While less than the host's reserve is available, no lane starts a
  command unless no other runs one: then no command's end would make
  room, and waiting could last forever.

It reports its lanes in the manifest's `cargo-lanes` phase, below.

Elsewhere nothing polices a lane's memory but each test binary's cap
(`TESTING.md`) and the host's emergency reserve.

Groups start longest first, by each command's newest recorded wall time
on this host (the journal's `durations` key, read and kept under the
run's hold, which decides no verdict), a group holding a command with no
record before every other and one a pass answers counting as free. Groups
without a record, which in a Forge guest is all of them, start in the
order `LONGEST_GROUPS` (`builder/src/affected.rs`) gives, the workspace
first; the groups it does not name follow. Amend the list when a report's
slowest checks no longer match it. A stale entry costs only time.

The native compositor commands share one checkout-built tool within
the preflight (`TESTING.md`, “Native compositor test platform”). Only
commands that need to run participate. Each command keeps its own
lane, journal entry and timing, including time building or waiting
for the tool.

To limit competing disk writes, each lane about to run `cargo test`
for td-db-server takes an exclusive file lock in the shared preflight
journal, across toolchain keys. It keeps its lane while waiting and
releases the lock when the command exits. The recorded duration used
for scheduling excludes that wait. Reused passes, Clippy, other crates
and direct Cargo invocations take no such lock. Without a shared
journal or if locking fails, the command still runs.

## Targets beside the preflights

A hosted `ready` or `affected-checks --run` that selects both
preflights and check targets starts the targets' `td-builder check`
first, on the request's base grant as before, and runs the preflights
beside it on a twin of that grant. The pool lends the twin on a cargo
lane's terms: all or none, without waiting, leaving one base and one
gate grant free, and none under memory pressure. The preflights return
it when they finish. The CPUs must hold twice the base grant's build
jobs, and the cargo lanes keep their width but leave the targets' jobs
on the CPUs. The phases run in turn, and the run says why, without the
twin, those CPUs, a spool file and sockets for the output, or when the
check would run the Cargo preflight itself: a `check` goal with no
branch `cargo-test` preflight to disable it for.

Neither phase cancels the other. The preflights still stop at the
first that fails, while the targets run to their end; the exit code is
the failing preflight's, or else the targets'. Run in turn, a failed
preflight still leaves the targets unrun. Nothing the two phases share
needs ordering: the preflights' Cargo targets, journals and locks are
not the check's, and td-feed serializes a vendor warm both may start.

The targets' output is held in an unnamed file in the request's
`TMPDIR` while the preflights run, then replayed in the order it
arrived, each chunk to the stream it was written to, and the rest
streams through, so the log reads as a run in turn does. A descendant
still holding the targets' streams after they exit is read for at most
two seconds more. Forge's live log takes the targets' output straight
through, beside the preflights'.

## Recipe-check verdict memo

The recipe-checks gate answers a check from its verdict memo when that check
passed on this host before and nothing it reads has changed since: the
closure's recipe definitions with the sources they embed — the closure of
the owning recipe and of any recipe its runner declares it also builds
(`CheckRunner::extra_builds`; a check run refuses to build any other) —
the seed patches, committed cargo locks and local-source trees, the
builder's engine sources — what a build can execute, and not its routing,
check loop, gates, isolated crypto-crate build or host commands
(`install-apps`, `install-fonts`), which no check runs
(`engine_set::HOST_ONLY`), nor the code that grants a build its memory and
its count of jobs (`engine_set::SCHEDULES`), nor the two seed tables it
compiles in (`engine_set::SEED_TABLES`) — and the evaluator's own
sources, with the script that builds it for the gate and the crate files
its shared modules compile in (`catalog::shared_embeds`), each as
fingerprinted when its binary was built (`td-builder recipe-fingerprint`
prints the builder's).
Of a table the key holds what the check reads. Each seed its closure
takes is a component, `seed KEY`: its source pin, and its row of
`seed/seed-digests.txt` or `seed/local-source-roster.txt`, or that it has
none. So another crate's row or pin re-keys nothing, and a test holds the
evaluator to asking for no pin or row by any name but a graph's. A Rust
check body is the component `check-body` of the checks whose runner
dispatches to it (`checks::body`), with the bodies it names.
A recipe file, and a file under `recipes/src/recipes` only recipes
embed, is not in that fingerprint: it keys the checks whose closure holds
a recipe that reads it, by that recipe's source digest (its own file,
what it embeds, and the files of the recipes whose modules it names,
transitively). A `td-awk` recipe edit therefore re-keys only the checks that
build `td-awk`. A recipe file the evaluator's own code reads stays in the
fingerprint and re-keys every check, as fixtures and probes do. The boot
harnesses — `checks/native_boot` and the host-command modules beside it,
and the td-ui, td-widgets, td-font, td-coverage and td-compositor font
files only the screen oracles mount
(`HOST_CHECK_SOURCES` in `recipes/build.rs`) — are not in it: no recipe
check runs them, which a test holds by name, so an edit there re-keys the
integration oracles, whose key holds them as `host-evaluator`, and no
recipe check; a shared embed that would compile one in fails the build.
The repo's cargo config is in that key; the host toolchain that compiles
either binary is not. The gate says how many checks it answered that way
and counts them apart from the ones it ran. In forge mode it answers no
check from the memo but from the worker's list by the same key ("Reused
passes").

A check that runs says why in its log, as `[memo] CHECK runs (key K):
...`: the key's components that changed since the pass it recorded last
(`changed recipe td-awk, changed sources td-awk, changed lock ...`), or
that it has none on record, or that `TD_CHECK_FULL` is set. Every check
run, memoized or not, appends a line to
`~/.td/build-daemon/check-history.jsonl` — outcome, wall time, key, and
that reason — shared by every worktree and kept by `clear-store`;
`td-recipe-eval check-history [CHECK...]` sums it per check, costliest
first, to say where check time goes. A run that fails before the check
starts (the ladder lock, the memo dir) writes no record. A check that
runs also prints `[time] CHECK: setup, key, lock, build, test` seconds
and records them; the summary shows the last run's. A small check's
time is mostly `build`: re-planning and staging its whole closure,
already-built recipes included.

## Deferral to main

A branch's `ready` leaves to main the recipe checks only main's churn
re-keys. `affected-checks --run` sets `TD_CHECK_DEFER_ENGINE`, and a
check whose key differs from a pass on record here only in its
`builder-engine` or `evaluator` component, both of which every check's
key holds, does not run: it prints `[td-check-memo:deferred]` with the
components that changed, the gate counts and names it as deferred to
main beside its memo answers, and the history records it as `deferred`,
not as a run. Every pass of the check is weighed, not only the
newest, since worktrees on other bases record passes of the same check in
the shared memo; only a well-formed pass whose components hash to the
key it is filed under counts. A change to anything else the check reads
— its script, a recipe in its closure or the sources it embeds, a lock,
a local source — runs it, as does a check with no
such pass. The evaluator's own sources key a check in two
parts: `evaluator-checks`, what is a check's own content though every
key holds it — the dispatch to the check bodies
(`recipes/src/bin/td_recipe_eval/checks/mod.rs`), the source pins' file
without its rows and tests, a recipe file the
evaluator's code reads, and a crate file the shared modules compile in,
such as the TZif reader tzdata#1 asserts — which never defers, and
`evaluator`, the rest of its code, which may. A seed's pin and row are
a component of their own, which never defers either. So a
branch that touches only the builder engine, the evaluator's shared
code or the engine crate runs none of the checks they alone reach, and
one that changes a recipe or a check's body still runs the checks that
reach it whatever main did to the engine since. Weighing passes records
nothing; the pass that defers becomes the check's recorded root, as a
memo hit's does, so it outlives cache collection (`BUILD-CACHE.md`) while
this worktree's last run needed it. main-integration runs every recipe
check undeferred (`INTEGRATION.md`); on the check host's machine its passes are
what the next branch compares with, while a runner on a host of its own
still covers main but leaves the branches' memo to their own runs. The
flag is part of the
verdict-journal key, so a deferring pass is never what a full `--resume`
finds; `TD_CHECK_FULL` runs every check here, deferral included, and
nothing but `affected-checks --run` sets the flag. The cost is that an
engine or evaluator change that breaks a recipe check is found on main,
after it lands; run `td-builder check recipe-checks` before pushing one
that expects to.

## Recipe-check scheduling

The gate starts the longest checks first by median executed time
(`check-history --durations`). On a cold start Linux comes first,
so the kernel need not wait for kexec's other dependencies. Other
unknown checks follow the measured ones in catalog order.
The Linux and kexec checks use the same kernel. One worker runs them in
succession so the second can take the first build's cached output
(BUILD-CACHE.md, "Concurrent recipe builds"). Each still gets its own
verdict, including when the first fails.

Each 4 GiB of the gate's grant pays for one worker. Additional workers
borrow 4 GiB apiece. The gate plans as many as would fit beside a
peer's base and gate, even in a guest. The available CPUs at two jobs
per worker and the number of independent checks also bound that width.
A borrower takes work only after admission.

When a check starts, it can add compiler jobs up to its share of the
CPUs divided across all planned workers. Each additional job costs two
GiB of idle tokens, held until the evaluator exits. The loan never waits
for tokens. Both kinds of loan leave the peer reservation on a shared
host and one GiB for a store gate in a single-request forge guest.
Live headroom must cover the worker's own share as well as the loan.
Before use the gate publishes both kinds of loans to the file gate-run's
tree-memory watchdog adds to the gate's budget
(`TD_GATE_BORROWED_BYTES_FILE`).
Without that file it borrows nothing.

## Forcing a full run

The memo does not see the host — its KVM support, kernel, or toolchain — so after
such a change, or when a recorded pass is in doubt, run everything:

```text
TD_CHECK_FULL=1 td-builder ready
```

The variable set to any value, the way `td-builder check --resume` reads it
to rerun gates it has a passing record for; it also runs the checks a
branch run would defer to main. A forced rerun forgets the gate's
recorded pass, or marks the preflight failed on this content, before it
runs, so a failure leaves nothing to answer from.
`td-recipe-eval clear-store` drops the memos with the rest of the ladder work
dir.

## Forge mode

A forge guest runs `td-builder ready --forge` with `TD_CHECK_FORGE=1`
(`td-forge/DESIGN.md`, "Optional ready runner"). The flag alone is
refused: every process the run starts reads the mode from the
environment. In forge mode a check is answered only from the passes the
forge worker lent the run ("Reused passes"), and from nothing the run
itself wrote:

- no preflight answers from the preflight verdict journal, and no
  engine-only change defers recipe checks to main;
- `--resume` is ignored, so no gate answers from the gate verdict
  journal and the cold leg takes nothing from the cold-compile slot;
- no recipe check answers from its verdict memo, a deferral or the
  build-run memo;
- the stage0 and evaluator placements a check uses take nothing from
  the checkout's placement memos or the shared tool slots;
- the Cargo groups take no library compiled before the run
  (`BUILD-CACHE.md`, "Compiled libraries"): the run keeps those it
  compiles in a directory it makes, empty, as the groups start, and
  compiles every library if that directory is there already.

Such a library is used to build, by content, and answers no check. Code
under check can write that directory, as it can write another crate's
target directory; it is in the diff under review
(`td-forge/WARM-CHECKS.md`, "The provenance rule").

`ready --all` selects every check, as if each tracked file had changed, in
forge mode or not, also where no commit is over the base, as on main
itself. The forge worker runs its clean check of main so
(`td-forge/WARM-CHECKS.md`, "The clean check"). In forge mode it judges no
commit: what has landed is checked as it is, whatever its record says and
however long `AGENTS.md` is.

Any other forge run stops before any check when the branch is refused
without them: a commit whose record is refused, or `AGENTS.md` over its
budget. A tree that is not clean stops both. The job fails within
seconds, and its log names what to fix. A `ready` on a workstation runs
the checks all the same, so that one run shows everything.

Passes are still recorded where the run needs them; they are only never
read. The preflights' Cargo commands run without `TD_CHECK_FORGE`: the
tests they run exercise these lookups. The preflights run as shell lines
keep it, so a td-builder or evaluator one starts stays in the mode. The
sandbox gates and recipe checks run in the builder and evaluator stage0
compiled from the checkout, so there the mode is the candidate's own
code to honour. Every selected check that no lent pass answers runs, whatever
outputs it starts from
(`td-forge/WARM-CHECKS.md`, "Verdicts in the guest").

The run writes a manifest of how each check was answered and where its
time went. Each process the run starts appends lines to
`.td-build-cache/forge-manifest-entries`, which only the client creates,
empty, as it starts; the client then assembles the manifest and writes
it to the pipe on its standard input, the one descriptor `host-sandbox`
passes on. The check host starts with standard input on `/dev/null`, so
no check inherits the pipe. A pass whose manifest cannot be written is
no verdict: `ready` exits 2. A failure stands without one. The manifest
is ASCII text of at most the bytes that the adapter names in
`TD_CHECK_FORGE_MANIFEST_BYTES`, or 64 KiB for an adapter that names none:

```text
td-ready-manifest 1
tree TREE
against AGAINST
builder BUILDER_SHA256
recorder PREFLIGHT_RECORDER_DIGEST
KIND<TAB>NAME<TAB>ANSWER<TAB>KEY<TAB>MILLIS<TAB>DETAIL<TAB>this
...
said<TAB>KIND<TAB>NAME<TAB>TEXT
...
end KEPT OMITTED
```

TREE is HEAD's tree, AGAINST the commit `--base` named as the run
started, BUILDER the SHA-256 of the running td-builder, and the recorder
digest the `PREFLIGHT_RECORDER` pin; together they are the run every
entry's `this` origin names. The running td-builder records the `cargo`
and `preflight` entries. The checkout's stage0 builder judges and
records the `gate` and `recipe-check` ones, so the header's BUILDER and
recorder digest do not describe the code behind those. KIND is `cargo`,
`preflight`, `gate`, `recipe-check`, `phase` or `key`; ANSWER is `pass`,
`fail`, `reused`, `deferred`, `skipped` or `-`; a field that has no
value is `-`. A `cargo` entry's KEY names the `key` entry holding its
journal key, and its DETAIL is `compile=MILLIS`, the time Cargo's
`Finished` line reports, which includes waiting for another command's
build lock, then `lane=`, zero-based, and `at=`, its start in
milliseconds from that of the lanes. A reused one has only `from=` and the
start of the commit whose check passed it. A `recipe-check` entry's KEY
is its memo key and its DETAIL its `setup`, `key`, `lock`, `build` and
`test` seconds, which td-recipe-eval prints on a `[td-check-forge]` line,
and `jobs=`, the compiler jobs it was granted. A `preflight` entry times one
preflight step. `phase` entries time `ready` as a whole, the check
targets (beside the preflights or after them), stage0 and evaluator
placement, the cold placement, `recipe-rs`, the warm step, the
sandbox gates and, as `cargo-lanes`, the Cargo lanes. The DETAIL of
`ready` is `low-mib=`, the least memory the guest had available, looked at
four times a second, and `low-at=`, when, in milliseconds from its start.
That of `cargo-lanes` has the same two for its own time, with `lanes=`
that ran, `first=`, those from the start, `jobs=` of each and `spare=`
beside, `unlent=` and `held-back=`, the milliseconds summed over the lanes
that they waited for a loan and for the reserve, and `reserve-mib=`. The
timings at the end of the log repeat both lines.

What ended the check targets red has an entry that failed, also where it
comes before the first gate: a `gate` entry `stage0`, `evaluator` or
`stage0-cold-placement`, which a pass does not write, or the `recipe-check`
entry `recipe-rs#0`, for the tests of the recipes and the evaluator. That
one a pass writes too, since the forge may run them again like any recipe
check. Where the targets end red and recorded no failure, the run writes the
failed `gate` entry `check-targets`, and its `said` line gives the exit code.

Fields are printable ASCII without tabs, at most 512
bytes. The `phase` entries come first and then those that failed, so that a
manifest that fills loses others. OMITTED counts the lines past the bound
and the malformed ones, such as the one a process writes for an answer whose
fields break these rules; of a run file over 8 MiB, all that follows counts
as one. A manifest that omits something is no whole account of its run.

A `said` line holds at most 16 KiB of what the failed step of that KIND
and NAME wrote: its last, or, where it wrote more and libtest names failed
tests in it, what each of them printed (from `---- NAME stdout ----` to the
next) and then the end, with the list of their names and the program that
failed. The tests share what the end, of at most 4 KiB, leaves, by their
number but at least 1 KiB each. Of a longer one the middle is left out, and
of more tests than have room the later ones, and the text says so. A recipe
check's is half from each of its two streams where the run streams its log,
as a worker's does, and else the end of both, with standard output last.
TEXT is escaped as Rust writes a string, so that it is ASCII on one line,
with `\u{fffd}` for what is not UTF-8. The processes append these lines to
`.td-build-cache/forge-manifest-said`, a file of their own, and they get
only the room that the entries leave, so none costs an answer; one that is
missing is not counted in OMITTED. A line whose KIND is none of the above,
whose NAME breaks the rules for a field, whose TEXT is longer than the 128
KiB that 16 KiB can take escaped, or which has other than these four fields
is not copied: code under check can write that file too. A failed preflight
step that runs Cargo commands has none once one of them failed, as that one
has its own; any other, such as `net-test`, has one.

Where the time went shows in three places. The end of `ready`'s output,
and so of the report's log, carries a `forge timings` summary: each
phase, the totals per kind with the compile share of Cargo commands and
the build share of recipe checks, each of the time of the entries that
report one, and the slowest checks. The forge worker logs one
`td-forge: timings` line per job with the same totals; its `cargo_ms`
also counts the commands that report no compile time. The report page
shows them under "Where the time went".

The forge may give a second sandbox the failed Cargo commands of a
[second run](td-forge/DESIGN.md#a-second-run) on one branch that changes
[the check tool](td-forge/DESIGN.md#the-check-tool). The candidate's own
`td-builder gate-crates recheck` reads their canonical names, one per line
in `../failed` beside the checkout, with both `TD_CHECK_FORGE=1` and
`TD_CHECK_FULL=1`. It selects those commands from its own roster and
runs them without reuse. No line supplies a command to execute. If the
list is empty or a name is absent from the roster the comparison is
unavailable. The result is advisory and this selection is never used by
`ready`.

## Reused passes

A forge worker keeps the passes of its earlier checks and lends them to the
next (`td-forge/WARM-CHECKS.md`, "Reused passes"). The list lies in the
checkout as `.td-build-cache/forge-passes`: the line `td-forge-passes 1`,
then `KEY COMMIT` for each pass. A run that finds one starts
`.td-build-cache/forge-answers` empty and appends `pass KEY` or `fail KEY`
for each step it ran that has a key. A run without the list, or with one it
cannot read whole, runs everything. `TD_CHECK_FULL` reuses nothing and still
answers. A Cargo step passes only if the content is at the end what it was
as the run began, like a journaled one.

A step is reused only where its key covers all that decides its verdict. A
recipe check has its memo key. A Cargo step of one crate has the SHA-256 of
(`builder/src/affected/step_keys.rs`):

- its command line and what the preflight journal's key says of the host:
  toolchain, features, environment and configuration;
- the sources in td-builder that build, run and judge a step
  (`engine_set::STEP_JUDGES`), the recorder digest, and the test runner's
  bytes if it is another program than this td-builder. The rest of
  td-builder selects and schedules steps and is in no key, so a change of
  it alone runs none again;
- each file, by mode and Git object, that its legs may read ("What a
  crate's legs read"), by the graph the selection uses;
- every file outside the crates that is every step's, such as the root
  manifest, lock and `.cargo/`, and the engine files that a step is run
  and judged with;
- for a builder-coupled crate also `builder/`, but for the allocation debt
  lists, which no step reads, and this td-builder's bytes.

`a_path_that_selects_a_step_is_in_its_key` holds the key to the selection:
a path that would run a step changes its key, but for one under `builder/`
and an uncoupled crate. A path that would not leaves it, but for one under
`builder/` and a coupled crate, one of the compositor's private sources
and a crate whose native tests run the compositor, and one of what a
program that a step has built for it is made of, as td-mail for td-mta.

These have no key and always run when selected: the workspace's tests and
clippy, the format check, the other preflights (`net-test` and the shell
lines), the builds of stage0 and the evaluator, `recipe-rs`, and the
sandbox gates other than single recipe checks. The first two read the
whole tree, and the others the artifacts of this run.

## What a step sees

A Cargo step of one crate (its tests, Clippy, the native compositor tests)
runs in a view: a directory of its own that holds copies of the files its key
names, and td-builder, and nothing else of the repository
(`builder/src/affected/crate_view.rs`). Key and view are made from one list,
so a step cannot read a file whose change would not run it again: a read the
reader graph missed fails instead. The same holds on the forge, in `ready` and
in `affected-checks --run`, so a missing name shows before a push.

- The views lie in `~/.td/crate-views`, by checkout, away from it: no way up
  from a view leads to the other files or to `.git`, and git is told not to
  look above it. A crate's view is made when its first step runs and removed
  after its last. A run removes what a stopped one left.
- The files are copies, which share their blocks where the file system can.
  They are read-only, and a test that writes to them reaches neither the
  checkout nor another crate's view.
- The step is not told where the checkout is: environment variables that
  name it lose that entry. Cargo alone is given one place in it, where the
  vendored crates of the crypto crates are unpacked under their digest.
- A `no-std` check runs in the checkout. It compiles, with a probe the others
  share, what the crate's own steps compile in the view.
- A run that cannot make the views runs its steps in the checkout, says so
  and records no pass.

A step that fails because a file is not there says so in a line that names
the file. To give a crate a file, name it in one of the crate's sources with
a string literal: its path from the top of the repository, or `../` to it.

A test that looks for a file and passes without it checks nothing in a view.
`ready --all`, which the clean check of main runs (`td-forge/WARM-CHECKS.md`),
therefore runs each crate's tests a second time on the whole checkout. The
step fails if one fails there, or unless as many pass and as many are ignored
as in the view. A test that passes both ways is not told apart: one that skips
its work for want of a file fails there only once the file would fail it. A
step whose pass is reused is not compared; the clean check reuses none.

# Path scoping

When every changed path lies under `td-*` crates or `recipes/`, `ready`
also scopes the recipe-checks gate: the changed paths travel to the gate in
`TD_CHECK_SCOPE`, and the gate runs only the checks whose closure builds a
recipe that embeds or stages their crates, naming the checks it did not
run. That can be none: a crate some recipe embeds or stages but no recipe
check's closure builds passes the gate with every check named as
unreached. The few crate files the recipes crate's shared modules compile
in (`catalog::shared_embeds`, such as td-boot's protocol and
td-compositor's timezone rules) reach every check, and only those files
do: the rest of their crates reach what stages them. A path with
whitespace, or a diff too large for one variable, sends its crates
instead. The crates that read a changed crate are not added: a recipe
can build a reader only by staging what it reads, so the evaluator's own
closure walk already reaches its checks, while the cargo narrowing's
readers also include test-only and prose readers, and readers no recipe
builds at all. A scope none of whose crates any recipe reads runs every
check and says so.

The forge, database and mail targets stage `td-forge`, `td-git`, `td-db`,
`td-db-types`, `td-db-client`, `td-db-plan`, `td-db-server`, `td-mta`,
`td-mta-schema`, `td-header` and `td-mime`. Edits
select check and recipe-checks alongside host Cargo and affected readers,
but for `td-forge/tests/`, which staging leaves out (`BUILD-CACHE.md`,
"Local-source staging") and which selects host Cargo alone.
The desktop's `td-jobs` and `td-mail-backup` select the same checks.
The `td-jobs-test` recipe runs both static commands. The backup client
also reads the database crates through the stream verifier.
The static `td-https` target stages its own tree and local dependencies
in its lock. These paths also select check and recipe-checks. Changes to
`td-transport`, `td-http` or `td-acme` reach both services through the
host crypto wrapper. The ACME gateway fixture reads td-inflate directly.
If a selection confined
to the mail crate has drifted from the pinned dependencies, the entire
Cargo preflight runs. The builder and feed derive their default vendor
plan from every recipe lock, including those outside the desktop graph.
Other paths retain their usual gates.

A file under `builder/src/`, or `builder/Cargo.toml`, runs the
builder/recipes/engine workspace legs, not every crate's, unless
`CRATE_LEG_SOURCES` names it: the files that build or check crate legs, or
run code only those legs reach. Those
still take every crate, as does any other builder path. Beside a crate the narrowed file still owes its workspace
legs, and a builder path leaves the recipe-checks run unscoped either
way.

A file under `engine/`, `recipes/`, `net/`, `seed/` or another directory
of `reads::NAMED` runs the workspace legs, the format check and the crates
that may read it. A path at the top of the tree, under `.cargo/`, in a
directory not on that list or spelled through `..` runs every crate, and
so do the engine files that td-builder builds, runs and judges a crate's
steps with (`builder/src/affected/judging.rs`).
Engine edits still select net-test, check-engine, recipe-rs and unscoped
recipe-checks.

Recipe sources scope the same way, beside crate paths or alone. A recipe
file reaches its own recipe and the recipes whose code names its module.
A file a recipe embeds (a `.mk`, a patch, a fixture) reaches that recipe.
Each reached recipe in turn reaches the recipes naming its module.
The Cargo preflight rejects a tracked lock under `recipes/locks/` even
when no recipe reads it.

The gate runs the checks whose closure, including the builds their
runner declares, holds a reached recipe. A `td-awk` recipe edit therefore
runs only the checks that build `td-awk`. Anything else under `recipes/` —
the shared modules, the evaluator, `build.rs` — is
compiled into every recipe and runs every check. The gate prints, for
each check it runs, `reach: CHECK: WHY`, naming the recipe and path that
reached it, so a scope that ran more than expected explains itself. A
scoped pass is journaled under its scope, so
`td-builder check --resume` on the same tree does not take it for a full
one. `TD_CHECK_FULL` runs every check in full, scope or not, and
`td-builder check recipe-checks` on its own has no scope.

Workspace checks and recipe-check scope take no crate's reads into account.
Paths the mapping ignores, including documentation, do not broaden a
mixed code diff. Thus a private SSH-policy edit in firstboot does not
run consumers of its shared hostname parser.

For edits confined to regular files on `PRIVATE_COMPOSITOR_SOURCES`,
the Cargo preflight runs format, workspace and compositor checks and
every declared native compositor test. The other crates' ordinary tests
and Clippy do not launch the changed tool. Selection checks their
manifests and sources, including compiled imports, for reads of the
changed implementation. A new source dependency, unrecognized compositor
path or incomplete scan restores the full Cargo list. When mixed with
regular Rust sources under `td-agent/src/`, this set is combined with
the agent's normal reader closure. Edits to shared modules or other
mixed code changes use the usual reader graph. The same
rule applies to Cargo journal comparisons. Recipe scope is unchanged.

A change confined to the forge's existing Rust sources and tests
(`td-forge` and `td-git`)
runs repository formatting and the selected crates' checks without
the builder, recipes and engine workspace legs. A Git library change
still runs the forge consumer including its real Git tests. The
exemption requires the exact dependency sets in `FORGE_EDGES`, no
recipe or evaluator reads by the pair, unchanged no-std coverage,
no other selected consumer and no other mapped change. A changed edge
on this path restores the entire Cargo list. Manifests, locks and
deletions retain the workspace legs, as does `td-forge/forge.tdb`,
which the target check embeds.

A recipe definition at `recipes/src/recipes/<stem>.rs`, or the
resolved config lock `<stem>.config` beside it, also runs
the builder/recipes/engine workspace legs and repository formatting,
without unchanged standalone crate legs. Recipe-checks still follows
the recipe-source scope above and validates the affected target builds.
Beside a crate change, the definition retains the workspace legs and that crate's reader
closure, including for a crate normally exempt from workspace checks.
The crates that may read the definition run too.

The evaluator's own tree, `recipes/src/bin/td-recipe-eval.rs` and
`recipes/src/bin/td_recipe_eval/`, is a workspace binary as well: a
change there runs the workspace legs and repository formatting, plus the
crates that may read it: the offline td-infra preflight mounts the server
image builder's enrollment grammar. Recipe-checks still treats an
evaluator path as a miss and lists every check.

The Google login protocol shares `net/src/infra/syntax.rs` across
the helper and td-infra. Changes there run net-test and the same
Cargo checks as an edit to td-infra.

## What a crate's legs read

A change runs the tests and lints of a crate if it can alter their result,
and `builder/src/affected/reads.rs` decides which those are. The same graph
gives a step's key and its view, so what a change selects is in what a
stored pass answers for.

Each crate has two parts. Its product is what a crate that links it is
built from: `src/` without its `#[cfg(test)]` modules, the manifest, the
lock, `build.rs`, and each other entry of its directory that this code
names. Its legs are the product and its tests, and what either reads.

- A crate that links another, by a path dependency, is built from its
  product, so a change to the product alters both parts of the linking
  crate, and on through every crate that links that one. A development
  dependency alters the legs alone.
- A crate's tests, design document and fixtures alter its own legs. No
  crate that links it sees them. Tests that the manifest declares by name
  are the product's, since Cargo refuses the manifest without them.
- A crate that may read or run something of another at run time, and
  cannot be shown to read one file, reads the whole of its legs.
- Changes under `td-unicode/unicode/` also select td-layout's legs.
  The Unicode line break table it uses is generated offline, so its
  path dependency alone only sees a change to the generated source.
- A native compositor test runs td-compositor's product.
- td-mta's tests run programs that td-builder builds for them: td-crypto's
  test program, and the products of td-db-server and td-mail. A change to
  td-mail counts for them, one to a crate that td-mail is built from does
  not: td-mail's own tests hold what it draws with. Their key and their
  view hold those crates too, as td-mail must be built there.
- Cargo builds a crate by its own manifest only where the crate's
  development dependencies are too. The key and the view of a step for
  which another crate is built hold that one's, but a change to them does
  not select the step, as it alters nothing of what is built.

Cargo and td-builder also open manifests of crates that a crate does not
link, such as a dependency's development dependency. What makes one of
them unreadable fails the legs of the crate it is of, which the same
change selects.

What a part reads is taken from its sources without their comments, and
from the files these compile in, wherever they lie:

- `include!` and a `#[path]` module name one file, which is followed in
  turn. `include_str!` and `include_bytes!` name one file, which is not:
  its bytes are data. A module is looked for beneath the directory of the
  file that declares it: in the crate's own directories every source there
  is read, and a mounted file of another crate that declares one counts as
  the whole crate.
- A path or a `concat!` that is made up in the compiler is put together from
  literals, numbers, the crate's own directory, name and version, and the
  text of an included file. The text of a `#[doc]` is none.
- All of these, a conditional attribute's `path` too, go through
  `Scan::read`. It takes a path whose exact text is known, its escapes
  undone, and which is a plain file or not there yet. Anything else may be
  any path: `include!(env!(..))`, a macro's `$name`, an escape it does not
  know, a `path` within an inline module, a directory, or a file behind a
  link.
- A path in any other string, `../td-x/src` as much as `td-x/src/a.rs`,
  names the whole crate where it exists. It names the one file where that
  is a document, or where a quote follows the path within the string, as in
  source text that a test holds. One that does not exist names that path,
  and is read once it appears. One with a link on the way may be any path.
  `.` and an empty name within a path stay where they are.
- `../td-x` is that crate's directory. A crate's name alone, or behind a
  value filled in (`{root}/td-x`), may be joined to the tree's root. It
  counts where it is given to a `join` or a `push`, or the same source
  climbs, and it names the crate where some source of the reader climbs:
  leaves the reader's own directory by its manifest directory and a step
  up, by Git's top level, or in a test, which Cargo starts there, by a
  path of steps up. Otherwise it is a program, a user or a unit of the
  same name.
- A name below a directory of a running system, such as `/run` or `bin/`,
  or below a home, is no source. `reads::RUNTIME` lists them, and
  `no_source_lies_where_a_program_does` holds the tree to it.
- A path below `engine/`, `recipes/` and the other directories of
  `reads::NAMED` names that file or directory. A document is also read by
  who names it anywhere, or names `.md` alone.
- `../{name}`, a shell's `../$name` or `../*` as well, and a path that names
  a manifest outside the crates, may be any. `td-{name}` and `td-db{rest}`
  are every crate whose name starts so.

Where a rule cannot tell, it takes the wider reading. What none of them
sees is a path read from a file, spelled in single letters, or put
together in two files of which neither leaves the crate and joins the
name, a walk over the whole tree that names nothing, and what a link leads
to that lies in a directory of which only the directory is named. The step
then does not find the file, as its view holds only what these rules name
("What a step sees").

# Work limits, not time limits

A check that guards how expensive a request is counts work, never
wall time: the hosts that run `ready` are shared and loaded, and a
time threshold there flakes. It pins a count that does not depend on
load (complete verifications, bytes inflated or rebuilt, objects
verified, objects sent, database queries and rows, or allocations
where the allocation gate already counts them) and says beside each
limit why it holds. The forge's work checks run in the td-forge
client tests, which any change to td-forge, td-git or a td-db crate
selects (td-forge/DESIGN.md, "Work checks").

Raising a limit is a reviewed change: the commit that raises it gives
the measured counts and the reason in its message. A scenario still
over a limit is listed as pending with what remains to fix and
must still exceed its limit, so the check fails once the fix lands
until the entry is removed.

# Check host memory pool

At startup the per-user check host sets aside one quarter of physical
RAM (`MemTotal`), with a minimum reserve of 2 GiB. The rest funds work
in whole 1 GiB tokens, rounded down. A 64 GiB machine has 48 tokens
and a 128 GiB machine has 96. Each visible finite ancestor cgroup also
limits the pool to its remaining headroom less 2 GiB. Fewer than three
tokens cannot run a check host.

The pool limits concurrent grants across worktrees. It allocates no
RAM up front. Admission checks live available memory above the reserve,
finite cgroup headroom and memory pressure. The host cancels work if
available memory falls below half the physical reserve or a finite
ancestor has less than 2 GiB left. A running host keeps its initial pool
until it exits. A new host recomputes it when the next request arrives.

Clients that support larger pools advertise this in the v2 request
using the reserved `TD_CHECK_HOST_SCALED_POOL` field. Older clients
and requests without room for that field use at most the first 64
tokens, including for base admission and the space kept for a gate.
Both views share the same token files and admission lock. The host and
new clients take the highest available tokens first to leave low tokens
available to older clients.

# Image build parallelism

Every command that writes an image takes a memory grant by itself.
`./build-server-image`, `./build-iso`, `./build-vm` and `./publish` warm
their inputs, then run the build again through `td-builder
build-with-budget ABSOLUTE-PROGRAM [ARGUMENT...]`, unless they already
run under a grant; `./update build` runs its `build-run` the same way
(td-update/DESIGN.md). The wrapper joins the per-user check host and
claims available memory tokens before starting the child, hence before
the evaluator takes its build-cache lock. It uses two GiB per compiler
job, up to the available CPU count.

When the host holds only this build's base, the build can borrow all
the idle tokens it can use. The pool tests that condition and locks the
loan in one admission. On an 18 GiB pool with eight CPUs this gives
eight jobs from a four GiB base and a twelve GiB loan. A check arriving
later may wait for the build to finish.

With other tokens held, the build leaves a base and a gate free for a
peer if the pool fits that reservation beside its base. Only UID 985
in exactly `/system/td-admin/build` on cgroup v2 skips this reservation
even then. The service runs one job at a time and gives its build
account a private check host (td-update/ADMIN.md).

Loans come in pairs. The pool subtracts the compiler's share of the
base from live memory headroom before rounding down to whole jobs.
If busy peers or memory pressure prevent lending, the build runs on
its admitted base. Where the base cannot fund one job, or the pool
cannot fit the reservation and no idle loan was made, the build waits
for a separate compiler grant of at least two GiB and takes up to two
GiB per CPU from the remaining capacity. The wrapper says when it starts
waiting and prints the compiler job count and grant. Where the client
cannot size a host (fewer than three tokens, or unreadable memory
figures), the wrapper runs its
child unhosted, granted one compiler job, in a PID namespace that dies
with the wrapper, and says why. An idle host lingers fifteen minutes and
serves the account's later requests. The grant is held until the child
exits; client loss cancels the hosted process tree. Requests and loans
share the existing admission and memory-pressure checks. The wrapper is
recorded for `td-builder stop` in its checkout.

The evaluator passes the grant through its cleared environment.
`build-plan --auto` shares the compiler jobs among independent recipes.
Ready steps split the free jobs, aiming for two or more jobs per recipe
when possible. Each worker passes only its share to Cargo and
`make -j{jobs}`. The kernel runs alone with the full grant. A single
job keeps the plan serial.

Cache hits finish in the coordinator. Concurrent misses use separate
processes with their own scratch directories. The coordinator emits
each `STEP` after staging succeeds and releases its jobs for reuse.
Consumers wait for every producer, including native and payload inputs.
Only transitive producers supply recipe output databases, in plan order.
On failure the coordinator stops scheduling and waits for the other
workers before returning.

A nested wrapper reuses an inherited grant. Lower-level build-plan
commands acquire no further memory while holding cache locks. A build
plan started with no grant, such as `./start`'s, or a `stage0-place` or
`recipe-eval-place` that has to compile without one, sizes itself from the CPUs
and the memory free past the host's reserve, at two GiB a job, and
prints the count. That reserves nothing, so two of them can overcommit.
In the check host a missing grant is one job. The publisher releases its
build grant before optional checks, signing or uploads. This allocation
is per user, like the check host; it does not coordinate separate
accounts' concurrent builds.

# What stop confirms

`td-builder stop` finds runs by the record each writes inside its worktree,
so it cannot name a run whose record it cannot see. It signals through the
audited path (next section). It polls every run it signalled together, and
exits non-zero for a run still alive after the wait or a record it could not
read, while still stopping everything else it found. That is what makes
`stop && ready` refuse to start over a client that is still running;
nothing to stop is success.

What it confirms is that the recorded process has ended. A recorded run is
one the check host took, so that process owns no build tree of its own; the
hosted tree is the host's, and comes down on the host's client-went-away
cancellation shortly after. `stop` does not wait for that. The exception is
a `build-with-budget` run unhosted ("Image build parallelism"), whose tree
is a PID namespace that dies with it.

`ready` records its run when it hands selected checks to the shared host.
Its initial local selection and record scan, including an empty-selection
completion, have no run record for `stop` to name. Nor do `ready
--record-only`, a bare `affected-checks`, `gate-run --list`, `build` and
`realize`. `check-host-stop` is a different command: it stops the shared
check host, which every worktree uses.

# When something td-builder ran was killed

Every signal td-builder sends to another process is recorded in one place:
`~/.td/kill-audit/log`. One line per signal gives the time, the sending
td-builder and its verb, the signal, the target pid or process group, the
reason the sender had, whether the kernel accepted the signal, and the
target's command line as it stood just before. The gate-run watchdog, the
build watchdog, the per-user check host, the check-loop
warm step and the sandbox-reaping gate all write it, so a gate, build or
check that died looks there first. The same line goes to the sender's stderr,
which for the check host is `check-host-v2.log` in its runtime directory,
`/run/user/<uid>/td-builder` where that exists; each new host rotates it and
keeps one `.prev` generation, so the audit file is the durable copy. It is
appended to and never rotated; truncate it when it has served. It is the
user's own file, writable by anything running as the user, gate code inside
the check sandbox included: a record, not tamper evidence.

The directory is td-builder's own and is bound read-write into the check
sandbox, so the gate runner inside records to the host's file. td-builder
creates `~/.td/kill-audit` but never `~/.td` itself: inside a build sandbox
HOME is a stand-in with no `~/.td`, so the build watchdog's line reaches the
build log through stderr and nothing is written into the build.

A line there is proof; its absence is only evidence. The file cannot show a
death td-builder did not signal: the kernel's OOM killer, a
`PR_SET_PDEATHSIG` cascade when a supervisor dies, the `RLIMIT_DATA` ceiling
under `run-capped` (the process fails to allocate rather than being
signalled), a signal from a terminal or another program, or a line lost
because `~/.td` was absent or unwritable. The one td control-plane program
not yet covered is `td-recipe-eval`, whose VM and check-runner teardown
still kill without a record.
