# Resource caps

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

Decision 15 is the one with a concrete, checkable answer, and half of it
already exists in td.

**Use `RLIMIT_DATA`, not `RLIMIT_AS`** — td already made this call and
wrote down why (`builder/src/sys.rs`). The reason needs stating more
carefully than that comment does, because Linux 4.7 changed what
`RLIMIT_DATA` covers and the loose version of the argument is no longer
true.

Since 4.7 `RLIMIT_DATA` bounds `brk` **and private writable mappings —
file-backed ones included**, not only anonymous. So it is not the
brk-only limit the older folklore describes and it does count a
runtime's heap arenas. What it still does not count is address space
reserved **without write permission** — the `PROT_NONE` reservation a
runtime makes up front and then `mprotect`s piecewise as it grows —
which is exactly the pattern that makes `RLIMIT_AS` unusable. It also
does not count **shared** mappings, which is the exclusion that matters
most here: Firefox's memfd-backed shm pools are shared, so the pixels a
browser holds are outside this limit entirely. That is another reason
the cgroup is the real bound and this is the backstop.
So the conclusion survives and the margin is narrower than "it ignores
virtual reservations" suggests: `RLIMIT_DATA` tracks memory a process has
actually made writable, `RLIMIT_AS` tracks every mapping including
reservations that will never be touched, and Firefox reserves liberally.
An `RLIMIT_AS` cap tight enough to matter kills it for reasons unrelated
to memory used. `td-jail` instead sets both halves of `RLIMIT_DATA` to the
authenticated policy's resolved `memory-max` value exactly. It is a
per-process backstop to the aggregate cgroup ceiling, not a separately
tuned policy number. Because stage 2 cannot raise a hard limit, a launch
from a context whose hard `RLIMIT_DATA` is below the resolved
`memory-max` fails with `EPERM`; no td session component sets one, and a
scaled value can exceed one that a fixed value fitted under.

Private writable thread stacks count at their reserved size, not at the pages
they have faulted in. A runtime using glibc's usual 8 MiB pthread stack can
therefore reach a 64 MiB fixture limit at roughly eight threads even while its
physical footprint is smaller. `pids-max` is an independent ceiling, not a
promise that every admitted task can reserve a default-sized stack. This is an
intentional cost of keeping the per-process backstop equal to `memory-max`;
applications that need a different thread/stack ratio need a larger reviewed
resource policy or smaller explicitly configured stacks.

(`builder/src/sys.rs`'s comment carries the loose version and should be
tightened when that crate is next touched — noted here rather than fixed,
since it belongs to the engine and not to this design.)

**But rlimits alone cannot answer the question that was asked.** They
are per-process and inherited across `fork`, so a limit is a bound on
*each* process, not on the application. Firefox is deliberately
multi-process — a main process plus content, GPU, RDD and socket
processes — so a 2 GiB `RLIMIT_DATA` with eight content processes bounds
the browser at sixteen gigabytes plus change, which is not a cap in any
sense the maintainer meant. The per-process limit is still worth having
as a runaway backstop: it turns one leaking process into one dead
process instead of a dead machine.

**Set the HARD limit, not just the soft one.** A process may raise its
own soft limit up to the hard limit without any privilege, so a backstop
written only to `rlim_cur` is a suggestion the application can decline —
and a runtime that catches an allocation failure and retries after
raising its limit is doing something entirely reasonable from its own
point of view. `td-jail` sets both to the same value before `exec`, and
that is one-way: not because of `NO_NEW_PRIVS` (which is about privilege
gain through `exec` and has nothing to say about limits) but because
raising a HARD limit requires `CAP_SYS_RESOURCE` in the **initial** user
namespace — `capable()` rather than `ns_capable()` — so it holds even
for a process that owns every capability in a namespace of its own,
which is exactly what a jailed app can arrange. Setting it is a
**prlimit64(2)** call on the `unsafe/td-jail.md` surface: `CommandExt`
cannot do it, and `std` exposes no rlimit API at all.

**The aggregate bound needs cgroup v2**, which is why the kernel
prerequisite (`applications/kernel-prerequisite.md`) pins the memory,
PID, fair-scheduler, and CFS-bandwidth controller symbols rather than
deferring them. The shape:

- `td-svc` (root) creates the session's cgroup subtree at boot and
  **delegates** it, which is the same thing systemd's `user@.service`
  does and the only way an unprivileged `td-jail` may create children in
  it. The delegation set is **three files, not one**: the directory,
  `cgroup.procs`, AND `cgroup.subtree_control`. The third is
  load-bearing — without ownership of `cgroup.subtree_control` the
  delegate cannot enable the `cpu`, `memory`, and `pids` controllers for
  the cgroups it creates, so their leaf controls never come into
  existence and every write below fails `ENOENT`. (`cgroup.threads`
  completes the conventional set and is harmless to include.) The
  failure mode is worth stating because it is not "permission denied"
  but "the file is not there", which reads like a kernel-config problem
  and is not one.
  Delegation is not an isolation boundary against a trusted, unconfined
  process with the same uid: such a process has the same authority to change
  child controls. The confined application cannot do that because cgroupfs is
  masked inside its mount namespace; td's other uid-1000 session components
  are therefore part of the trusted session boundary.
- **Two cgroup-v2 rules make that delegation fail if it is a bare
  `chown`.** Controllers are
  enabled TOP-DOWN — every controller must already be in the parent's
  `cgroup.subtree_control` before the delegate can enable it in its own —
  so `td-svc` enables it down the chain at boot rather than assuming a
  distribution did. And a cgroup with member processes cannot enable
  controllers for its children (the "no internal processes" rule), so the
  delegated directory must stay EMPTY: session processes live in a leaf
  beside the per-instance ones, never in the delegation root. Get that
  wrong and the write to `cgroup.subtree_control` fails `EBUSY` — a
  different failure from the `ENOENT` above and, unlike it, one that
  points at the file rather than at the design.
- `td-login` moves a uid-1000 session into that fixed `session` leaf while it
  is still root and reads the unified membership back before dropping
  credentials. Stage 1 therefore starts in the session leaf; when it moves
  blocked stage 2 into a sibling per-instance leaf, the delegated root is the
  source/destination common ancestor and uid 1000 owns the required
  control files. Activated app accounts select `td-app-APP_UID/session`
  instead, sandbox and workspace accounts `td-workload-UID/session`, and
  the Flathub runtime account (UID 998) `td-runtimes/session`. Firstboot
  prepares the installed assignments' sibling delegations after td-svc's
  root controller setup, then their private `/run/user/APP_UID`
  directories. The pre-session, ownership and refusal rules are in
  `td-authd/DESIGN.md` under Application runtime preparation. Stock
  application accounts consume this preparation together with root
  launch, grants and private fetch services.
- `td-jail` creates one cgroup per instance, writes `memory.max`,
  `memory.high`, `pids.max`, and `cpu.max` from the resolved permission policy,
  then moves stage 2 into it *before* spawning the app, so every descendant is
  inside by construction. Permission format 2 carries the explicit CPU quota
  and period; format 1 inherits the reviewed `100000 100000` baseline.
  Format 3 lets either memory value be a floor plus a whole percent of
  physical memory, which td-jail resolves at launch from `MemTotal` in
  `/proc/meminfo` (`applications/packages.md#what-a-package-is`); every
  write, readback and diagnostic carries the resolved bytes.
  The bounds mirror the pinned kernel and there is no `max` spelling.
- **Browser render-node exception to premise 6.** If Firefox or td-web receives
  `devices=dri`, its CPU, process and memory controls still apply.
  The pinned kernel leaves some amdgpu buffer memory outside the
  application's cgroup charge. On the two supported APUs this uses
  system RAM. Only Firefox and the packaged td-web browser may receive
  the grant with that gap. Page-script workers have no device access.
  Other applications must wait for a bound on GPU memory.
  `applications/hardware-rendering.md`, "Device memory", records the
  allocation paths and the resolved kernel configuration.
- Before creating the leaf, stage 1 starts a cleanup bootstrap with cwd `/` and
  retains a close-on-exec keepalive pipe. The bootstrap enters and proves a new
  session before spawning the watcher; the watcher enters and proves its own
  new session before sending readiness. A stale terminal-member snapshot may
  still kill stage 1 and the bootstrap, but cannot name the later-born watcher.
  Normal exit collects diagnostics, releases the leaf to that watcher, and
  closes the pipe; signal or abort closes it implicitly. All three paths
  therefore use the same bounded drain and removal without consuming the
  bounded active scan. `setsid(2)` is the fourteenth syscall of the
  `unsafe/td-jail.md` roster; controller operations remain ordinary safe
  filesystem I/O.
  Failure to drain within ten seconds makes even a clean entry status a launch
  failure; td does not report success while charged descendants remain live.
- `memory.swap.max` is written equal to `memory.max` and read back. The
  desktop swaps to zram (`td-init/src/zramswap.rs`), whose compressed pool
  is charged to no cgroup, so reclaim at the ceiling would otherwise move
  the application's pages there and keep the cgroup under `memory.max`
  while the machine's memory went on filling, the kernel's own default
  being `max`. With the bound, an application may swap as much as its
  memory ceiling and no more; past that, reclaim fails and the group OOM
  kill below ends it. A ceiling that scales with the machine scales this
  bound with it: Firefox may swap pages amounting to 35% of the machine's
  memory into the uncharged zram pool, about 11.2 GiB before compression
  on a 32 GiB machine.
