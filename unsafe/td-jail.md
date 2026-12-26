# `td-jail` — the application sandbox

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The `td-jail` surface carries exactly FOURTEEN syscalls on x86-64
through one `syscall5` body: `unshare(2)`, `close(2)`, `ioctl(2)`,
`wait4(2)`, `kill(2)`, `setsid(2)`, `mount(2)`, `umount2(2)`,
`pivot_root(2)`, `capset(2)`, `capget(2)`, `prctl(2)`, and
`prlimit64(2)`, plus `seccomp(2)` with exactly one operation,
`SECCOMP_SET_MODE_FILTER`=1, and exactly two flag values. Ordinary
launches use flags zero. The dedicated Firefox seccomp-audit proof
variant alone uses `SECCOMP_FILTER_FLAG_LOG`=2 for the already-selected
outer filter. That flag does not change any filter action; it asks the
kernel to audit non-allow decisions so the root-owned proof unit can
compare them with the compiled roster. No application chooses the
operation, flags, or BPF program. The unshare wrapper accepts only the
two compiled namespace sets the application design permits:
`CLONE_NEWUSER|CLONE_NEWNS|CLONE_NEWPID|CLONE_NEWUTS`, with
`CLONE_NEWNET` either absent for a declared shared network or present
for an isolated one. There is no caller-provided flags word. After stage
2 mounts fresh procfs, a second wrapper accepts no arguments and issues
only `unshare(CLONE_NEWIPC)` (0x08000000). Both the jail and the builder
use the fresh-procfs checks in the builder section before executing a
workload. A third accepts no arguments either and issues only
`unshare(CLONE_NEWNS)` (0x00020000): stage 1 of a browser launch enters it
to hand security keys to the running jail (`applications/jail.md`,
"Security keys while a browser runs"). The ioctl wrapper accepts no caller-provided request,
descriptor or interface. Two requests serve loopback:
`SIOCGIFFLAGS`=0x8913 and `SIOCSIFFLAGS`=0x8914 over a pinned 40-byte
`ifreq` naming `lo`, preserving the kernel-returned flags while adding
`IFF_UP`, and reading `IFF_UP` back. A safe `std` UDP socket is only the
ioctl carrier and is dropped before inherited descriptors are swept. The
third is `TIOCSCTTY`=0x540e on descriptor 0 with argument 0, issued
once, by stage 1 alone, only under an authenticated `devices=tty` grant
(`applications/jail.md`). Before the request the launcher's three stdio
descriptors must be one open Unix98 pseudo-terminal slave, by device,
filesystem and inode, and stage 1 must already lead the detached
no-terminal session the containment bootstrap proved, which it asserts
from procfs; after the request, procfs's controlling-terminal field must
decode to that device with session and process group unchanged. The zero
argument never steals: a terminal another session owns is refused by the
kernel and the launch fails with that reason, before any registration,
namespace or cgroup exists. Stage 2 receives the terminal as its stdout,
a clone of that same descriptor 0 taken after the descriptor sweep,
re-reads the same procfs field against that descriptor before it mounts
anything, and hands the entry three clones of it; a launch without the
grant proves the field is zero and the descriptor is the null device,
and the transition probe asserts nothing. The device, filesystem and
inode readback is safe `std` `fstat` on a cloned descriptor, not a
fourth request.

The argv0-selected launch parent first spawns and waits on a later-born
stage 1, because that child cannot already be a process-group leader.
Stage 1 sets `PR_SET_PDEATHSIG=SIGKILL` and reads its exact parent back
from procfs to close the death-before-set race. A child whose
controlling-terminal field is zero whose stdin is not a terminal, and
whose process group is that exact parent's pid preserves and reads back
the group, keeping a supervisor's stop containment intact. Every other
child issues `setsid(2)` and requires its process group and session to
equal the returned id while the controlling-terminal field is zero. This
happens before authority resolution, registration, cgroup creation or
namespace work. Parent death therefore still kills stage 1, whose
proof-pipe and cleanup protocols tear down stage 2 and its cgroup.

