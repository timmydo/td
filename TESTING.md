# Test hosts and fixtures

What a host needs to build and test td, how test binaries are contained,
and the native fixtures and on-demand harnesses some crates declare.
`DEVELOPMENT.md` gives the workflow that runs them; read this when a
test's environment, containment or fixture is in question, or before
changing one.

# Host kernel

The builder requires Linux 5.12 or newer with `mount_setattr` available to
its namespace sandbox. Read-only binds add restrictions without clearing
locked source flags; td's writable `/var` is mounted nosuid,nodev. A blocked
operation is a sandbox setup failure, with no writable-bind fallback. The
value-pinned syscall boundary is recorded in `UNSAFE.md`.

An x86-64 build host also needs i386 execution: `CONFIG_IA32_EMULATION=y`
with compatibility execution enabled at boot, so neither `ia32_emulation=0`
nor `CONFIG_IA32_EMULATION_DEFAULT_DISABLED=y` without `ia32_emulation=1`.
td-jail-test runs td-jail's seccomp probe on the build host; unless the
build already runs under an inherited filter, the probe first proves that an
unconfined i386 `int 0x80` `exit(0)` runs there, then that td-jail's filter
kills one. The probe runs no i386 ELF; x32 and `CONFIG_COMPAT_32BIT_TIME`
are not required. td-jail's opt-in live development test
(`td-jail/tests/development_launch.rs`, `#[ignore]`) runs a static i386
getpid/exit executable emitted by the fixture and builds its nested probe
with native Rust. It needs no i386 toolchain or host C compiler.

# Test binaries run under a memory ceiling

Namespace workloads inherit only their configured standard descriptors.
The shared host/build/check namespace boundary marks descriptors above
stderr close-on-exec and closes the reaper's copies after its final fork.
A private success-byte/EOF handshake holds workload exec until those copies
are gone, preventing recovery of a descriptor through `/proc/1/fd`.
An invoking shell or persistent daemon's extra descriptor therefore cannot
reach a recipe test. Setup errors name the descriptor-cleanup operation;
the exec-error pipe remains usable until exec, so a missing program still
reports its original error. This uses Linux `close_range` with
`CLOSE_RANGE_CLOEXEC`, available since Linux 5.11 (the mount boundary already
requires Linux 5.12).

`.cargo/config.toml` points cargo's `runner` at `td-builder run-capped`, so
every cargo TEST binary runs under a per-process `RLIMIT_DATA` ceiling:
768 MiB, and 160 MiB more for each test the binary may run at once. That
number is libtest's: `--test-threads`, else `RUST_TEST_THREADS`, else the
host's CPUs.

| tests at once | 1 | 2 | 4 | 8 | 16 | 32 |
|---|---|---|---|---|---|---|
| ceiling, MiB | 928 | 1088 | 1408 | 2048 | 3328 | 5888 |

However many tests are asked for, the rule gives no more than half of the
machine's memory, but never less than for one test.
`td-builder`, `td-recipe` and `td-engine` get at least 2 GiB. A test that
allocates without bound reds itself instead of driving the machine into
swap. The ceiling follows the tests at once because every running test holds
its own fixtures, and glibc gives its thread an arena that keeps the most it
held.

A binary that aborts, or fails after using seven eighths of its ceiling or
more, ends with a line of `td-builder run-capped` that names the ceiling, the
tests at once and the most data seen, looked at every 20 ms. The ceiling did
it if the binary was refused memory (`memory allocation of N bytes failed`)
or a thread (`Cannot allocate memory`). First find out whether a test holds
more than it needs. A process that a test starts inherits the ceiling as its
own and is not named.

This means `cargo test`, `cargo run` and `cargo bench` need
`target/release/td-builder` to exist. Build it first — the command AGENTS.md
already documents:

```text
cargo build --release --manifest-path builder/Cargo.toml
```

`cargo build` never invokes a runner, so that bootstraps cleanly. A missing
runner fails loudly, naming the path and `No such file or directory`.

The runner caps only cargo test artifacts, identified by their `-C metadata`
suffix. `cargo run` binaries have no such suffix and are exec'd unchanged,
which is what keeps `td-builder check` and each gate's own larger allowance
untouched.