- `memory.high` before `memory.max` matters: `high` throttles and
  reclaims, `max` invokes the OOM killer inside the cgroup. A browser
  that gets slow near its ceiling is better behaviour than one that
  loses a tab, so set both, `high` below `max`.
- `cpu.max` covers the fair scheduler only. td deliberately keeps
  `RT_GROUP_SCHED` off: applications get no real-time scheduling grant, and a
  real-time task in the populated hierarchy root cannot prevent td-svc from
  enabling the delegated CPU controller. The exact quota/period readback and
  required `nr_periods`, `nr_throttled`, and `throttled_usec` rows in
  `cpu.stat` prove the bandwidth interface rather than CPU accounting alone.
- **`memory.oom.group=1` is not optional.** `memory.max` on its own
  does not bound *the application*; it bounds the cgroup, and the memcg
  OOM killer's default is to pick a single process. For Firefox that is
  one content process — so the browser loses a tab, keeps running,
  allocates again, and the cycle repeats: exactly the "eating all my
  RAM" behaviour the premise named, now with tab loss added.
  `oom.group=1` makes the kill atomic over the whole cgroup, which for a
  jailed app is the whole app. The other half of the same point: an
  allocation can simply **fail** at the ceiling rather than triggering
  any kill at all, and a process that handles `ENOMEM` badly hangs
  instead of dying. So `memory.high` is what keeps the machine usable
  and `oom.group` is what makes the failure clean; neither substitutes
  for the other.
- Read `memory.events`, `memory.peak`, and the bandwidth rows from `cpu.stat`
  back for diagnostics: an app killed for memory or throttled for CPU should
  say so rather than looking like an unexplained failure or slowdown.
  A browser's stage 1 opens the three files before it leaves the host's root
  (`applications/jail.md`, "Security keys while a browser runs").
- A product jail carries abnormal entry status back through its waiters.
  A memory kill in the leaf takes precedence over the entry status.
  After reaping, the outer waiter has host filesystem access even for
  browsers. It spends at most a second trying to report a fixed reason
  to the compositor's application-exit socket (td-compositor/DESIGN.md,
  "Dedicated compositor socket ownership"). The jail passes no application
  data or diagnostics. Normal exit, hangup, interrupt and termination are
  quiet. A kill without evidence of a memory limit is reported as a kill.
- On the desktop, td-svc's early OOM killer (`td-svc/DESIGN.md` §12) may
  end an instance whole through its leaf's `cgroup.kill` when the machine,
  not the app, runs short. `memory.events` does not record that kill; the
  watcher's log (`/var/log/svc/oom-watch.log`) and the console do. An app
  throttled at its own `memory.high` on a machine with memory to spare is
  not a trigger, so "slow, not dead" still holds for the app alone.

The hierarchy leaves PID 1 and system services at the hierarchy
root, which cgroup v2 explicitly exempts from the no-internal-process
rule, beside the empty delegated `td-user-1000` root. Application
sessions and per-instance leaves are the only descendants placed under
the delegated subtree. The jail also supports the reserved application
identity range through separate direct children
`/sys/fs/cgroup/td-app-UID`, selected only from the externally verified
launch UID. These are siblings of the human delegation, never
descendants of a human-owned cgroup. Creation and live probes require
the selected delegation and its control files to have the actual
external UID/GID and the same controller policy as above. Cleanup parses
a canonical membership and refuses a different external UID before
filesystem access. The inner namespace's UID 1000 does not select this
root. The reserved application UID range is owned by
`td-authd/DESIGN.md`'s Principal registry prerequisite. Its Fixed
terminal launch prerequisite already limits the current human launcher
to UID 1000; the broader human registry range does not provision
additional session cgroups. Accordingly, the sole human delegation
remains `td-user-1000`; other human/service IDs have no application
delegation. Applications assigned to another human session still select
their own assigned external UID, not that human UID. Stock applications
use those dedicated subtrees after root provisioning; the human subtree
contains the human session and its terminal processes. The membership
parser proves shape and matching ownership, not that an application
principal was enrolled.

Per-app values live in the same per-package permission file as the filesystem
and device grants (decision 9). Omission means a quarter of the machine's
memory high and 35% of it max, with floors of 1 GiB and 1.25 GiB, 4,096
tasks, and one fair-scheduler CPU rather than unlimited: *unlimited* is
the setting that produced the complaint. An application the kernel ended
at its max has that as the first words of td-jail's error, in its unit's
log, with the MiB it had.

---