Stage 1 is single-threaded when it issues the unshare call, writes
`setgroups` deny before the identity gid map, reads both maps back, and
checks that the user, mount and UTS namespaces changed. Application
launch derives the network choice from the authenticated permission
policy: isolation additionally requires that the network namespace
changed and brings up loopback, while `shared=network` requires that the
network namespace stayed identical and skips the loopback ioctl. The
probe always selects and reads back isolation. It enumerates
`/proc/self/fd` and closes every inherited descriptor above 2 before
opening the proof pipe. The `close(2)` entry exists because safe `std`
cannot take ownership of an arbitrary inherited descriptor, while
leaving one open would preserve an old-root handle across `pivot_root`.
An iterator's already-closed directory descriptor is the sole tolerated
`EBADF`. `td-sh`, which runs both the build-host recipe and the target
oracle, cannot forward virtual descriptors above 2, so each instead asks
the probe to open `/proc/self/status`, transfer its live descriptor with
safe `IntoRawFd`, verify that it is above stderr, and feed it through
the same sweep before stage 2 proves that only stdio survived.

The mount wrapper is reached only with the compiled probe plan or the closed
application plan resolved from a builder-authenticated spec. Stage 1 makes the
tree private, replaces its scratch `/tmp` with a fresh tmpfs, builds another
tmpfs as the root, binds only null/zero/full/random/urandom as individually
read-only mounts into a fresh nosuid/noexec `/dev`, mounts fresh devpts and
`/dev/shm`, mounts fresh `/tmp` and `/var/tmp`, and remounts `/dev` read-only.
The application plan also mounts an 8 MiB nosuid/nodev/noexec `/etc` tmpfs.
It binds only the closed runtime-configuration allowlist and applies the
filesystem-grant hardening loop recursively to every selected directory row;
synthesizes the fixed account, group, host, hostname, NSS and validated
per-application machine-id files; and binds the resolved pinned CA file
read-only. A direct
bounded resolver file is bound read-only only when authenticated policy shares
the network and the file exists. The `/etc` tmpfs is then remounted read-only.
Probe mode overlays the current executable as one read-only, nosuid, nodev,
executable file bind inside the otherwise-noexec `/tmp`, and source-identity
checks that bind before detaching the old root. Ordinary application mode
never creates an executable fixture mount. The dedicated Firefox seccomp-audit
proof variant is the one exception: authority resolves the root-owned,
mode-0555, bounded static seccomp helper from `/var/lib/td-test`, and stage 1
binds that exact inode
read-only, nosuid and nodev at its compiled `/opt` path. Stage 2 requires that
single `/opt` entry and its mount flags before Firefox can start. No manifest,
permission file, application argument, or environment value selects it.
Application filesystem sources are canonicalized outside the namespace;
reserved aliases and overlapping allowed grants are refused, deny
intersections remove the containing grant before creation, and source
type/device/inode are checked before and after the bind. Regular files require
exactly one hardlink throughout the transition. Every source, target, and
visible nested mount is preflighted before creation. Mountinfo device/root
identity comparison covers every visible mount below reserved trees, home
trees, denied sources, and other allowed sources, closing bind-mount aliases
that path canonicalization cannot see. Grant targets that overlap fixed
application state, `/oldroot`, `/root-write-probe`, or compiled jail mounts are
refused rather than replacing their readbacks. Directories use recursive
binds. Every mountinfo row below each
target is remounted `nosuid,nodev,noexec`, deepest first, and every row is also
read-only for a read-only grant; both stages read the complete policy back.
Only the jail target and typed mode cross into stage-2 argv. An absolute target
can have the same spelling as its host source, but stage 2 never interprets it
as mount authority. Stage 2 mounts a
fresh procfs for the PID namespace it inhabits while the old procfs is
still visible (the kernel's `mount_too_revealing` rule requires that),
pivots, changes directory to `/`, detaches the old root, removes its
mount point, and remounts the new root read-only. It reads mountinfo back,
requires only PID 1 in procfs, checks the exact root and device entries,
exhaustively checks every grant-created scaffold outside the dynamic private
home, checks device numbers, modes and every device-bind flag, and proves the
base root, `/dev`, and device binds are read-only while procfs, devpts,
bounded `/dev/shm`, `/tmp`, and `/var/tmp` carry their compiled writable,
no-exec flags and size ceilings. The application action additionally reads
back its bounded private `/run` and exact selective `/etc`, including every
runtime nested mount, synthesized contents, CA PEM shape, conditional resolver
mount, size ceiling and `EROFS` write refusal. Read-only bind metadata does not
prevent the compiled character devices from performing their device
operations; the probe writes to `/dev/null` after the remounts. The mountinfo
`ro` row is the evidence that
the bind remount itself succeeded; the `EROFS` write probes separately prove
there is no writable route at `/app` or `/usr`, even when their source
superblock is already read-only. Writable probes use an unpredictable
create-new path and unlink it before writing through the open descriptor, so
ordinary completion and every failure after unlink leave no state litter. They
do not sweep prefix-matching residue because an application may own such a
lookalike. Interruption in the single create/unlink syscall window can leave the
empty `.td-jail-write-probe-*` name behind in a writable application-state or
granted host directory. A same-uid process can also rename that name during the
window, but it already has direct authority over each writable probe target.

The installed browsers' plan differs in two mounts, for the same purpose.
Their `/dev` and `/sys` are made `MS_SHARED` (0x100000) instead of
remounted read-only by stage 1; stage 2 makes its tree `MS_SLAVE` (0x80000)
with `MS_REC`, remounts its own two mounts read-only, and refuses a mount
that is shared, either of the two without a master, and any other mount
with one. `td-jail/src/key_feed.rs` alone uses the two flags, builds the
lasting root of stage 1 and issues its later mounts, whose paths are a
hidraw number and that device's own sysfs path.
It keeps `CAP_SYS_ADMIN` effective and permitted and nothing inheritable
or ambient, reads that back, and starts no program or thread. From the old
root stage 1 keeps three files of the application's cgroup open for
reading, for the report below.

`capset(2)` and `capget(2)` use capability ABI v3 and a compiled
two-word structure. `prctl(2)` has exactly EIGHT operations:
`PR_SET_PDEATHSIG`=1, `PR_GET_DUMPABLE`=3, `PR_SET_DUMPABLE`=4,
`PR_CAPBSET_DROP`=24, `PR_CAPBSET_READ`=23,
`PR_SET_NO_NEW_PRIVS`=38, `PR_GET_NO_NEW_PRIVS`=39, and
`PR_CAP_AMBIENT`=47;
the last has exactly THREE sub-operations, `IS_SET`=1, `RAISE`=2 and
`CLEAR_ALL`=4. Stage 1 preserves its current effective and permitted
sets while making only `CAP_SYS_ADMIN` inheritable, clears then raises
that one ambient bit, drops every capability named by the kernel's
bounded `cap_last_cap`, and reads all of it back. A safe `Command` spawn
creates stage 2;
before releasing it, stage 1 verifies `/proc/<child>/ns/pid` differs
from its own original PID namespace. Stage 2 refuses unless its
namespace PID is 1 and a fresh 32-byte proof arrives on the stdin
descriptor stage 1 explicitly installed. Stage 2 installs a `SIGKILL`
parent-death signal before mounting. On the application-launch path, after the
filter readback, a watcher retries an interrupted read and treats proof-pipe
EOF, unexpected data, or any other read error as fatal, closing the
set-before-check race without relying on a parent PID invisible in the new
namespace. Before
mounting it requires
effective, permitted, inheritable and ambient to equal exactly
`CAP_SYS_ADMIN`, the bounding set to be empty, and the syscall and
`/proc/self/status` readbacks to agree. After the mount readback, stage 2
clears ambient first, empties effective, permitted and inheritable, and
requires all five capability rows to be zero.

`prlimit64(2)` is reached only through `set_and_require_data_limit`. Both
calls fix pid to self (`0`) and resource to `RLIMIT_DATA`=2. The first sets
the soft and hard limits to the same byte count, the authenticated policy's
resolved `memory-max`; the second supplies no new limit and reads the exact
two-u64 structure back.
Stage 2 performs both before it creates its watcher thread or application
child. No caller selects a pid, resource, unequal soft/hard pair, or old-limit
destination.

After capability removal, stage 2 validates the compiled constant cBPF
program, sets and reads back no-new-privileges, installs that exact
program, and requires `/proc/self/status` to report `NoNewPrivs: 1` and
`Seccomp: 2`. It remains single-threaded through installation. Ordinary
launches pass flags zero; only the dedicated Firefox seccomp-audit proof
variant passes the compiled `SECCOMP_FILTER_FLAG_LOG` value. Only after
the readback does it create the liveness watcher, which therefore
inherits the filter; the embedded-source test pins that ordering. The
filter's instruction count is derived from its array, and a safe
validator refuses unknown opcodes, offsets, actions, out-of-range jumps,
wrong lengths, more than the kernel's 4096 instructions, and programs
without a final return before the raw syscall sees them. The program is
policy, never caller data. Its test interpreter executes the exact array
over every rostered syscall and the argument-sensitive rules. A separate
non-shipped C probe recipe, compiled in the Debian build root against td
glibc, consumes a bounded serialized copy and checks the real kernel's
errno and kill behavior on an unconstrained build host and in the td-vmm
target fixture. Its standalone mode additionally forks an unconfined
i386 exit(0) through int 0x80, requiring normal exit, then repeats that
pointer-free call after installing the filter and requires SIGSYS. The
kernel enables this ABI for td-jail's development policy, which admits
ordinary i386 code, and so this probe can prove the kill
(`linux-x86-64.rs`); the ordinary filter still kills every non-x86-64
architecture before decoding syscall numbers. Only that exact standalone
helper's i386-exit kill, beside its x32 kill, is excluded concurrent
activity in the Firefox audit parser. It never counts toward Firefox's
19-probe evidence set. The host harness builds that helper directly, so host-policy
smoke tests cannot prevent the target oracle from booting. A host with
no filter but inherited no-new-privileges may skip the impossible
pre-install negative leg. One with an inherited filter validates the
artifact but skips behavior because filters cannot be removed and the
outer policy could alter results. The target invocation allows neither
case and requires both initial states to be zero. The host stages the probe on the
disposable volume. The guest's `bootsuccess` unit copies the probe
and exported filters into a root-owned, non-writable `/run` tree
before dropping identity and gates guest health on the exact result.
The host harness requires an exact console marker line, allowing a
kernel record at its end. Reaper descendants
require the installed restriction and filter readbacks too. The Firefox
physical-input boot separately reuses the static helper after td-jail
has installed the outer filter with its exact LOG flag. The helper
issues its 19 probes and then replaces itself with the authenticated
Firefox entry in the same pid. A root-owned bounded parser requires the
complete helper audit set between root-only begin/end records that
traverse the same audit queue. It refuses audit loss anywhere in the
bounded snapshot, plus kernel-log overrun or byte-ceiling truncation,
malformed identities, wrong action classes, or any denial the compiled
filter does not make before the harness accepts the distinct Firefox audit
marker. Exact returned errno remains the C helper's behavioral check
because Linux masks action data out of the audit record.

`wait4(2)` is pinned to pid -1, a null rusage pointer, and either zero or
`WNOHANG`. `kill(2)` is likewise closed: its pid is always -1 and its signal
is exactly `SIGTERM` or `SIGKILL`; callers choose only between two
argument-free wrappers. After the direct application exits, PID 1 sends
`SIGTERM`, polls and reaps for two seconds, then repeatedly sends `SIGKILL`
while polling and reaping for at most two more seconds. If PID 1 has not yet
observed `ECHILD`, it exits with an error and kernel PID-namespace teardown
supplies the final hard stop. Reap accounting is fixed-size rather than
proportional to a hostile child table.

Through the probe-only single-file bind, the transition probe launches a
zero-capability child that creates a grandchild and exits without
waiting, then requires PID 1 to reap both the direct child and the
reparented orphan with successful raw statuses under one bounded
deadline. Only after `ECHILD` makes the report pipe nonblocking does it
read the orphan PID and verify the exact collected set. It then creates
two long-lived reparented orphans: the production survivor cleanup must
reap the first exact PID with `SIGTERM`, and its shared hard-phase
implementation must reap the second exact PID with `SIGKILL`, both under
the installed filter. Namespace exit removes the probe-only mount. The
same transition has one closed application action. A `/bin` symlink
selects a name by argv[0]; safe Rust reads the immutable image
configuration, sorted registry and canonical builder-owned spec, then
accepts only the builder-authenticated spec with optional shared
network, the Wayland socket and the closed typed filesystem subset. The
runtime parser closes the spec grammar and uses the shared permission
type's exhaustive network-plus-Wayland-plus-filesystem-and-resources
predicate; adding another policy field cannot silently widen this
action. The image compiler selects the fixture's empty runtime. Stage 1
binds authenticated package/runtime trees read-only, the exact
compositor socket read-only, application-owned persistent state
read-write, one application-owned volatile runtime directory read-write,
and only the resolved filesystem grants. Package and runtime binds are
builder-authenticated. State sources are canonicalized and checked for
the application uid, private mode, source device and subtree root before
stage 2 can enter them. Grant sources are canonicalized to regular files
or directories and refused when they alias a reserved tree. The only
exception is a source physically and strictly below the exact real home
overlapping a reserved identity that strictly contains that home; the
source cannot carry the reservation's siblings. Exact state and
whole-home aliases remain refused in the shipped topology; the
backing-volume reservation refuses every whole-home alias there. Sources
are pinned by type/device/inode across the bind. Thus the shipped `/home
-> /var/home` alias and mountinfo's escaped path fields resolve to the
same identity the kernel records. This is not isolation from an
unsandboxed same-uid process, which can replace its own state path
during launch; that process already has direct authority over all
application state. The volatile runtime bind carries the fixture's
readiness socket across the otherwise-private `/run`; safe Rust on the
host probes the per-application end before trusted guest evidence. Stage
2 performs the same mount/capability/filter readbacks before spawning
the entry. Before stage 2 is released, stage 1 creates one direct child
of the delegated `/sys/fs/cgroup/td-user-1000` root, writes and exactly
reads back `memory.high`, `memory.max`, `memory.oom.group=1`, and
`pids.max`, and moves the blocked stage-2 pid through `cgroup.procs`.
The same safe filesystem path writes and exactly reads `cpu.max`;
diagnostics read the required CFS-bandwidth rows from `cpu.stat`. Stage
2 re-reads its exact unified membership from procfs before setting
`RLIMIT_DATA`. The cgroup filesystem remains masked by the mount plan,
so the application cannot move itself into a sibling. Before the leaf
exists, stage 1 starts a cleanup bootstrap with cwd `/` and retains a
close-on-exec pipe. The bootstrap issues `setsid(2)`, proves its new
session and zero controlling-terminal field, and only then spawns the
watcher. The watcher issues the same proved detachment and sends one
readiness byte. It was therefore never present in a terminal-member
snapshot that could still signal the bootstrap and stage 1 after
readiness. Stage 1 does not create the leaf until it receives that byte.
After PID 1 and its descendants are reaped, stage 1 reads
`memory.events`, `memory.peak`, and `cpu.stat`, releases the leaf to the
watcher, and closes the pipe. Normal exit, signal, and abort therefore
use the same bounded drain and removal. The watcher's detached session
survives both process-group and controlling-terminal shutdown.
Controller operations remain safe filesystem I/O. It preserves the
direct entry's status while bounded survivor cleanup drains the
namespace to `ECHILD`; the transition probe exercises both natural
orphan reaping and forced survivor cleanup. No caller supplies a mount,
filter, namespace or raw syscall argument. The application entry,
environment and argv cross the authenticated stage boundary as inert
argv data and are grammar-revalidated there; binding them to the
authenticated spec remains stage 1's job. Stage 2 itself execs with an
empty environment; only the final ordinary application child receives
the compiled environment after the capability and filter readbacks.
Stage 2's argv includes the one-use proof token, entry, environment,
filesystem jail targets and typed modes, and application arguments.
Before launch it becomes non-dumpable, so procfs denies the unprivileged
child PID 1's `fd`, `exe`, and `environ` entries but continues to expose
`/proc/1/cmdline`. None of the stage-2 argv values may be a secret; the
child's own arguments and environment are likewise application-visible.
The child cannot reopen PID 1's executable or proof descriptor, no
td-jail binary exists in its mount plan, and the installed filter
refuses the namespace transition. In launch mode, stage 2 receives the
proof pipe on stdin, null stdout and one bounded diagnostic pipe on
stderr. It sets and reads back PID 1 as non-dumpable, pre-opens the
application's null stdin/stdout/stderr, and then spawns it. PID 1
retains the proof reader for its filtered liveness watcher and the
diagnostic writer through the application's final status. Spawn and
post-spawn failures therefore still reach stage 1, while procfs denies
the same-UID application access to PID 1's descriptors. A separate
trusted unit probes the post-frame readiness socket before emitting the
td-vmm marker; it is not deployment-success authority. The application
inherits no descriptor through which it can emit the marker, flood the
console, or alter terminal state. The readiness socket is same-UID
evidence rather than an authenticated peer: another uid-1000 process can
satisfy the probe, so this is an image-test oracle, not hostile-payload
attestation.

The `workspace` launch kind (`applications/jail.md` and
`applications/host-mode.md#the-workspace-kind-on-a-host`) adds no
syscall, operation, flag value or unshare set. It is reached only as the
exact `td-jail --workspace LAUNCHER-PID SPEC`, refused where the product
configuration is installed. Before the session bootstrap its outer
process sets `PR_SET_PDEATHSIG=SIGKILL` and then requires its direct
parent, read from procfs, to be the named launcher, binding the instance
to its launcher as stage 1 is bound to td-jail. Stage 1 selects the
shared-network unshare set for the optional `profile=development` spec,
otherwise the isolated set and loopback. It checks the selected
namespace identities and maps the caller to itself. Development selects
a third compiled policy, assembled from fixed x86-64 and i386
instruction tables by `seccomp::development_program`, with its
architecture dispatch and jumps validated before installation. Reviews
and maintenance retain the workspace filter. Development allows ordinary
code, nested namespaces and mounts, with the exact denial roster and
inherited-mount boundary in `applications/jail.md`. It is installed
through the same raw installation wrapper. The workspace launch test
reads the optional kernel fallback interface `sit0` through td-netd's
`sys::ioctl` (`unsafe/td-netd.md`) on a test-owned AF_INET datagram
socket. Its two requests are SIOCGIFHWADDR and SIOCGIFFLAGS, each with a
40-byte x86-64 ifreq for that name. It requires hardware type ARPHRD_SIT
and IFF_UP clear. The standalone Rust development probe under
`td-jail/tests/support/` uses this module's mount and detach wrappers in
its own nested namespace. Its test-only FFI admits three fixed x86-64
calls. It unshares CLONE_NEWUSER | CLONE_NEWNS, checks keyctl with
all-zero arguments for EPERM and checks open_tree(AT_FDCWD,
"../repository", OPEN_TREE_CLONE) for refusal. The path names the
fixture's sibling repository. The call returns no descriptor for use by
the probe. The integration test pins the calls and flags. Rust file
operations set the uid/gid maps and setgroups policy. The static ELF32
companion only gets its PID and exits. Neither helper enters a shipped
program. Its mount plan is the compiled base plan, with `/tmp` and
`/var/tmp` executable; the host's compiled system-tree list bound
recursively read-only, `nosuid` and `nodev`, or recreated as the same
link; a `/run` holding only a compiled link name, to a target inside a
bound tree; an `/etc` tmpfs of synthesized files and a compiled
allowlist of host entries, bound read-only and `noexec`; with a spec's
Flathub runtime, on td only, the held runtime tree at `/usr` through the
application kind's own bind and read-only remount (`MS_BIND`, then
`MS_REMOUNT|MS_BIND|MS_RDONLY|MS_NOSUID|MS_NODEV`), `/lib` and `/lib64`
links into it in place of the host's `/usr`, `/lib` and `/lib64`, and
the runtime's loader files in `/etc` in place of the host's, through the
application kind's runtime-entry bind, the descriptor sweep keeping that
runtime's lock in stage 1 as an application launch keeps its generation
locks (close-on-exec, so stage 2 starts without it); with
`native-glibc`, in place of the host's `/lib` and `/lib64`, a `/lib`
directory of links into td's glibc and gcc-runtime store outputs on the
root tmpfs before its read-only remount, and a `/lib64` link to it,
through the same `mkdir` and `symlink` the plan makes; at most four
admitted program files, read-only and executable, device and inode
checked; and the admitted directories at their real paths through the
same grant bind and hardening loop, `noexec` but for worktrees and
development's private home and shared trees, which keeps a flag the host
set on a row. A sandbox may mount its private home at the human's home
path inside the new root. It prepares each nested view in the private
staging tmpfs, opens or creates real destination directories relative to
pinned parent descriptors, then recursively binds the hardened view onto
the pinned final directory and checks the bind source again. Development
may replace the ephemeral scratch mounts with four admitted persistent
directory binds at compiled targets `/tmp`, `/var/tmp`, `/dev/shm`,
`/run`; only `/dev/shm` is noexec. These use the same bind operations
and identity checks; stage 2 checks mount flags and writable directories
without requiring tmpfs sizes or empty contents. Admission refuses a
pseudo-filesystem mounted below any of them. Stage 2 reads it all back,
down to every scaffold directory's names, the runtime's links, flags and
loader entries, and the absence of any unplanned mount, before it clears
capabilities, then installs the selected profile's filter. For the
isolated profile this is the second compiled program,
`WORKSPACE_FILTER`: the standard filter but for its socket rules, which
refuse `socket(2)` for `AF_UNIX` with `EPERM` and admit `socketpair(2)`
only for `AF_UNIX` with `SOCK_STREAM` or `SOCK_SEQPACKET`,
`SOCK_NONBLOCK` and `SOCK_CLOEXEC` masked off. The kind selects the
program; no caller does. The interpreter test runs both programs over
the standard/workspace roster and requires those two to differ only in
their socket rules; development has its own two-ABI interpreter oracle;
the C kernel probe covers the standard, mail, news and software web
programs. The interpreter also checks the web render variant, selected
only after verification of the packaged browser's render mount. It adds
the ten client ioctl requests in `WEB_DRM` to the web filter. The
workspace program's kernel behaviour is the ignored live launch
tests', which need unprivileged user namespaces: a Rust probe inside an
instance finds a Unix socket refused, a stream pair made, a datagram
pair refused, a child spawned on std's fork path (which makes a
sequenced-packet pair), and loopback alone. The launcher's stdin and
stdout must be one socket, by `fstat` identity, and an unnamed,
connected Unix stream socket by its row in `/proc/net/unix`, read before
the unshare in the launcher's network namespace: safe file I/O, not
`getsockopt`. Stage 1 keeps it as its stdio, stage 2 receives the proof
pipe, a clone of the socket as stdout (checked to be a socket, with a
zero controlling-terminal field) and the diagnostic pipe, and the entry
receives two clones of the socket and the null device. Stage 2 sets no
data limit: the instance keeps whatever it inherits. Non-dumpability,
the liveness watcher and the reaping are an application launch's.

There is likewise no `fork`, `pre_exec`, `clone`, `setns`, or caller-
supplied namespace, mount set, or BPF program. A fifteenth syscall, a ninth
prctl operation, a second seccomp operation, a seccomp flag outside the exact
`{0, SECCOMP_FILTER_FLAG_LOG}` set, a fourth ambient sub-operation, a third
unshare flag set, or a compiled seccomp policy beyond the standard, workspace,
development, mail, news and both web programs is an amendment here. The mail, news
and web programs (`applications/jail.md#per-application-allowlists`) add
no syscall or installation path: stage 2 installs one of them through
the same wrapper and flags, in place of the standard program, for the
name and runtime stage 1 selects. The web program's additional
argument rules for shutdown, seccomp filter installation, pidfd_open,
pidfd_send_signal and close_range admit [td-web-content's
launcher](td-web-content.md). The web-only linkat rule admits the
AT_FDCWD source base and AT_SYMLINK_FOLLOW flags for the
[unnamed file publisher](td-editor.md). The launcher's child filter is
installed by that crate, independently of td-jail.

The development workspace device plan includes /dev/tty through the
typed character-device bind, not a further syscall. Its offline variant
uses the isolated unshare set and the development seccomp filter.