`TD_RUN_CAPPED_MIB=<mib>` raises or lowers the ceiling for one run. It cannot
remove it: `0` is refused. If tests genuinely need more, change the rule in
`builder/src/run_capped.rs` rather than teaching people to switch the
ceiling off. A suite needs no pin of its threads to stay under the ceiling,
which grows with them. td-mta-schema still has one for it (`test-args` and
`gate-test-args`): td-builder pins the digest of its manifest.

The workspace runs several test binaries in one Cargo command. On
hosts with more than 16 available CPUs, the runner defaults only the
`td-recipe-eval` test binary to 16 libtest threads. An explicit
`--test-threads` or `RUST_TEST_THREADS` takes precedence. This reduces
memory use during parallel catalog tests; the ceiling follows the 16.

The ceiling is each process's own, so what binaries running side by side may
hold together is a sum. A check guest runs at most four preflight lanes, each
one binary at a time. With 16 CPUs and 40 GiB that is four times 3328 MiB,
13 GiB. A lane there has 4 GiB of the pool's 30 for its two build jobs
(`CHECKS.md`, "Preflight lanes"), so a binary at its ceiling fits what its
lane holds, and a gate's binary is under the gate's own limit, at most 4 GiB.
Processes that tests start each have the ceiling again; the sum of those is
not bounded by it. For them a guest looks at the memory that is really free:
no lane starts a command beside a running one while less than the reserve, a
quarter of the RAM, is available, and the host cancels the request when half
the reserve is left (`CHECKS.md`, "Check host memory pool").

Doctests do not reach the runner and run uncapped — cargo wires a runner into
rustdoc only when cross-compiling.

Which builder gets used matters, because cargo searches ancestor directories
for `.cargo/config.toml`. Claude Code's worktrees live under the primary
checkout at `.claude/worktrees/*`. A worktree whose branch carries this file
uses its own copy and its own `target/release/td-builder`. An older nested
worktree without this file — or an unrelated crate under the td tree —
finds the primary checkout's config instead and execs its builder, so a
`cargo clean` there makes its tests fail with `No such file or directory`.
Build the release binary in whichever checkout supplies the config.

Repository reviews inherit parent PATH directories that resolve into the
jail's mounted system trees, including Guix/Nix profile directories. Symlinks
in other PATH directories also survive when their executable targets are in
those trees and the symlink is the parent PATH's first match for that command.
The jail exposes these aliases through a read-only directory; it does not
mount the user's private bin directory or copy executables.

Provide ordinary host compiler commands before launching a review. If the
host provides `gcc` but lacks `cc`, a `~/.local/bin/cc` symlink to the current
profile's `gcc` is sufficient; similarly `c++` may point to `g++`. Prefer the
stable profile path over a store generation that garbage collection can
remove. PATH-based host control-plane provisioning retains that tool PATH so
binutils need not live beside a compiler alias. An explicit `TD_CC_HOME`
still restricts provisioning to that toolchain's `bin` directory. When the
selected `cc` and the provisioned PATH's `gcc` resolve to the same executable
whose basename is `gcc`, host build preparation invokes the discovered `gcc`
path. Aliases for shared dispatchers such as ccache retain `cc`, since their
invoked name can select different underlying compilers. Rust selects linker
behavior from the driver name: a `cc` alias enables bundled LLD, which can
bypass Guix's GNU linker runtime-path setup and produce executables that need
`LD_LIBRARY_PATH`. Naming that same driver `gcc` retains the host's setup,
including for children that clear their environment. A distinct `cc` remains
selected; no compiler version or store path is pinned. The reviewer
does not set CC or rewrite linker configuration, and
td-agent has no private compiler forwarder. The controller preserves validated
parent compiler selections and header/library search paths. C and Rust
compile/link probes run in the real review jail before paid completions.
Missing tools or incompatible environments are logged limitations; metadata
resolution alone does not prove that native dependencies can build.
The target artifact graph retains its own declared tool inputs. See
`applications/jail.md` and `td-agent/DESIGN.md` §2 for the exact boundaries.

A td system is not a full host for these preparations: its `/bin/cc` is
td-link, which links Rust and compiles no C, and it ships no `gcc`. Rust
builds and tests link through it, `gate-crates crypto-cargo` among them
(no admitted crate compiles C, so its wrapper takes the provisioned `cc`,
td-link there, as Rust's linker driver only),
and the td-update, td-vm and td-vm-guest tests that compile Rust helpers
let rustc use the host's default linker driver. Those fixtures disable
rustc's bundled LLD selection so the Guix driver keeps its runtime paths.
The ignored td-agent native preparation cases accept a recorded C
limitation and require a passing Rust probe and Cargo test. Its C++
interoperability case is a separate opt-in with feature `test-cpp`.
Use a native development workspace on td. td-builder refuses to run in a
workspace with a Flathub runtime's `/usr` (TRUST.md, "Trust zones").

On td the `net-test` preflight warms the archives for `net/Cargo.lock`
through the deployed td-feed and runs frozen Cargo against the verified
directory source. A complete archive cache suffices with an empty Cargo
home. The feed tests need disk-backed scratch. On td the default backing
for their private `/tmp` is the worktree’s leased check scratch. An
explicit `TMPDIR` selects its filesystem as usual.

# Native compositor fixture builds

A crate with `native-compositor-tests = true` may additionally declare one
ASCII `native-compositor-fixture-feature` name in its gate metadata. The
native gate first tests the default binary, then uses a fresh separate
target directory for that feature's library tests (a crate without a
library: its binary's unit tests), ignored
`native_compositor::fixture::` process cases, and strict all-target Clippy.
Every leg requires a positive passing summary. For td-agent, whose feature
changes one function of `key.rs`, the unit leg runs that module's tests
alone (`fixture_units`, `builder/src/affected.rs`), as the ordinary run has
the rest. This is a test-build declaration, not a shipping feature or a
broader affected-path mapping. The runner removes ambient
`TD_EDITOR_TEST_FILE_BARRIER` and `TD_EDITOR_TEST_QUEUE_BARRIER`; only the
owned process fixture may give those scheduling endpoints to its child editor.

Each crate reserves `target/td-native-fixture` for test-only builds.
The runner creates and owns a fresh `out` target there for each invocation.
Cargo may reuse intermediates in a sibling build directory keyed by the
absolute cache path because a process test can embed its executable's
path. A busy or leftover target, a redirected cache or debug directory,
or an explicit `CARGO_TARGET_DIR`, `CARGO_BUILD_TARGET_DIR` or
`CARGO_BUILD_BUILD_DIR` selects disposable scratch for both directories.
The compositor itself always builds fresh.

# Trusted filesystem roots for permission tests

The shell conformance crate selects `trusted-test-root = "shell"`.
Its private root exposes the host entries in `/etc` except the login
profile, so the shell under test can read its disposable user profile
without executing the installed system greeter. Host process tests
use `flock`, `timeout`, `yes` and an external `kill`, all of which td
ships; the shell under test sets resource limits with its own `ulimit`,
since td ships no util-linux `prlimit`.

A standalone `td-*` roster crate may declare `trusted-test-root = true` in its
`[package.metadata.td-gate]`, or `trusted-test-root = "private"` for the
mode-0755 root and mode-0700 `/tmp` described below. All derived test
commands force `TD_TEST_TRUSTED_ROOT=1` (or `private`) for that
invocation; Clippy, other crates and ordinary `cargo run` are unchanged.
To exercise the same fixture directly, use
`TD_TEST_TRUSTED_ROOT=1 cargo test --manifest-path CRATE/Cargo.toml`, or
`TD_TEST_TRUSTED_ROOT=private` for a crate declaring that mode.
The root workspace's builder/recipes/engine command is not a roster-crate
invocation and does not acquire this setting from member metadata.

The `run-capped` runner applies its memory ceiling first, then runs
each test artifact through `sandbox::host_shell` with caller-owned mode-1777
root and private `/tmp`. For a crate under `/tmp`, the fixture binds the
nearest enclosing worktree marked by a regular `.git` file or directory,
so tests can read sibling sources while keeping their original cwd. With
no worktree marker, it binds only the cwd. Symlink or special-file Git
markers fail setup; errors identify the marker path. The marker is not
parsed to add Git administrative directory mounts; existing ambient mounts
may expose those directories. This matches the editor's trusted-owner plus
sticky ancestor policy; components requiring mode-0755 root or forbidding
all shared write bits use the explicit `TD_TEST_TRUSTED_ROOT=private` mode.
That mode makes only the disposable namespace root mode 0755 and its `/tmp`
mode 0700, after checking both belong to the non-root caller. Host directory permissions remain unchanged.
For the explicit forge VM qualification, `private-kvm` combines these
private directories with the same pinned KVM device as `kvm`. The
ordinary private root lacks KVM, so td-forge filters out the forced
clean check and small slot worker tests there. Run them with host Git,
KVM and room for two guests (they use a stand-in for the guest):

```sh
TD_TEST_TRUSTED_ROOT=private-kvm cargo test --frozen \
    --manifest-path td-forge/Cargo.toml --test client -- --ignored \
    forced:: a_managed_worker_offers_a_small_slot
```

An internal builder supervisor
is namespace PID 1 and starts the test as an ordinary child, preserving its
default signal dispositions. The extra user/mount/PID namespaces are nested
inside the check host's process-lifetime containment; parent-death handling
and memory limits remain in force. Ordinary exit codes propagate; signal
deaths propagate as nonzero `128 + signal` exit codes, not as a signaled
outer process. Setup failure fails the test invocation, never skips it or
falls back to an uncontained execution. The opt-in is read only for test
artifacts; ordinary `cargo run` is unaffected even if the variable is set.

In every such root `/etc` is read-only, whoever owns it outside: in a
forge guest's job that is the job's own account. On an installed td the
root leaves out `/etc/td-app.conf` and binds the other entries of `/etc`
one by one. Programs know an installed td by that file and then ask
root's services for workspace accounts, so their tests would depend on
the machine they run on. The installed image's own oracles cover that
side.

This is an ownership fixture, not a new filesystem security sandbox. Ambient
resolvable top-level paths other than `/etc` remain bound with their
existing access; `/proc` and `/dev` use the existing host-sandbox
private/minimal implementations. The working directory and executable remain available, including when located below
`/tmp`. `/tmp` itself cannot be the working directory; the host's `/oldroot`
is omitted because that name is reserved for pivot cleanup. Dangling
symlinks at the top level, or in an `/etc` bound entry by entry, are
logged and omitted; other lookup failures refuse. Resolvable symlinks
there become mountpoints, not symlinks, so
this fixture is not an exact replica of host pathname identity.
The helper requires UTF-8 paths/environment, removes the variables that
name a jobserver outside its PID namespace and replaces `TMPDIR` with
`/tmp`. The caller's temporary directory backs this private
mount so a disk-backed `TMPDIR` can hold large fixtures. The pivot stays
below the outer `/tmp`, outside the retained root mounts. Temporary files
and display sockets under the old `/tmp` are retained only inside the bound
working tree.
This includes contents of `HOME`, `CARGO_HOME` and `XDG_RUNTIME_DIR` beneath
the old `/tmp`. Environment strings are retained, not silently rewritten
to a different directory. Network and UTS namespaces are also private.
IPC gets a private namespace when the kernel provides IPC facilities; their
absence must be established from a freshly mounted procfs as specified in
`UNSAFE.md`. Host network services, abstract Unix sockets, SysV IPC and
hostname are not shared. Pathname sockets in retained bound paths remain
filesystem objects.
The inner process does not inherit the opt-in variable, preventing recursive
wrapping through another runner invocation. Other ancestor ownership is not
rewritten, and no production permission predicate gains a test exception.

This allows the editor's permission tests to run under the check host's identity
map: host-root-owned directories otherwise appear as an unmapped overflow
UID. Such an owner remains untrusted by production code. A real container
must supply an identifiable trusted path or the optional endpoint refuses.

# Native compositor test platform

A roster crate declaring `native-compositor-tests = true` in its gate
metadata adds a native process-test command to the host Cargo preflight.
It requires the discovered `td-compositor` crate. The command is
attributed to the consumer for affected-check narrowing: a consumer change builds its compositor test tool. The editor file
publisher also reaches the agent recipe and the agent's Cargo readers.
Compositor changes always select every declared native test. For changes
confined to private compositor modules, the preflight can select just
the native command for each consumer under the rule in `CHECKS.md`.

The host preflight builds the repository's compositor offline in a fresh
owned directory under `target/` when the first native command needs to
run. Concurrent consumers wait for that build and share its result,
including a failure. Each consumer has its own fixture target and
verdict. Each also has its own log unless the forge has requested
live output. The tool directory is removed after the lanes finish. A run
that reuses every native verdict does no tool build. A standalone
`td-builder gate-crates native-compositor --manifest-path CRATE/Cargo.toml`
invocation always builds a fresh tool.

Both paths check the declaration and run the consumer's ignored
`control_process` cases filtered by `native_compositor::`, with eight test
threads: the cases wait on compositor round trips, and each keeps its own
session directory and child environment. Ordinary tests and optional
Weston cases keep their own commands. The cases drive the compositor
through one shared harness, the `td-test-compositor` crate, which a
consumer names under
`[dev-dependencies]`: it launches the tool, reads its readiness line and
speaks its control socket (layout, input with receipts, observation,
capture, clipboard). A session's output is 800x600 unless the case names
another (`Compositor::start_sized`), always at scale one. Cargo resolves
a dev-dependency into the consumer's lock, so a consumer's recipe stages
that tree beside its others.
The tool's absolute UTF-8 path is forced through Cargo configuration as
`TD_TEST_COMPOSITOR`; ambient values cannot substitute another executable.
`trusted-test-root` is retained for this test command. The tool build's
explicit target directory is independent of `CARGO_TARGET_DIR`; the tests
still honor the gate's target directory. Ambient cross-target configuration
that does not produce the expected host binary fails, never reuses an old
binary. This is host test preparation, not a target artifact input.

A case keeps the compositor session and its client's runtime, TMPDIR
and files in `Directory::in_memory` directories under `/dev/shm`, or
under `/tmp` where, as on td, there is no `/dev/shm` and `/tmp` is a
tmpfs; a host with neither fails the case. A
session's runtime directory is a memory filesystem: a window's turn
loop creates its Wayland pool files and writes its files
synchronously, and on a disk filesystem a loaded host's writeback can
hold such a write past the five-second whole-request deadline of the
window's and the compositor's control sockets. `/dev/shm` may be
mounted noexec, so a program a case runs lives in a `Directory::new`
one under `/tmp`.

The wrapper requires successful Cargo exit and a final, exact, nonzero
passing libtest summary from this invocation. Embedded diagnostic markers
do not count; a later zero or malformed summary retires earlier evidence.
This parses the test harness's output, not adversarial executable output.
The parser rejects stdout beyond four MiB or 64 KiB per line. Standalone
runs inherit stderr. By default the host preflight captures stderr in
the consumer's log. With live forge output the command inherits stderr
and the wrapper forwards stdout before waiting for a complete line.
This includes the read that triggers rejection if a limit is exceeded.
The same parser checks each command separately in both modes.
Direct and host-preflight invocations have no total elapsed-time
limit. Hosted runs retain check-host memory/client-loss cancellation and
descendant containment; the direct command is not automatically hosted.
On normal completion or error the wrapper reaps its Cargo child and removes
only its owned scratch directories. The process fixture owns editor/compositor
cleanup. A hard-killed wrapper can leave its uniquely named scratch
directory behind.

# Native mail fixtures

The native td-mta wrapper uses the private test root with
`TD_TEST_TRUSTED_ROOT=mail`. The host root has no mapped owner in the
check host's user namespace. For a separate Cargo target under `/tmp`,
the fixture retains only its own CLI, store server and mail client from the
canonical profile directory and the TLS peer from the test executable's
directory.

td-mta's tests of the td-db store need no database installed: the wrapper
builds `td-db-server` from the same checkout and names it
in `TD_MTA_TEST_DB_SERVER`, and each test serves a fresh store of its own,
which lies in memory ("Synced fixture state on a loaded host"). A run of the
copy waits there for a store that has no time, as the service does, unless
the test is of a run that may not wait: the owner's requests in between can
take longer on a loaded host than the ten seconds an answer has. Only the run
directory is in the temporary directory: the server takes none below a
directory that others may write to, as `/dev/shm` is. The store has 32 MiB,
since creating one writes all of it, and grows if a test needs more. Tests
that run at once take about 60 MB each there, so `RUST_TEST_THREADS` bounds
what a host with many processors needs. The tests of the whole server keep
theirs on the disk, since a restore runs its server beside the store. One test
runs the whole server: every service as its own process, a store, `td-mail`
from the same checkout (`TD_MTA_TEST_MAIL_CLIENT`) as the client, and DNS, the
certificate authority, td-fetchd and the smart host as stand-ins inside the
test. Another copies an account from a made-up server and has `td-mail`
compare both. A change of `td-mail` itself selects td-mta's tests for it; a
change of what `td-mail` is made of does not. The mail server's other tests
run against its native TLS peer, protocol transcripts and the statements'
text.

The wrapper fixes glibc's `MALLOC_MMAP_THRESHOLD_` at its starting value of
128 KiB for td-mta's tests. Otherwise the threshold follows the largest block
freed, and the heap of every service thread keeps blocks of many megabytes
after their use, which `run-capped` counts against its ceiling.

# TLS session contention harness

td-crypto's session contention run is on demand, never in a gate or `ready`:

```text
td-builder gate-crates crypto-cargo perf --manifest-path td-crypto/Cargo.toml
```

It runs the one ignored `tls_session::tests::contention::session_contention` case in
release, through the same bounded output and passing-summary check, in
about half a minute. It needs no database and no network, and six free
hardware threads: run it on an otherwise idle host. Its `td-crypto-perf`
lines are the report; td-crypto/DESIGN.md says what it measures and
records results.

# Timing-leakage harness

The timing-leakage measurement of td-primitives' secret paths and
td-crypto's private-key PEM decoder runs on demand, never in a gate or
`ready`, from the executables an x86-64 portable build publishes, so it
measures the pinned toolchain's code (td-crypto/PORTABLE.md):

```text
td-builder gate-crates crypto-portable-build --archives DIRECTORY
taskset -c 7 td-builder gate-crates crypto-portable-leakage --artifact .td-build-cache/crypto-artifact-<NAR-sha256>
```

The second command runs the two ignored cases, td-primitives'
`leakage_tests::timing_leakage` and td-crypto's
`pem::tests::pem_timing_leakage`, with one test thread, through the same
bounded output and passing-summary check as the contention
harness. `TD_LEAKAGE_SAMPLES` (default 1000000) sets the samples per path;
a value that is not a count refuses.
At the default it takes about half an hour on a Ryzen 7 5700G
(td-primitives/DESIGN.md records each run's time), most of it the
public-key paths. Pin it to one otherwise idle CPU, as `taskset` does
above; the build runs first and unpinned, so the pinned run only
measures. A case fails when either positive control shows no leak or a
measured path shows |t| above 4.5. Rerun a failure before believing it, and
report it with its numbers. td-primitives/DESIGN.md says what is measured
and records results.

# Testing write failures

For a command whose result travels on stdout, exercise the normal binary
with stdout redirected to `/dev/full`. Check its exit status and stderr.
Use a buffered writer in a protocol test to exercise failure at flush,
and a second request to verify that dispatch stops when a reply is lost.
If an operation already changed state, check both that state and what
the diagnostic tells the caller about retrying.

For a file replacement, inject a short write followed by ENOSPC in the
staging file, then exercise file sync and directory sync separately.
Check the old bytes, permissions and links after a failure before
publication. A directory sync failure after publication needs a distinct
outcome because the new name may already be visible. The editor file
tests exercise these stages without filling a host filesystem.

# Synced fixture state on a loaded host

A fixture whose server must answer within a production deadline after
syncing its state, or whose own deadline spans a chain of syncs, keeps
that state in a `td_fs::TempDir` under `/dev/shm`, a memory filesystem
in the test root: on a disk filesystem a loaded host's writeback can
hold one sync for many seconds. td-forge's client tests keep each
database store there, whose commits must meet a transaction's
five-second deadline, and the review handler's passkey store, whose
replacement an operator command waits five seconds for; td-mta's tests
keep each mail store there, whose server has ten seconds to answer a
request; td-agent's two-conversation exchange keeps its store and outbox
there, whose syncs one timeout spans. The code under test is unchanged;
only its syncs stop waiting on the host's disk.

Another test's syncs count too when the code under test serializes on a
lock the whole test binary shares. td-agent's file tools hold one
(`MUTATIONS`) through each write's syncs, so every test that writes
through them keeps its tree under `/dev/shm`; otherwise one test's sync
on a loaded disk holds the tool host's calls in another past their
deadline.

Unsynced metadata work can stall for seconds too, so a fixture that
waits a bounded time for a thread's unlinks and renames, as td-agent's
background removal tests do, keeps its tree there as well, though
nothing in it syncs.

This relies on the test root's private `/dev/shm`, the memory
filesystem `run-capped`'s sandbox mounts for each run; a fixture run
outside that sandbox would share the host's. td-db-server's fixtures
keep their stores on disk instead, since its stores' syncs are what
those tests are about. A test there sends a transaction the writer
dropped past its deadline again, as a client does (`commit`), waits for
what must come with `HANG`, a bound only a hang meets, and makes its
store no larger, and its commits no more, than what it shows needs. Its
store does not grow unless its configuration names a `max-size`.
