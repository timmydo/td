# td-svc — the service supervisor

This file is the normative specification for `td-svc`. Where the code and
this document disagree, one of them is a bug. Several invariants below are
not checkable by any compiler or lint — they are recorded here because the
failure modes they prevent are silent, and because each was found the hard
way rather than reasoned out in advance.

The private supervisor control verb `stop-instance NAME MEMBER-PID PROC-INODE`
stops the named unit only when the pinned process is the current leader or
one of its descendants. The supervisor retains the leader directory from
spawn and checks membership in the same dispatch that starts the stop.
The ordinary stop path owns the grace deadline and restart suppression.

## 1. Why the split exists

PID 1 (`td-init`'s `init` applet) supervises with **no signals at all**: a
blocking `wait4(-1)` is its event loop. That invariant is worth keeping — it
means PID 1 has no handler surface, no self-pipe, and no reentrancy — but it
costs three things the system needs:

- **Declared ordering.** The inittab encodes start order positionally, in
  line order plus a comment. `netup` must follow `rootcheck`, which must
  follow `td-firstboot` (it asserts the minted identity is readable), and
  `sshd` is fail-closed on the host key `td-firstboot` mints. None of that
  is expressed anywhere a machine can check.
- **An owner for shutdown.** Because PID 1 has no `::shutdown:` action,
  every script that decides to reboot runs `/etc/shutdown` *itself*. There
  are two such initiators, and the only thing holding the rule together is
  a test that scans every generated `/etc` file.
- **Ctrl-Alt-Del.** Both available kernel states are wrong for td: the
  default hard-resets a mounted read-write Btrfs `/var` with no userspace
  teardown, and the alternative delivers SIGINT to PID 1, which discards it.

td-svc takes ordering, restart policy, log capture, shutdown, and
Ctrl-Alt-Del. PID 1 keeps mounts, KVM permission setup on the desktop
and builder, reaping and respawning td-svc.

## 2. Hard invariants

**I1. One `unsafe`, and it is `kill(2)`.** The crate `#![deny(unsafe_code)]`s
— `deny`, not `forbid`, because `sys.rs` carries a single scoped `#[allow]` on
the `syscall` body and `forbid` cannot be relaxed from the inside. Every OTHER
capability td-svc needs is reachable through safe `std`; where that required a
non-obvious route, §4 records which.

This was `forbid` until the supervisor stopped shelling out to `/bin/kill`.
The exec was not free of risk, it just moved the risk somewhere unguarded: the
ability to stop anything became a runtime dependency on a third-party
multicall being present at an absolute path and reading `-<pgid>` as a group
rather than a flag, and nothing tied the two together, so removing that applet
from the image would have disarmed every `stop`, every `restart` and the whole
ordered teardown with no build-time complaint. It also cost a `fork`+`exec`
per signal during shutdown, and made seven of this crate's stop-path tests
skip on a host without `/bin/kill` — the code most needing coverage, least
often run. One confined syscall is the smaller surface, and `main.rs`'s
confinement tests hold it to one. A SECOND is an UNSAFE.md amendment.

**I2. No `pre_exec`, ever.** td-svc is multithreaded (log drains, waiters).
A `pre_exec` closure runs between `fork` and `exec` in a multithreaded
process, where only async-signal-safe operations are legal — an allocation,
or a lock another thread held at fork time, deadlocks the child. Everything
needed is reachable through `Command`'s own safe setters, which `std`
implements inside its async-signal-safe post-fork path.

**I3. Liveness is read from `/proc`, never inferred from a signal's result.**
A `kill -0` probe answers through one channel for two questions, so "the
target is gone" is indistinguishable from "the signal was refused" — and,
when it was a `kill(1)` exit code, from a spawn failure, an ENOENT, or a
rejected argv as well. A liveness test that reads *any* failure as "gone"
would declare a live service dead and let the teardown unmount underneath it.
`/proc` fails closed: unreadable is an error, not an emptiness. `kill(2)` is
used only to *send* signals. Its one policy — that **ESRCH reads as success**
— follows from the same rule rather than bending it: the target may die
between the `/proc` read that chose it and the signal, so "nothing was there"
is not news about liveness and must not be reported as a failure. Every other
errno is, because a signal that could not be sent means the stop it was part
of never happened.

Two targets are refused outright, before the syscall: `0` and `-1`. `kill(2)`
accepts both and means by them something td-svc never does — `0` is the
caller's own process group, and `-1` is a broadcast to every process this one
may signal, which is *not* "process group 1" however it was arrived at.
Neither is reachable by naming it; both are reachable by ARITHMETIC, because a
containment is signalled as `-pgid` and a pgid that read back as 1 negates
into the broadcast. Nothing downstream would report it, because the signal
succeeds. The refusal lives in `send_signal` rather than in the callers: that
is the one point every signal passes through.

**I4. A service is stopped only when both its leader is reaped and its
containment (§4) is empty.** Neither half suffices. An unreaped
leader is a zombie; a zombie is still a task in its process group and
immune to SIGKILL, so membership alone never empties. Reaping alone says
nothing about descendants, or about a session `setsid()` moved out of the
group.

**I5. The console is never skippable — and never indefinitely delayed.** A
dependency failure does not prevent a `tty=` service from starting, no
`requires=` edge may make it do so, and no dependency that simply never
settles may hold it either. This codebase treats "a machine that is up and
cannot be repaired from its own console" as the worst outcome; a skip
cascade inverts that, and so does an unbounded wait, which reaches the same
place more slowly. Hence four defences, not three: the table refuses
`requires=` on a `tty=` unit, the plan refuses to skip one, the runtime
refuses to skip one, and a console's wait for its dependencies is bounded
(`CONSOLE_PATIENCE`) after which it starts with its ordering ignored. The
first three reason about the GRAPH; only the fourth catches a stall. The
table also refuses `unless-exists=`, `condition-path=` and `activate=`
on a `tty=` unit.

I5 has exactly one limit, and it is **I6**: once a shutdown begins, nothing
starts, a `tty=` unit included. The two invariants want opposite things there
and I6 wins, because the machine a console exists to rescue is being taken
apart — its filesystems are going away, and a console handed to someone at
that moment can only mislead. Everywhere else I5 is absolute.

**I6. Shutdown is a persisted, monotonic transition.** PID 1 respawns
td-svc unconditionally, so a td-svc that dies mid-teardown must not come
back and start services while an orphaned `/etc/shutdown` is unmounting
filesystems.

**I7. Every cgroup td-svc creates carries the controllers its children need,
and the ones that hold processes are leaves.**
PID 1 mounts cgroup2 before it starts td-svc. At the beginning of `run`, before
td-svc spawns a control thread or service, it enables `cpu`, `memory`, and
`pids` at the hierarchy root, creates `/sys/fs/cgroup/td-user-1000`, enables
the same controllers there, and delegates the directory plus `cgroup.procs`,
`cgroup.subtree_control`, and `cgroup.threads` to 1000:1000. The delegated root
itself stays empty: ordinary user processes live in the root-owned `session`
leaf and jailed stage-2 processes live in direct per-instance leaves.
The populated hierarchy root is explicitly exempt from the no-internal-process
rule, which is why PID 1 may stay there. System services no longer do: each
gets its own leaf, described below. The order below it is load-bearing:
delegating before enabling controllers leaves child limit files absent. A
failure is diagnosed and supervision continues so I5 still provides a console;
td-login reports but does not make application-session placement credential
authority, while td-jail independently fails closed when it cannot validate
the delegation.
The 1000:1000 ownership is authority shared by every unconfined process with
that uid, not a same-uid security boundary. Confined applications cannot reach
cgroupfs; other uid-1000 session components are trusted by this design.

Activated application accounts use sibling `td-app-UID` delegations,
sandbox and workspace accounts sibling `td-workload-UID` ones, and the
desktop's Flathub runtime account the sibling `td-runtimes`.
Their provisioner is td-firstboot after durable account validation, with
this root controller setup as a prerequisite. It requires empty domain
subtrees and reads back controller and ownership changes before reporting
enrollment success. The exact pre-session runtime contract lives in
`td-authd/DESIGN.md`. td-svc's console and ordinary-start behavior remains
as above; application admission must require firstboot success and verify
placement after td-login. A reservation alone creates no cgroup.

After enabling the three required controllers at the root, td-svc
requests `io` separately and reads it back. Failure is logged and
leaves the required setup in place on kernels without block cgroups.
td-firstboot enables it below a sandbox delegation when offered, so
the `session` and `builders` leaves have separate I/O accounting.
This sets no device target, weight or rate limit.

System services get leaves of their own, under `/sys/fs/cgroup/system`. That
parent is a sibling of the delegated application root rather than a child of
it — these are the system's services and uid 1000 owns no part of them — and,
unlike the hierarchy root, it is NOT exempt from the no-internal-process rule,
so it carries controllers for its children and never a process.

CPU weights divide available time only among runnable siblings. When
preparing `system` at startup, td-svc also gives it the largest
`cpu-weight` requested by a service above the kernel default of 100.
It writes `cpu.weight` and reads it back. A failure is logged and
leaves service startup enabled. Without such a request it leaves the
parent alone, as on the server, builder, forge and mail images. A table
reload applies leaf controls on the next start as usual. It does not
prepare the parent again.

On the desktop `wayland` (td-compositor and td-authd) requests 1000.
That leaf competes with other services, and `system` at 1000 competes
with the user, application and workload groups at the root. Neither
weight sets a quota. A build can use every idle CPU.

Every service shares the parent's advantage. Give a new CPU-heavy
background service a low `cpu-weight` so it yields to other services.
This only changes competition within `system`. The administrator's
occasional source build runs under `system/td-admin/build`
(`td-update/ADMIN.md`, "Source and build boundary"). The forge worker
uses `cgroup=session` and enters `td-user-1000/session`. The forge
and mail databases run in `system/forge-db` and `system/mta-db` on
their respective server images.

A unit's leaf is named after the unit, so the name has to be a legal directory
in a cgroup. That is why `.` is not in the name character class: a cgroup
directory shares its namespace with the kernel's own interface files, every
one of which is spelled `<controller>.<attribute>`, so a unit named
`memory.max` or `cgroup.procs` would collide with a file the kernel put there
first and silently get no leaf. Refusing the separator refuses that whole
class, `.` and `..` included, and — unlike a blocklist of controller
prefixes — does not rot as the kernel adds controllers. Length is refused for
the same reason, at cgroupfs's own 255-byte limit. Both are refused at parse
time, so `td-svc check` reds the build rather than the boot.

Every control is written on every start, including the ones the unit did not
declare. A leaf outlives the process in it and is reused across a restart, so
writing only the declared limits would leave a bound the table no longer
carries still in force. **An absent limit is unbounded, not defaulted** is a
claim about the kernel's state, not about the table, so the unset controls are
written back to the kernel's own defaults rather than skipped.

Placement is a write to the leaf's `cgroup.procs` in the parent, immediately
after `spawn` returns, and the placed process's own membership is read back
from `/proc/<pid>/cgroup`: a write that succeeds while the membership does not
change is exactly the failure an unverified limit hides. The read is of the
process rather than of the leaf's `cgroup.procs` because it answers the
question directly and is one line whatever the cgroup holds — reading the
roster of a busy service would overrun the control-file bound and turn a
successful placement into a reported failure.

**`spawn` does not return until the child's `execve` has completed**, so the
service program is already running when the parent places it, and nothing
bounds how far it gets first. Two consequences follow, and they are stated
because an earlier version of this document claimed the opposite. The exec
image was charged outside the leaf because the exec happened BEFORE the window
opened, not during it. And a service that forks before it is placed leaves
those descendants in td-svc's cgroup permanently, because the write moves one
pid and not a tree — so the trigger below is a live race, not a theoretical
one. A process that exits before it can be placed is not a failure: nothing was
accounted and nothing is left to bound, and reporting it would put a line in
the log for every fast oneshot. Whether it exited is asked of the PROCESS and
never inferred from the errno of the failed write. td-svc holds the `Child`
until `watch` takes it, so such a service is an unreaped ZOMBIE, not an absent
pid: it still passes the kernel's pid lookup, so the write does not answer
ESRCH for it. Reading that errno would also have called `ENOENT` — which on
that open means the LEAF is missing — a success, and logged nothing.

Closing the window needs the child placed at creation, or placing itself
before it execs. `clone3(CLONE_INTO_CGROUP)` does the first; it is unreachable
from `Command`, so adopting it means hand-rolling fork and exec — stdio,
process group, cwd and all — as async-signal-safe code in a multithreaded
supervisor, which is the hazard I2 exists to abolish, permanently and by hand.
The second is cheaper and does not touch I1 or I2: a td-svc trampoline verb
that writes its own pid into the leaf and then `exec`s the real program, the
way td-login already joins the session leaf before it drops privilege. **The
triggers that would change the answer, recorded so the decision is not
rediscovered: a service that forks descendants before it is placed; or a
measured accounting gap that matters.** Pairs and `stop=leaf` units meet the
first (below), and take the gate rather than a self-placing trampoline:
td-svc still places the leader from outside, and the trampoline only waits
for its grant. Readiness probes are a known part of
that gap — `ready=` runs as a separate child of td-svc and is not placed in
the unit's leaf, so `memory.peak` and `pids.peak` exclude it.

Paired daemons (§4) now meet the first trigger by construction: their
coordinator forks two children. Its stdin therefore carries a one-byte start
grant, withheld until the parent has placed the coordinator, recorded it, and
installed its waiter. EOF without that grant launches neither daemon. Both
inherit the established leaf; the coordinator's own early allocation remains
in the ordinary spawn-to-placement accounting window.

A `stop=leaf` unit (§4) meets the trigger too: its stop must prove that
everything the unit started is in its leaf, and a leader that forked, or a
session that `setsid()`ed, before placement would escape both the group
TERM and the leaf's `cgroup.kill` while the leaf read `populated 0`. So
its leader is launched through the same gate: td-svc spawns its own
`leaf-exec` verb, through `/proc/self/exe` as for the pair coordinator,
with the unit's literal argv, held to a paired argv's bounds (at most 256
arguments and 32 KiB of argument bytes, no NUL; a longer one does not
start), and the grant pipe as its stdin. The trampoline reads exactly the
grant and EOF, refuses without exec'ing on anything else, then `exec`s the
program in place with the null stdin an ungated unit gets and the stdout,
stderr and process group td-svc gave it. Nothing of the instance runs
before it is placed, so a verified placement covers everything the
instance starts. These are the only gated paths; ordinary services retain
the placement contract above.

`agent-workspace-evidence` is such a handoff: its leader is td-login,
which runs the account oracle as the human; the oracle itself asks root
for workspace instances, and declares no workload limits.

A unit whose leader hands its processes to another cgroup declares
`cgroup=session` and gets no leaf. Its limits are refused rather than written
into a leaf its processes have already left — §3's accepted-and-ignored rule,
applied to a promise the kernel would keep against the wrong cgroup. A leader
is handed off when it IS `td-login`, and equally when a shell leader
`exec`s one and is replaced; without the `exec` the shell stays and the unit
keeps its leaf. In the dmabuf test boot, the `dmabuf-evidence` shell
execs the probe, which joins the human's session itself before it
drops root (`td-dmabuf-probe/DESIGN.md`).

There is a third case the model does not carry: a unit whose leader stays but
whose real work moves on. `firefox-evidence`, `firefox-input`, `greeter`,
`software-evidence`, `grant-request`, `grant-evidence`, `sandbox-evidence`,
`firefox-fetch`
(whose leader, root's
`application-cache` operation, waits while td-login runs td-app) and
`workspace-intake` (root's daemon whose launch threads wait while
td-login runs each sandbox's jail as its account, td-authd/DESIGN.md,
"Workspace launch intake") are that
case — their leaders stay in the unit's leaf while the work
they drive runs as td-login children elsewhere — so they are accounted for
what they supervise, not for what they launched, and declare no limits rather
than a misleading one. Modelling it properly means teaching td-svc about jail
semantics, which no increment has done.

A unit that wants a leaf but cannot name one is reported, not folded into the
handoff case: nothing was refused on its behalf, so a limit on it really would
be lost. The name rule above makes it unreachable through the table, which is
why it is stated here rather than trusted.

A cgroup failure never fails an ordinary start. A machine whose cgroupfs is
missing or unwritable would otherwise start nothing at all, the console
included, and a machine that will not boot cannot be repaired from itself: I5 outranks
accounting, exactly as it does for the delegation above. What §3 does demand
is that the loss is never silent, so a unit that ends up outside its leaf says
so by name, and says UNBOUNDED when the table declared a limit that is now not
in force. The one case reported collectively rather than per unit is the
parent's absence, below. The parent's absence is reported once, at startup,
rather than by every unit in turn — except by a unit that declared a limit,
which is that unit's own fact and is said rather than inferred.

A paired unit and a `stop=leaf` unit are the explicit exceptions: failed
placement, or a pid and starttime that could not be recorded, closes the
start gate, so the leader exits without running the unit's program and the
restart policy treats that as any failed run; a unit with no leaf of its own
is not spawned at all and settles as a failed start. Neither can provide a
console (the table refuses `tty=` on both), so this does not weaken I5. Both
require a service leaf even without resource limits; the gate makes their
descendants' placement an enforceable launch contract.

Every operation here is safe filesystem I/O; I1 remains exactly one syscall.

## 3. The table

One file, `/etc/td-svc.conf`, stanza per service. One file rather than
drop-ins: the image is immutable and recipe-generated, so there is no
third-party drop-in to serve, and a single file validates as one unit at
build time the way the inittab already does.

```
[netup]
type=oneshot
exec=/etc/netup
after=rootcheck
timeout=60

[sshd]
type=daemon
exec=/bin/td-sshd -f /run/td-sshd.conf
after=netup,td-firstboot
ready=/bin/td-netd reach 127.0.0.1 22
ready-timeout=30
log=/var/log/svc/sshd.log
console=no

[greeter]
type=daemon
exec=/etc/tty-session
after=netup
tty=ttyS0
restart=always
```

Keys: `type` (`oneshot` | `daemon`), `exec`, `after`, `requires`, `restart`
(`always` | `on-failure` | `never`), `tty`, `log`, `console` (`yes` | `no`),
`timeout`, `ready`, `ready-timeout`, `stop-timeout`, `stop` (`group` |
`leaf`, §4), `cgroup` (`service` | `session`), `memory-max`, `pids-max`,
`cpu-weight`, `pair-exec`, `unless-exists`, `condition-path`, `activate`.

At most one of `unless-exists=` and `condition-path=` may appear in a
stanza, once.

`condition-path` names a required configuration file by canonical
absolute path. Each time a start becomes eligible, after ordering,
strict dependencies and any backoff, td-svc checks that a regular file
exists there. The file and every directory on the path must be owned by
root with no group or other write bits. Links are refused at every step.
An absent, untrusted or inaccessible path leaves the unit `skipped`
without a child, probe, watch or retry. This settles `after=` and fails
`requires=`. An operator's `start` checks the file again. Changes to a
file alone never start or stop a process. The program remains responsible
for validating its own inputs.

`activate=primary` lets the primary account request another run of a
daemon that checks its own enrollment (§8). It requires `cgroup=session`,
`restart=on-failure` and a literal `exec=/bin/td-login exec-primary --
/bin/PROGRAM [ARG…]`. A probe, pair, terminal and `unless-exists=` are
all forbidden. With `condition-path=` every start, an activated one
included, first checks the file. While it is not there, activation is
refused, also before the unit's turn has come.

`unless-exists` names an absolute path. When the unit is first eligible to
start, its ordering satisfied and no strict dependency failed, td-svc asks
once whether the path exists (a dangling symlink counts); if it does, the
unit never runs and settles `Ready`, which satisfies `after=` and
`requires=` alike, and `status` reads it `skipped`. It is not asked again: a
later restart, or an operator's `start`, runs the unit. The decision is the
running supervisor's: a td-svc that PID 1 respawns asks afresh. The shipped
table uses it for a live boot, whose initramfs alone mounts the install
medium at `/run/td-media`: window-evidence and media units name that path,
so the live session opens only the installer (td-install/INSTALLER.md "Live
startup") while boot health, which requires the terminal, still runs.
The terminal, Firefox, mail, news, web and pdf with the workspace switches around
them, and the oracles' install and request-path evidence name
`/run/td-applications-on-demand` instead, which the init creates on every
boot without the autotest token and on every live one, so they run at boot
only on an oracle's (`applications/updates.md#flathub-applications`). An
ordinary desktop opens no terminal; the launcher starts terminals on
request. Skipping the terminal satisfies its boot-health dependency
without a client readiness probe, but only after its strict compositor
dependency succeeds; seat-access evidence also strictly requires the
compositor. Exiting 0 from a gated `exec=` would not do: a
`restart=always` daemon that exits is restarted into the capped hold,
and its strict dependents are skipped. Per **I5** a `tty=` unit may not
declare it.

`pair-exec` names a second literal argv, parsed exactly as `exec`. It requires
`type=daemon`, `cgroup=service`, no `tty`, and a nonempty `ready` probe that
checks the live pair. Both executable names must be absolute. Each argv has
at most 256 arguments and 32 KiB of argument bytes, with no NUL; empty
arguments after the executable remain valid. Duplicate `pair-exec` is
rejected. The two daemons form one service, so ordering, readiness, restart,
logging, limits and stop apply to the pair (§4).
The author chooses the restart policy: omitting `restart` retains the usual
`never` default and requires an operator to start a failed pair again.

`memory-max` takes a byte count with an optional binary `K`, `M` or `G`;
`pids-max` a count; `cpu-weight` 1..=10000, which is a share under contention
and never a ceiling. An absent weight gives the leaf the kernel default
of 100. Section 2 describes how the startup table sets the parent's
weight. An absent memory or process limit gives the leaf `max` so no
service acquires a bound its author never chose. Zero is refused for both counts:
`memory.max=0` kills the service on its first page, and a unit that may hold
no process cannot start, so neither spelling can be what a table meant.
`memory-max` also sets `memory.swap.max` to the same figure, and its absence
resets both to `max`: the desktop's zram pool is charged to no cgroup, so a
bound on memory alone would let a capped service spill past it into swap.

**Nothing is accepted-and-ignored.** A key the supervisor would silently
drop reads in the table as a guarantee it does not make, so each is
rejected instead:

- a key that does not apply to the unit's `type` — `ready=` and `restart=`
  on a `oneshot`, `timeout=` on a `daemon`;
- a key whose value cannot be honoured — a relative `log=` would resolve
  against whatever directory PID 1 left td-svc in, and `console=` takes
  `yes` or `no` and no synonyms, because every spelling admitted is one the
  next reader has to know;
- a PAIR that cannot both be honoured — `tty=` with `log=` (a captured
  stream is a pipe and job control needs a terminal), and `console=yes`
  without `log=` (there is nothing to copy, and a service that inherits
  td-svc's stderr already reaches the console);
- a key whose *value* was refused — which is why one bad key fails its
  whole stanza rather than leaving the unit admitted with that key's
  default. A refused `type=` used to run the unit as the wrong kind.
- a LINE that is not `key=value` at all. Its intent is unknown, so
  admitting the unit without it silently drops that intent: `requires
  firewall` (no `=`) would have started the service with no strict
  dependency, complaint logged and ignored.

Parsing collects diagnostics rather than aborting, exactly as
`parse_inittab` does: a machine that refuses to boot over one bad stanza
cannot be repaired from its own console.

A storage failure is different from a syntax error. Boot, `check` and
`reload` read through EOF and admit the input buffer, unit fields,
argument and dependency lists, units and diagnostics through one
`td-alloc` reservation context. The context permits any number of
attempts in production. There is no fixed byte limit on a table.
A refusal discards the entire parse, even if the input prefix held
complete stanzas or only a diagnostic needed more space.

At boot that leaves an empty table and the warning behaviour in §10.
`check` fails with a fixed diagnostic if reading, parsing or building
the report runs out of storage. A reload reports the storage error
through the control socket (§8) and leaves the current services and
order untouched. Planning follows the same refusal rule in `check` and
`reload`. Runtime channel and path setup can still allocate infallibly.

`td-svc check -f FILE` prints the resolved start order and every complaint,
exiting non-zero on any complaint. The image build runs it, so a bad table
reds the build rather than the boot.

### Ordering

The planner admits graph storage, the declaration indices of ordered
and skipped units, and the complete list of diagnostics through
`td-alloc`. It publishes all three results together. The supervisor
keeps the indices directly. Newly declared services occupy their
declaration slots and any retired services follow them.

At boot the supervisor first reserves service records and the order of
the `tty=` units. If even those reservations fail, it reports the
failure and takes the empty-table path in §10. If graph construction
or a diagnostic then runs out of storage, it discards the plan, logs
a fixed warning and starts only the consoles, in declaration order
with their dependencies ignored (**I5**). Other services start in
the failed state until an operator supplies a usable plan and starts
them. Shutdown still takes priority (**I6**).

A strict dependency that fails settles the dependent as failed too.
An ordinary failure or capped hold skips it permanently until an
explicit start. The exception is a daemon still probing after its
deadline (§3, "Readiness"). A unit blocked solely by such failures,
even through a chain of strict edges, is reconsidered in plan order.
It can start only once its dependencies settle and all its strict
requirements succeed. A stop or a permanent failure takes precedence.
The shipped `bootsuccess` unit never reopens a failed boot decision.
Its failure can already have released `bootfail` or `healthwatch` (§10).

`after=` is **ordering**. A dependent waits for its dependency to reach a
*decision*, not to succeed: a failed dependency is logged and skips nothing
— matching today's `sysinit`, where a failed job is reported and later
jobs run anyway. `requires=` is the opt-in strict form. The shipped
table uses it where a dependency's failure makes the dependent
meaningless rather than merely degraded — the graphical chain (`wayland
requires=seat`, `terminal requires=wayland`, `bootsuccess
requires=terminal`) and the session bus (`busd
requires=seat,td-firstboot`), and on the server `bootsuccess
requires=sshd,hostname` (§10, "Profiles") — and per **I5** it can never
apply to a `tty=` service. An earlier version of this paragraph said no
shipped unit needed it, which the graphical chain already contradicted.

The broker runs through `exec-service-as tdb1000` in its system service
leaf. Firstboot reserves its UID and prepares its protected runtime;
`requires=td-firstboot` withholds the broker when enrollment fails. Its
readiness probe runs as the human UID and checks the live cross-UID
listener.

The portal follows the same distinction. It requires the broker, runs at
UID 991 beneath its root supervisor, and is ordered after root preparation
of its read-only Downloads view, present while Firefox holds the
Downloads grant. Its live evidence client remains human
UID 1000. Portal failure is application evidence failure, outside the
bootsuccess strict chain. The portal child remains in its supervisor's
process group, so normal stop/restart containment covers both without a
new supervision primitive. Firefox uses after=portal rather than a strict
requirement: a restartable portal in backoff must not permanently strand
the application. The portal-evidence unit requires the exact synchronous
Settings reply and its pre-subscribed Background denial; ordinary startup
ordering alone does not establish either result.

Application units require successful firstboot and invoke the root typed
launcher, with `cgroup=session` because the leader moves into its
application's session leaf (`td-app-UID/session`). Like Firefox's,
the mail, news, web and pdf units run at boot only on an oracle's (§3's
`unless-exists=`); an ordinary session starts every application from its
launcher card
(`applications/updates.md#relaunching-a-shipped-application`). No unit
prepares an application's grants: its root launch publishes them
(td-authd/DESIGN.md, "Application filesystem grants"). Mail, news and
web require `mail-fetch`, `news-fetch` and `web-fetch`, respectively,
each td-fetchd running as that application's account on every boot after
firstboot (td-web/DESIGN.md §3), since a skipped unit would satisfy
`requires=` with no socket. Shutdown releases every grant view after
services stop and before releasing the portal view and `/var`.

Application audio uses both edges deliberately. `audio requires=seat`
because its private identity and runtime directory do not exist before seat
setup succeeds. Each daemon start first re-runs td-seatd's bounded playback
node assignment, so a node that appeared after the initial seat oneshot is
owned before td-login drops to the service identity. Its readiness command
runs the daemon's live-socket probe through that same service-only identity.
Firefox has only `after=audio`, as it does for the restartable
broker: if audio is in a temporary failed/backoff phase, a strict dependency
would strand Firefox permanently. Ordering releases a launch attempt, and
td-jail refuses a missing required runtime or endpoint. A launched jail binds
the stable runtime directory rather than one socket inode, so a supervised
restart's replacement endpoint remains visible to libpulse; the declared
authority is never silently omitted or pinned permanently to the stale inode.

Note what `requires=` does NOT change, since the difference is easy to read
backwards: `after=` is already enough to keep a dependent behind its
dependency, because a unit does not start until every dependency has settled.
What `requires=` adds is that a FAILED dependency settles too — so ordering
alone releases the dependent onto a world its dependency never built.

Strictness is not the default because the shipped scripts do not support the
reasoning that would justify it: `/etc/rootcheck` ends in
`if …; then echo MARKER; fi` and exits **0** whether or not its checks
passed — it signals by withholding a marker, not by status — while
`td-firstboot` exits non-zero on a transient failure and `/etc/netup` exits
non-zero under the nettest token when `reach` fails. Strict-by-default would
therefore never engage where it would help, and would strip the console
exactly where it would hurt.

Kahn's algorithm gives the order; what it leaves behind — the residual — is
**not** the cycle. The residual holds cycle members *and* everything
downstream of them, so neither starting it nor reporting all of it as a
cycle is right. Each residual node is therefore asked whether it can reach
itself: those that can are `InCycle`, the rest are `Blocked` and named for
what blocks them. (A full SCC decomposition would answer the same question;
these graphs are a dozen nodes, and self-reachability is a shorter thing to
be sure of.) Cycle members and their dependents are skipped, the rest
started — except a `tty=` unit, which per **I5** is started anyway, last,
with a complaint recording that its ordering was ignored.

### Readiness

`oneshot` is ready when it exits 0. `daemon` is ready when spawn succeeds,
unless it declares `ready=`, which is polled until it exits 0 or the
instance ends. Each probe attempt is a supervised child in its own process
group with its own deadline, **group**-killed on timeout — a probe that
hangs must not hang the supervisor, and killing only the leader would leak a
set of helpers per attempt.

At `ready-timeout` the service reports `failed` and releases ordering.
The same probe thread keeps trying with five seconds between attempts
to limit child creation. A successful late answer is logged, marks the
same instance ready and releases waiting strict dependents. A stopped
or exited instance cannot be promoted by a late answer. A clean exit
without a successful late probe does not establish readiness.

A readiness probe must target the **running instance**. A standalone protocol test is
not valid: it stands up its own in-process server on an ephemeral loopback
port, so it passes while the real listener is dead.

## 4. Process handling

| need | route |
|---|---|
| spawn / wait | `Command::spawn`, `Child::wait`/`try_wait` |
| capture output | `Stdio::piped()` + a drain thread per stream |
| service on a real tty | `Stdio::from(File)` |
| own process group | `CommandExt::process_group(0)` — **not for `tty=`**, see below |
| signal a service | `kill(2)` via `sys::kill`, negative target for a group (§2 I1) |
| liveness / membership | scan `/proc/*/stat` fields 5 (pgrp), 6 (session), 7 (tty_nr), 3 (state) |
| control channel | `std::os::unix::net::UnixListener` |
| Ctrl-Alt-Del | write `/proc/sys/kernel/ctrl-alt-del` and `/proc/sys/kernel/cad_pid` |
| identity across restart | `/proc/<pid>/stat` field 22 (starttime) |

### Paired daemons and private descriptors

The `pair-exec` path is the launch prerequisite for the future private
compositor/authd connection. It does not enable consent or change the shipped
desktop identities. There is no named socket to discover or reconnect to.

The main supervisor starts its own `pair-run` applet through `/proc/self/exe`
as the unit's process
group leader. This coordinator receives two argv vectors in an internal
count-prefixed encoding, never shell text. Its stdin is a startup pipe, not
the console. The main supervisor sends exactly byte `1` and closes the pipe
only after successful cgroup placement, recording the coordinator's pid and
starttime, and installing the waiter. The coordinator requires both the byte
and EOF; holding the pipe open still withholds launch. This internal gate has
no timer: the supervisor owns the writer and drops it on every path. A missing
or malformed grant refuses launch. An unreadable starttime or a failed record
write withholds the grant;
ordinary services retain the existing best-effort record contract.

Before spawning the coordinator, td-svc opens the service leaf's
`cgroup.kill` and `cgroup.events` and requires `populated 0`. The open
controls pin that kernel cgroup until teardown completes. An occupied old
leaf, missing control, or unreadable population refuses a new launch.

After the grant, the coordinator creates `UnixStream::pair` and spawns the
two commands. Each receives exactly its own endpoint as fd 0 through safe
`OwnedFd`/`Stdio` conversion. All other endpoint copies are close-on-exec and
the coordinator drops its copies immediately after each spawn. stdout and
stderr inherit the unit's existing capture or console destinations. Neither
peer starts a new process group here; the coordinator and both peers belong
to the same supervised containment. A command that changes credentials uses
td-login's existing literal-argv service path. Each peer owns fd 0 and must
prevent its own later child processes from inheriting the private channel.

Either peer exiting, including with status zero, ends the pair and returns
failure so `restart=on-failure` creates a fresh connection. A failed second
spawn also kills and reaps the first. The coordinator retains each `Child`
and polls `try_wait` every 250 ms, preserving the safe `Child::kill` identity
check rather than moving ownership to a waiter and later signalling a
possibly reused numeric pid. It kills both direct children before waiting
for either during cleanup. This is immediate failure teardown; a normal
operator stop instead signals the existing group with TERM and retains the
unit's grace deadline for survivors after the coordinator exits.

On an unexpected coordinator exit, td-svc writes `1` to the pinned
`cgroup.kill` control, which kills the whole subtree including grandchildren
and concurrent forks. A requested stop uses that control at its KILL
deadline. Both paths retain the pair in `stopping` until the pinned
`cgroup.events` reports `populated 0`; malformed, missing, oversized or
unreadable state is not emptiness. Automatic backoff and restart policy are
saved across cleanup, including the capped `Held` phase. No phase is eligible
while `stopping` remains set. Every unexpected paired exit counts as failure,
even after a long lifetime, following the ordinary failure-backoff policy;
explicit operator restart resets the count. An operator can change retry intent,
but cannot start the next generation before the old cgroup empties. A
restart never reuses the old socket. This uses the cgroup v2 kernel contract
documented in `Documentation/admin-guide/cgroup-v2.rst`, not numeric process
group identity after its leader has been reaped.

**`stop=leaf`.** The unit key `stop` takes `group` (the default: the
containment below, "Stopping") or `leaf`. `leaf` is valid only with
`cgroup=service` and without `tty=`; a `pair-exec` unit already stops this
way and may not declare `stop` at all. Its leader starts behind the start
gate (§2 I7), so every process of an instance starts in the leaf. A
requested stop or restart TERMs the group as usual, opens the leaf's
`cgroup.kill`, `cgroup.events` and `cgroup.procs` with the pair's reader
(at the stop, without the launch's `populated 0` precondition, since a
leaf whose leader restarted in place is not empty), and TERMs every pid
`cgroup.procs` lists, bounded at 64 KiB of it, other than the leader and
the rest of its process group, which the group's TERM reached, so sessions
that left the group, such as td-sshd's sessions that start their own
sessions, get the grace too. That TERM is best effort, with one log line
for what it missed: an entry that is not a pid is skipped, a member that
exits between the read and its signal may have its pid reused, and td-svc
itself and broadcast targets are refused. At the KILL deadline, which the
leader's exit does not move, it writes `cgroup.kill`, and it stays
`stopping` until `cgroup.events` reports `populated 0`; a restart starts
the next leader only then. A unit whose leader is not running but whose
leaf may still hold processes has no group to TERM: its stop TERMs the
leaf's members and writes `cgroup.kill` at the KILL deadline. Shutdown and
a reload that retires the unit stop it the same way (§8). An unexpected
exit of the leader is not a stop: the leaf keeps its other processes, and
the restart policy starts a new leader in the same leaf without waiting
for it to empty, so live sessions survive a listener crash exactly as they
do under `group`.

What cannot be read is not emptiness, in two kinds. An unreadable,
malformed or missing `cgroup.events` keeps the unit `stopping`, and a
later read that shows `populated 0` finishes the stop; controls that could
not be opened at the stop are opened again at each sweep, and TERM the
members they list once they open. But a leaf no read can prove empty keeps
the unit `stopping` until td-svc is replaced, by a reboot or by PID 1
respawning it: one in which some instance ran ungated since the leaf was
last proven empty (one started before a reload declared `stop=leaf`, which
may have forked before it was placed). Its stop still opens the leaf the
instance was meant for, TERMs the leaf's members and writes `cgroup.kill`
at the KILL deadline beside the group's KILL, but never finishes.
Reloading a unit stuck in either kind back to `stop=group` does not end
its stop. `status` appends ` leaf=unproven` to its line while either kind
holds, and a revocation waiting on the unit fails closed. Shutdown stays
bounded: at the shutdown deadline it proceeds past such a unit as it does
for any other. A oneshot's `timeout=` still stops its group alone. The
shipped `sshd` unit sets `stop=leaf` so an explicit service stop or
restart terminates its SSH sessions.

Paired commands and their descendants must remain in their service leaf.
They must not use the uid-1000 login/session handoff that moves work out of
it. Unprivileged peers cannot move out of this root-owned cgroup; a root
peer deliberately changing containment is outside this launch contract.
Uninterruptible tasks can hold cleanup indefinitely, and a supervisor that
lost its crash record may find an occupied leaf it cannot adopt. These are
refusals to start a duplicate, not fallback to a fresh pair.

This establishes descriptor delivery and a shared lifecycle, not an
authenticated human channel. `SO_PEERCRED` on this socketpair identifies its
creator, not the eventual process holding the opposite endpoint. Peer pidfd
pinning, separate compositor and application identities, exclusive device
ownership, trusted-input routing and capture exclusion remain prerequisites
for consent. No consumer may infer them from `pair-exec` alone.

Host integration tests and the target producer recipe run the actual
`pair-run` applet with pure-std fixture peers. They prove bidirectional fd-0
exchange, the absence of an inherited opposite endpoint, launch refusal
before the start grant, malformed grant refusal, peer-exit teardown and
second-spawn failure. No fixture or test executable enters the output.
Unit tests also drive the real command producer and start-grant writer, and
the supervisor's retry/grace/stop state transitions against file fixtures
for cgroup control values. Those fixtures verify decision-making and fd
pinning; they do not emulate the kernel's process-killing implementation.

`tests/pair_vm.rs` is a standalone static binary with a host runner and minimal
VM init fixture, rather than a cargo harness test. In the guest it mounts
proc/sysfs/cgroup2, runs the actual
supervisor on a paired unit, and makes one peer fork a grandchild that
deliberately retains fd 0. The other peer exits; the next generation must
observe that grandchild dead before reporting `TD-PAIR-VM: PASS`. The
fixture requires a VM marker in its initramfs and needs no network or
attached disk. The `vm-fixture-runners` recipe builds it static with td's
target toolchain as `bin/pair-vm` (`td-recipe-eval build-run
vm-fixture-runners` prints its output); run:

```text
pair-vm --run-vm /absolute/td-vmm /absolute/bzImage /absolute/td-svc /absolute/td-init /absolute/new-serial.log [pair|leaf]
```

`leaf` runs the `stop=leaf` scenario instead: the first leader, before
anything else, starts a child through td-init's `cttyhack`, which always
calls `setsid(2)` for a caller with no controlling terminal, so the child
leaves the leader's group and session (the archive has no `/dev/ttyS0`
for its console claim, so stdio stays untouched). The leader then requires
that it and the child are both in the leaf (the start gate), and crashes. The leader restarted in place
must find that child alive in the same leaf and asks for a `restart`; the
next leader must find it gone.

The runner boots the guest directly with the td-vmm binary named by its
first path (td-vmm/DESIGN.md, "Direct boot"): one KVM vCPU and 512 MiB,
so the host must give td-vmm `/dev/kvm`. It creates and removes its own
initramfs, attaches no disks or network, and enforces a 120-second /
2-MiB serial-output bound. It refuses to overwrite a prior log and
always kills and waits for its own td-vmm child. The guest marker is
created only in the archive; ordinary invocation on the host still
refuses. Record in the commit how td-vmm was built, the realized
outputs that supplied the kernel, td-svc, td-init and the runner
(vm-fixture-runners), and the red/green verdict. This bounded VM run
remains a separate check from the producer's transport tests.

### Process groups, and why `tty=` is exempt

`setsid(2)` returns EPERM iff the caller is already a **process-group**
leader. That has two causes which are not equivalent:

- already a *session* leader — harmless, the caller is what it wanted to be;
- a process-group leader that is **not** a session leader — fatal and
  permanent, because `TIOCSCTTY` requires session leadership.

`process_group(0)` produces the second. So grouping every service uniformly
and having the terminal program treat `setsid` EPERM as success — which
looks like a tidy unification, and which `cttyhack`'s comment appears to
license — yields a console with **no controlling terminal on every boot**.
`cttyhack` only ever meets the harmless branch because PID 1 groups nothing.

Nothing is lost by not imposing a group on a `tty=` service: `setsid()`
itself creates a new process group with `pgid == pid`, which td-svc already
knows from `Child::id()`. td-svc **observes** that group rather than
imposing one. Services that will *not* `setsid` still need a group imposed —
without one they share td-svc's, and a group-wide signal would hit td-svc
itself.

### Stopping

A process group is not a containment boundary. `getty` calls `setsid()`,
creating a new session *and* group, so the login tree leaves whatever group
td-svc assigned; a login shell then creates further groups within that
session for job control, and POSIX offers no kill-by-session primitive.
Killing the wrapper does not help via terminal hangup either — hangup fires
when the *session leader* dies, and after `setsid()` that is `getty`, not
the wrapper td-svc holds.

So stopping is **session-aware and enumeration-based**: scan `/proc/*/stat`,
collect every pid in the service's containment, signal that set. The
`killall5` shape, entirely in safe `std`.

A service's containment is one thing or the other, never the **union** of
both. A unit td-svc grouped is still in td-svc's *session*, so a
group-or-session match would select every other service and the supervisor's
own parent — a stop request for one unit tearing down the machine. So:

- no `tty=` — the imposed process group, `pgid == pid` by construction;
- `tty=` — **the leader together with the device the unit named**
  (`Console { leader, tty }`); or, if that device cannot be resolved, the
  session it leads, else the group it leads, else the pid alone.

**The terminal is what solved the shipped greeter, and the obvious answers
did not.** `/etc/tty-session` is a `#!/bin/sh` wrapper that runs `getty`;
the *shell* never `setsid`s or `setpgid`s — `getty` does, one level down,
and unconditionally (`td-init/src/getty.rs`; busybox's `loginutils/getty.c`
did the same, and this reasoning predates the applet moving to td-init). So the direct child td-svc holds leads neither a
session nor a group, and `login` and the user's shell are in a session
td-svc never created and cannot name from the pid it spawned. Every
containment keyed on that pid — `Process`, `Group`, `Session` alike —
stops at the wrapper, TERMs one shell, and satisfies **I4**'s "containment
empty" vacuously while the login tree runs on.

Running the wrapper through `cttyhack` was the recorded plan and is the
trap: it makes the wrapper a session leader, and getty leaves that session
a moment later, so it buys a `Session` holding exactly the one process
`Process` already held — at the cost of moving `setsid`/`TIOCSCTTY` onto
the one boot path whose only verification is the daily oracle.

What getty does not escape is the terminal. `setsid()` drops the
controlling terminal, and getty immediately re-acquires the SAME one, so
getty and everything it goes on to exec carry that device in
`/proc/<pid>/stat` field 7. td-init's getty claims it with `TIOCSCTTY(0)`
where busybox used `(1)` — it does not steal from a live session — which
changes nothing here: td-svc opened the device `O_NOCTTY`, and the kernel
clears the association when a session leader exits, so the terminal a
restarting greeter claims is free. What the non-stealing form buys is that
a terminal somebody else genuinely holds produces a refusal the supervisor
restarts, rather than a session yanked out from under its owner.

**But the leader does not, and that is the trap.** td-svc opens the tty
`O_NOCTTY` — deliberately, so the supervisor can never acquire a console
by side effect — so the direct child inherits no controlling terminal and
its own field 7 stays 0 for its whole life. Reading the device off the
CHILD therefore yields 0, which matches nothing: a first draft did exactly
that and the containment was inert, while its test fabricated a wrapper
that already held the terminal and so passed. Verified against a real pty:
the leader's field 7 is 0, and a `setsid`-ing grandchild holds the device.

So the device is read from the descriptor `attach_tty` ACTUALLY opened, at
spawn, and recorded on the service (the same 32-bit `new_encode_dev`
packing field 7 uses). Not the unit's `tty=` re-resolved later: that path
falls back to `/dev/console` when the configured terminal cannot be
opened, so the name and the device diverge exactly when something is
already wrong, and a containment built from the name would then signal a
terminal held by somebody else. A unit whose spawn recorded NO device got
no terminal at all, and is contained by its pid alone rather than by a
device it does not hold. The containment carries the leader alongside it.
Both halves are
needed: the terminal alone misses the one process td-svc waits on, and the
leader alone misses everything getty exec'd. It is also the one variant
with two members, and the "never a union" rule still holds where it was
aimed — that rule forbids group-OR-session because either half would name
the supervisor, and neither half here can.

Device `0` is never matched: it would select every daemon on the machine.
`tty_device` will not build one, the scan will not match one, and because
td-svc's own field 7 IS 0 the ordinary `contains_self` check catches it for
the right reason rather than as a special case.

### When a stop is finished

**I4 is two conditions and the leader's exit is only one of them.** For the
greeter it is the misleading one: the leader is a shell whose `getty` child
holds the console, so it exits on TERM while the login tree runs on. A
draft that marked the unit `Stopped` there cancelled the pending KILL and
reported a stopped service with a live console.

The containment a stop was issued against is therefore RECORDED, because
once the leader is reaped its pid is gone and nothing could otherwise be
asked. On the leader's exit that scope is re-scanned: empty means stopped;
anything remaining keeps the unit stopping with its KILL still armed. A
pair and a `stop=leaf` stop read their leaf's `cgroup.events` instead,
and with its controls open keep the KILL deadline the stop began with
(§4). An
unreadable scan is not an empty one (**I3**) — `proven_empty` is the only
reading that fails closed, and a ZOMBIE is not a member: it has already
exited and holds nothing, but it keeps its pgrp and session, so counting
one would make a stop wait on whoever gets round to reaping it.

That re-scan cannot be driven by events alone. Survivors are not td-svc's
children, so nothing wakes the loop when the last of them goes, and a unit
whose containment outlived its leader would sit `stopping` for good — the
KILL fires once and no later look ever confirms it worked. So a stop that
finds its containment occupied schedules a **sweep**, and keeps scheduling
one until the scope is empty. That timer is the only path from `stopping`
to `Stopped` for anything that outlives its leader.

Two things follow from the leader's pid stopping being ours the moment it
is reaped. First, everything keyed on it must be dropped before the scope
is used again: a `Process` scope names only the leader and is therefore
provably empty, and `Console`'s leader half goes the same way, leaving the
terminal. A group or session id STAYS — Linux keeps a pid number reserved
while it is still in use as a pgid or sid, so it cannot name a different
group while that group still has a member. Second, the KILL addresses the
RECORDED scope rather than a freshly derived one. Deriving needs a live
pid, so a re-derived target is `None` exactly when the leader is gone —
which is the case the KILL exists for — and it can also be the wrong SET,
narrowing a `tty=` unit whose device stopped resolving to the wrapper the
TERM did not go to alone.

A stop in flight is neither running nor stopped, and the phase deliberately
does not move until it COMPLETES. That is right for **I4** and wrong for
everyone reading it, so both readers consult the flag instead: `status`
reports `stopping`, and `requires=` treats the unit as absent — a strict
dependent must not start against a service that is being torn down.

The initial TERM carries the same `(pid, starttime)` identity check as the
delayed KILL, and for a sharper reason. A waiter may already have reaped
the child while its `Exited` event sits in the channel, and the kernel can
have handed the pid on; a `tty=` unit would then derive a containment from
a STRANGER and signal everything on its terminal. It fails closed and
signals nothing, which costs a stop that must be retried.

The pre-`setsid` case is the sharp one. A `tty=` child is deliberately not
grouped, so until it calls `setsid()` it inherits td-svc's process group
*and* session — and both of those name the **supervisor**. An earlier draft
fell back to "the group it is in", so a `tty=` oneshot that hit its
`timeout=` before reaching `setsid` would have sent `kill -TERM -<td-svc's
own pgid>`: td-svc, every service in its group, and the machine with it.
Every containment must be one td-svc is *not* in, and the send path
re-checks that before signalling — the two being out of step once costs the
machine, which is worth a redundant comparison.

The `/proc` read happens at **query** time, not at spawn. A read taken as
`spawn` returns almost always precedes the child's `exec`, let alone its
`setsid`, and would record td-svc's own ids. That is about the child's
pgrp and session; the TERMINAL is the opposite case and is recorded at
spawn, because it is read from td-svc's own open descriptor rather than
from the child, and because what the child got is not recoverable later.

Sequence per service, in reverse topological order: `TERM` the set, sweep
until **I4** is satisfied or `stop-timeout` elapses, `KILL` the set (for a
pair or a `stop=leaf` unit, its leaf's `cgroup.kill`), sweep again. Then
close log handles, then `/etc/shutdown`, then the power applet. ("Sweep"
is the scheduled re-scan above, not a busy poll: the loop keeps serving
events between them.)

The `timeout=` path already uses the first half of that sequence, and must
use both: a `TERM` alone leaks a process that ignores it, and its waiter
thread with it. So a unit that overruns `timeout=` is TERMed, keeps its pid
(the only remaining handle on something that has not died), and is KILLed
`stop-timeout` later. Its dependents are released at the TERM, not the
KILL — the decision is already made.

That delay is exactly why field 22 is read. `stop-timeout` separates the
TERM from the KILL, and in that window the child can die, be reaped by its
waiter, and have its pid handed to something new — which the KILL would
then hit. A pid does not identify a process; a pid plus its start time
does. With no recorded identity nothing is signalled at all: failing
closed there leaks at most one process, and failing open kills an
unrelated one.

The scan behind all of this reports what it read AND what it could not,
because signalling and liveness want opposite things from a failure.
Signalling is best effort: one unreadable stranger must not stop td-svc
TERMing the processes it did find. Liveness is **I4**, and must fail
closed: a scan that dropped what it could not read would report the
containment empty while a service was still running.

The scan walks the directory once. Liveness retains a count and an
incomplete flag. Signalling reports unreadable entries as it goes and
collects matching PIDs in checked storage. It signals them in numeric
order only after the directory walk completes. A directory error or
refused reservation discards all targets and leaves escalation eligible
for retry. Stable Rust supplies one owned directory entry name at a time.

### `/proc/<pid>/stat` parsing

Numeric paths and stat records use fixed scratch buffers. A stat must
reach EOF before filling 2048 bytes, including for pinned parent reads.
A truncated record cannot prove identity or absence.

`comm` is parenthesised and may contain spaces *and* `)`. Fields are found
by splitting after the **last** `)`. One parser serves three callers —
starttime (22) for identity, pgrp (5) and session (6) for stopping — and is
tested against a hostile `comm`.

"That process is gone" arrives two ways and both must be read as gone:
`ENOENT` when the `open` loses the race, and **`ESRCH` when the read does** —
`stat` is a seq_file, so a process that exits between the two fails at the
read. Rust maps errno 3 to no named `ErrorKind`, so a `NotFound`-only test
misses it and the scan errors out exactly during a teardown, when processes
exit fastest. Everything else (`EACCES`, `EIO`, an unmounted `/proc`) stays
an error: per **I3** an unreadable `/proc` is a fault, never an emptiness.

## 5. The event loop

No signals, no `pidfd` (unstable on the pinned rustc), no `wait4(-1)` (that
is PID 1's). So: **a thread per blocking wait, reporting to a single-owner
main loop over an mpsc channel.**

- One waiter per running service, blocking in `Child::wait`; on return it
  sends the exit — or, distinctly, the wait *error* — and stops. This reaps
  promptly, which **I4** depends on, without polling.
- One probe thread per daemon that declares `ready=`, for as long as it is
  probing.
- Two drain threads per running captured service. Its log writer waits
  on a condition variable across restarts (§7).
- One control thread in `UnixListener::accept`, one more for status
  if an observer group exists and one more for activation if the table
  declares a primary activation unit (§8).

The event channel reserves three entries per initial unit (one exit,
one probe timeout and one later readiness notification) plus one
sentinel and three control endpoints, up to 1024 entries. This bounds
the standard library's infallible startup allocation. It is the next
power of two that accommodates a fourfold expansion of the desktop
roster in `system-x86-64.rs`. It fits the full burst for 340 units.
Smaller tables pay only for their own burst.

Larger tables still load in full. Their workers can wait for the loop
to make room after releasing the resource they waited for, just as
overlapping generations or a larger table after reload can. Control
threads use a nonblocking send and return a retryable error when the
queue is full. No exit or probe event is discarded to admit a control
request.

The main loop is the sole owner of all supervision state, so there is no
state mutex and nothing to hold across a blocking call: threads block, then
send. It blocks in `recv_timeout` with the timeout set to the nearest
pending deadline — a retry, a `timeout=`, a KILL, a console's patience —
so there is no timer thread. Two floors bound that: a `TICK` minimum, so a
deadline a microsecond away cannot spin the loop, and a one-second ceiling
when nothing is pending at all. Both are arbitrary; neither is a poll
interval that decides how promptly anything happens, because every real
wake-up comes from the channel or from a computed deadline.

Every event carries the **generation** of the instance it describes, bumped
on each spawn; an event whose generation is stale is dropped. Without it a
probe launched for an instance that has since died marks its *replacement*
ready — the failure is silent and looks exactly like success.

## 6. Restart policy

`td-svc-model` owns the runtime phase, start eligibility, ordering and
strict dependency decisions, console patience, failure counts, delays and the
reporting threshold. It returns the phase and retry or activation schedule
for each spawn failure and ordinary exit. It distinguishes explicit starts
from activation requests that coalesce or preserve a pending retry. The
supervisor samples uptime, schedules retries and writes the diagnostics.

```
delay = min(BASE * 2^(consecutive_failures - 1), CAP)
BASE = 100ms   CAP = 5min   MIN_UPTIME = 1s
```

The counter resets on a run that lasted `MIN_UPTIME` **and** ended cleanly:
both, not either. Resetting on any run longer than `MIN_UPTIME` lets a
daemon that crashes just *above* it restart at the base delay forever: ~50
restarts a minute, escalating never and, because the log gate fires only on
an escalation, saying nothing. Resetting on any clean exit has the mirror
problem for a daemon that exits 0 immediately.

A run as long as `CAP` forgives every failure before it, however it ends:
its own crash counts as the first, restarts at `BASE` and is logged. Such
restarts are no more frequent than the capped hold's, and a daemon that
crashes now and then through weeks of uptime never earns that hold.

No jitter: jitter spreads a herd of clients across a shared server, and
local supervision has no herd. Log the first failure and the transition into
the capped hold, then hold silently — a job that can never start must not
scroll a serial console until the diagnostics are gone.

`restart=on-failure` does not restart on exit 0. `restart=never` is not a
oneshot: its dependents are released when it *spawns*, not when it exits.

A unit that could not be **spawned at all** — a missing binary, a bad
interpreter — settles as failed immediately rather than sitting at "not yet
started" behind a retry. Downstream, a binary that does not exist and a
binary that runs and exits non-zero are the same news, and they used to
differ by the ~7 minutes it takes backoff to reach the hold — during which
every dependent waited, the console among them. A oneshot or a
`restart=never` daemon says so once and stops; nothing would retry it.

The **spawn** diagnostics ride this same gate — the terminal a `tty=` unit
could not open, the console its stderr could not reach. That is what stops a
greeter with a missing terminal from scrolling the console at the restart
rate with the one message that would have explained it, and it was a real
bug, not a hypothetical. But the cost is worth naming, because it differs
from the restart message's: the restart message really is the same sentence
every time, while these describe the *environment*, which can change between
attempts. A unit already deep in a crash loop for an unrelated reason whose
terminal then disappears will not say so until the escalation attempt. The
gate is keyed on the failure count alone, so it suppresses the first
occurrence of a *new* diagnostic, not only repeats of an old one.

## 7. Log capture

**Supervisor diagnostics.** `td-svc run` appends its own diagnostics to
`/var/log/svc/td-svc.log`, with Unix time in seconds to millisecond
precision and the supervisor PID. Each start leaves a marker. The root
control worker records power requests and replies and can record a
timeout even if the main loop stalls. The main loop records the shutdown
marker attempt, each service stop and the handoff to log close. Observer
requests stay quiet.

The file follows the rotation and observer permissions below. Its live
name and rotated names are reserved against unit `log=` entries. A
`log=` path containing a `..` component is refused to prevent aliases.
File and stderr use independent bounded queues so a stuck console cannot stall
the main loop or the persistent copy. Only the file writer waits for
`sync_data` after each supervisor line, to preserve evidence across a
forced reset. A reset can still lose queued records. File errors go only
to the console. The file joins the common shutdown close deadline before
`/etc/shutdown`. Later diagnostics can reach stderr alone and the
supervisor never waits for the console queue to drain. An exec can
discard the last console lines. If one writer fails to start the other
continues alone, so a missing console writer costs file error reports.
If neither starts, ordinary diagnostics retain synchronous stderr.

Drain threads must never block the service, which rules out writing straight
through a shared writer — a stalled write backs up into the pipe and blocks
the service before any error surfaces. A service that stops making progress
because its LOG is slow is a worse failure than losing the log. Drains feed a
bounded per-service queue emptied by one writer thread. A full queue
or a refused reservation **drops and counts** the affected line. A
`... N lines dropped` marker is written where the gap actually is.
`td-svc-model/src/logs.rs` limits the queue to 1024 lines and 1 MiB
after UTF-8 conversion. It also selects line boundaries and when to
rotate. The writer owns the files and queue.

Each capture shares a td-alloc budget across two batches. Each holds
UTF-8 text and an index of line ends with the count dropped before each
line. If the index cannot grow, the text rolls back to the previous end.
The writer swaps in its empty batch under the lock, then writes outside
the lock, including any trailing drop count. The budget allows both
batches and a replacement during growth, with room for doubled text
capacity and 1024 index entries each. Only actual reservations are
charged. The drop marker uses stack storage.

**One writer per SERVICE, not per instance.** A restarting daemon would
otherwise acquire a second writer with its own handle on the same path, and
two writers rotating one file race — both rename, and one then reopens a file
the other has already moved. The queue and its writer are created on first
spawn and reused; each new instance's drains push into the queue already
there. Drains ARE per instance and end at EOF.

An idle writer waits on its queue's condition variable without a timer.
Enqueue, a drop on an empty queue and stop update the predicate under
the queue mutex and notify the writer. A stop before a wait stays visible.
The supervisor retains its separate deadline for closing files.

Rotation is by size, `MAX_BYTES` (256 KiB) × `GENERATIONS` (4), a ceiling of
1.25 MiB per service. `/var` is a persistent Btrfs volume and an unbounded log
is a way to fill it — at which point every service that writes anywhere stops
working, which is a far bigger outage than a truncated log. The live file is
closed BEFORE the renames: writing through a handle whose name has moved
appends to the rotated generation, so the live file would stay empty and the
cap would never bind again. A single line larger than the whole budget is
written anyway rather than rotating forever trying to make room for it. The
file is opened before the size is consulted, because the size of a PERSISTED
log is only known once it has been stat'd: a supervisor restarting onto an
already-full file would otherwise append one line to it before the first
rotation, and if that were the only line it wrote the file would stay over the
ceiling for the life of the boot.

**Neither the reader nor the mode is left to the producer.** `read_line` is
unusable on both counts: it fails on output that is not UTF-8, so a service
printing a binary blob would end its own capture, and it has no length bound,
so a service printing without newlines would allocate until the machine died.
Invalid bytes are replaced. A read without a newline ends a line if the
accumulated bytes reach or exceed 8 KiB. A read with a newline ends it at
that newline even if the line crosses the threshold. Each drain uses
fixed stack buffers for one 8 KiB read, the line spanning that read and
its prefix (16 KiB), and lossy UTF-8 conversion (48 KiB if every byte
needs replacement). The file is opened
0600 and a directory `log=` names is created 0700, for the reason the
control socket and the eviction record already state: td-svc inherits PID 1's
umask, which PID 1 never sets, so `create_dir_all`'s `0777 & ~umask` would
leave anyone able to replace the file td-svc then appends to. The one
exception is a log directly in `/var/log/svc` on an image with an observer
group (§8, "Observation"): it is 0640 and its directory 0750, both of that
group, readable and never writable by it.

**No writer means no pipe.** The pipes are wired only once the capture exists,
which is why the capture is created BEFORE the spawn rather than after it. A
pipe td-svc holds and never reads is the worst outcome this feature has
available: the service blocks in `write(2)` the moment it fills the buffer,
which is precisely the wedge the bounded queue exists to prevent. Without a
writer the unit inherits td-svc's own stdio, exactly as it did before capture
existed — degraded, but running. (A DRAIN that cannot start is past that
point: the pipe is already wired, so its stream is dropped and the service
gets EPIPE. That is the better of the two failures still available.)

**A reload retires a capture it no longer owns.** Two cases, both of which
would otherwise leave a writer waiting forever on a queue nothing can reach —
still holding the `/var` descriptor and no longer reachable from the
service list for `close_logs` to stop. A service dropped by a reload is
the last holder of its handle. If `log=` or `console=` changes, keeping
the writer would send output to the old destination. Reload retires
the old writer and the next start opens the new one. Retiring does not wait for the
writer: the main loop is answering a control request, and a wedged filesystem
must not hold the supervisor there.

**Two units may not share one `log=`.** The same race this module refuses for
restarts, reached across units instead — two sinks, two writer threads, two
size counters, two rotators on one file. It needs the whole table to see, so it
is refused where duplicate unit names already are.

**The queue is bounded in BYTES as well as lines.** A line count is not a
memory bound: a drained line can be `MAX_LINE` plus whatever the reader had
buffered, and a lossy conversion of non-UTF-8 input trebles it, so 1024 lines
is tens of megabytes per service in the worst case — reachable by any service
printing binary faster than a slow `/var` drains. `CAPACITY_BYTES` (1 MiB) is
what makes the claim above true.

**The log path is opened `O_NOFOLLOW`.** The modes protect only what td-svc
CREATES, so a `log=` naming a file inside a pre-existing writable directory is
otherwise a way to have root-owned service output appended to a file of
somebody else's choosing. Refusing to follow the link is cheaper than reasoning
about which directories are safe.

**A sink that cannot write says so once.** Latched, not rate-limited: a
read-only or full `/var` fails on every line, and a complaint per line would
scroll the console with the message that explains it. Once is what the reader
needs, and the log's own absence is the rest of the evidence.

`console=yes` copies each line to `/dev/console`, prefixed with the service
name so a console carrying several services can be read. If the copy
buffer cannot grow, a fixed notice goes to the console and the original
line still goes to the file. Each copy is ONE
`write_all` of one buffer: `writeln!` issues a write per format fragment, and
two copying services would interleave mid-line, defeating the prefix that makes
a shared console readable. The shipped sshd sets it — capture alone would take
its failures out of the serial output the boot oracle prints when sshd is why
the boot failed. It is refused without
`log=`: there is nothing to copy, and a service that inherits td-svc's stderr
already reaches the console.

Two ordering rules:

- **Close every `/var` log handle before `/etc/shutdown` runs.** `umount
  /var` fails EBUSY against an open file, `/etc/shutdown` withholds its
  marker on a failed unmount, and the boot oracle greps for that marker — so
  a stray handle presents as a mount bug. `close_logs` asks every writer to
  finish and waits `LOG_CLOSE_GRACE` (3s) for all of them together, then
  proceeds regardless and names what would not let go. Each pass borrows
  the writers directly and reports overdue writers one at a time.
  Neither stopping them nor waiting requires storage for another list.
  A writer wedged in `write(2)` on a stalled filesystem still holds
  its fd after the deadline abandons it, and blocking the shutdown on it
  would trade a lost log for a machine that never powers off. The marker
  tripwire is what catches that case, and the named service is what saves
  the next reader from diagnosing it as a mount bug.
- **A drain thread is never joined at all.** The original rule said "not
  without a deadline"; building it showed there is nothing to wait for. A
  descendant that inherited the pipe write end holds it open after the
  leader exits, so the drain is blocked in `read(2)` on a process td-svc
  does not supervise and cannot signal. It is left running and the writer is
  stopped instead — the writer is the one that holds the `/var` fd, which is
  the only part of this the unmount cares about.

`tty=` and `log=` are mutually exclusive: a pipe would break job control. A
`tty=` service's stderr points at `/dev/console` so its own startup failures
are not swallowed — and if its own terminal cannot be opened at all, that is
where its stdin and stdout go too. **I5** is why it falls back rather than
refusing to start: a console that is missing a device must still be
attempted. The fallback also has to exist because `build` sets stdin to
`null`, so leaving a failed open alone gave a greeter a shell that read
immediate EOF, exited, and turned a missing device into a restart spin.

## 8. Control socket and shutdown

`/run/td-svc/control`, a `UnixListener` inside a `0700` directory created
*before* bind. Newline-delimited commands: `status [NAME]`, `start|stop|restart
NAME`, `activate NAME`, `reload`, and `reboot|poweroff|halt`. `status` answers one line per
unit, `NAME STATE pid=PID failures=N`, with ` leaf=unproven` appended only
while a `stop=leaf` stop cannot prove its leaf empty (§4); the prefix never
changes shape.

The directory carries the protection, not the socket: a path that cannot be
traversed cannot be connected to whatever the socket's own bits say. It is
created AT `0700` by `mkdir(2)` rather than created and then narrowed —
`create_dir_all` uses `0777 & ~umask`, and td-svc inherits PID 1's umask,
which PID 1 never sets, so a create-then-narrow leaves a window in which
anything can open a descriptor and keep traversal rights forever after.
umask can only remove bits from the mode `mkdir` is given, so `0700` is a
ceiling as well as a floor. A directory that already exists was not created
here, so it is adopted only if this process owns it; narrowing does not
revoke a descriptor somebody already holds.

A socket left by a supervisor that DIED is unlinked — PID 1 respawns
td-svc, so finding one is the ordinary case after a crash, and `bind` fails
with `EADDRINUSE` on an existing path whether or not anyone is listening.
But unlinking unconditionally is worse than refusing: `0700` keeps out
other USERS, not a second root td-svc, so a second instance would make the
first unreachable while both went on supervising and every later `stop`
addressed the wrong one. Connecting is the test, because it is the same
question a client asks — refused means a corpse, accepted means an owner.

One thread serves connections one at a time; a request crosses to the main
loop as a message and the reply crosses back the same way, so nothing
outside the loop touches a `Service` and there is still no lock (§5).
Serving serially is what makes the bounds load-bearing rather than tidy.
The READ is bounded in time and length, so a client that connects and never
finishes a request cannot hold the thread or grow a buffer inside PID 1's
only supervisor. The WRITE is bounded for the same reason at the other end
of the exchange: a client that asks and then stops reading would otherwise
block `write_all` once the reply outgrew the socket buffer. The client's
own wait is bounded too. An operator reaching for this socket is usually
doing so BECAUSE something is wrong, and a control tool that hangs then is
the least useful thing it could do.

A request line including its newline fits a 4096-byte read buffer.
Only a complete UTF-8 line that the endpoint permits reaches the queue.
Each request owns a td-alloc budget for the request text, a single
reply slot and the reply text. The slot wakes just that listener and
lives until both sides release it. A reply after the listener times out
cannot reach a later client. Neither side holds the slot lock while
running a command, formatting a reply or using the socket.

The client and server both enforce the client's 1 MiB reply limit.
A larger answer gets an explicit error, so a partial status listing
cannot pass for a complete one. Ask for `status NAME` to see one
unit. The budget allows the previous and replacement allocations
during growth, including capacity doubling, and space for the request
and slot. The loop and client admit room for an acknowledgement before
acting, allowing a full request-sized name and 256 bytes for the fixed
wording and numeric fields. A successful reload can name many retiring
units, so the client reserves the full reply size and the supervisor
builds that reply before applying the table. If storage is refused,
the socket reports `error: control storage unavailable`. The loop
keeps serving subsequent requests.

Each bound is pinned by a test that can tell it apart from the others,
which is harder than it sounds: a client that half-closes is refused by the
incomplete-request check without the timeout or the length cap ever
running, so a test written that way passes with either of them deleted.

A requested stop is not a failure. `Phase::Stopped` is distinct from
`Failed` precisely so the restart policy cannot see it: a `restart=always`
daemon that an operator stopped has to stay stopped, or `stop` is a no-op
with extra steps. It still SETTLES, so a dependent waiting on it proceeds
rather than hanging on a decision that has already been made. Only an
explicit `start` leaves that phase, and both `start` and `restart` clear
the failure count — an operator asking again is plainly trying to interrupt
a backoff, and serving it out anyway would make the verb useless exactly
when it is most wanted.

`stop` does not WAIT. The TERM goes out, the KILL is scheduled at
`stop-timeout` through the same `kill_at` the `timeout=` path uses, and the
phase changes only when the stop COMPLETES in the sense **I4** means it —
see §4, "When a stop is finished". Replying "stopped" before that would
claim a death that has not happened, so the reply says what was sent.

Nothing is recorded unless the signal actually went out. An earlier draft
set `stopping` and armed the KILL before knowing whether the containment
could be derived or would be refused, so a stop that signalled nothing
still replied without an `error:` prefix and the client exited 0. The one
stop with no group to TERM is a `stop=leaf` unit's whose leader is not
running: it TERMs what its leaf lists, however many that is, and is
recorded either way, since the leaf's `cgroup.kill` at the KILL deadline is
what it relies on (§4).

`Stopped` settles for `after=`, which asks whether a decision has been
reached, and an operator's stop is one. It does NOT satisfy `requires=`,
which asks whether the dependency is THERE — a service someone stopped is
exactly as absent as one that failed. `Held` was added to that test with
the same argument.

A `start` cannot rescue a unit the PLAN dropped. `start_eligible` walks the
resolved order, and a unit in a dependency cycle is not in it, so setting it
`Down` would reply "starting" and leave it there forever; it answers with
the reason instead. §3 assigns cycle recovery to this socket: the route is
`reload`, which re-reads the table, so a cycle is repaired by fixing the
file and reloading rather than by a verb that pretends the plan says
something it does not.

`reload` is transactional: on any diagnostic the last-known-good table is
kept rather than applying the valid fragments. A table is a graph, so a
partial apply is not a partial configuration but a different one — half of
a renamed dependency edge resolves to an order nobody wrote. Adding,
dropping or changing an `activate=primary` unit requires a supervisor
restart, keeping the endpoint and the command behind each accepted
request fixed for its lifetime.

After planning, reload reserves the retirement names and a complete
replacement service vector through `td-alloc`. Each declared unit has
one slot, followed in previous service order by one slot per unlisted
unit still up. Only the event loop can apply an exit or change that set
during the request. Reload finishes the reply before releasing any
capture, changing an existing service or starting a stop. On refusal
the old services, captures, generations and start order stay in place.
Commit moves the existing runtime state into its slots without growing
the vector. Stop delivery and process inspection after commit have
their own storage needs.

Shutdown writes `/run/td-svc/shutdown` before stopping anything (**I6**). A
replacement instance that finds it **resumes to the power applet** — parking
forever is a hung machine. Two constraints make that hold:

- The teardown must not destroy the state it is gated on. `/etc/shutdown`
  runs `umount -a -r --exclude /run`; without the exclusion it would take
  `/run` with it, and the replacement would see a clean start and bring
  services up against filesystems already released. The exclusion is EXACT,
  so the moved btrfs at `/run/td-volume` is still unmounted; `/run` is tmpfs
  holding nothing that needs releasing.
- Once the transition begins, `start`/`restart`/`activate`/`reload` are rejected and a
  second shutdown request is a no-op. Two presses, or a greeter and a park
  handshake racing, are the ordinary way it arrives twice — so the second
  reply reports the transition already under way rather than an error.

The teardown walks BACKWARDS, one unit at a time, through the ordinary
`stop` path, over every unit with a leader, a stop in flight, or a
`stop=leaf` leaf that may still hold processes (what a reload also keeps,
retired, for its stop) — the same TERM, recorded
containment, scheduled KILL and I4 sweep an operator's `stop` uses. A
second teardown path would be a second set of bugs, and this one is
already the harder-won code. `td-svc-model/src/deadlines.rs` selects the
next wake, prioritizes timeouts over escalation and bounds the shutdown
wait. The host reads the clock and checks for a due sweep again after
applying a timeout or escalation. A unit that will not go is waited for
`stop-timeout`, doubled and with the sweep interval and a little slack
added, and then left behind with a log line: a machine that refuses to
power off because one service will not die is worse than one that powers
off with it still running.

What it walks is captured once, when the request arrives, and it is NOT simply
the start order. A unit a `reload` dropped from the table is in no plan and no
start order — but if it is still on its way down it is still a running
process, and walking only the order would run `/etc/shutdown` while it held a
filesystem open. Those go LAST in the captured walk, so the reverse pass
reaches them FIRST: nothing still declared can depend on a unit that is no
longer declared. A `reload` cannot change the walk underneath the teardown
because `reload` is refused once the transition has begun. The service
model walks the saved order backwards from the supervisor's cursor and
asks about liveness only for units still ahead of it.

The transition reuses the start order. Before writing the marker the
event loop appends the live retired indices through `td-alloc`. The
declared and retired slots are disjoint (§3). Refused storage or a
failed marker write truncates the order back to its original length
and leaves supervision active. Once committed, shutdown owns the order.
A replacement supervisor moves its fresh order into the resumed walk
without copying it. Each step addresses the saved index and formats
the unit name in fixed scratch. Process and cgroup inspection in the
stop path still have separate storage needs.

Reload's other half of that bookkeeping: a removed unit that is NOT running is
dropped immediately rather than kept as a corpse. Keeping it would leak a
`Service` per removal per reload, leave undeclared units in `status` forever,
and — worse — re-declaring the name later would match the corpse and adopt its
`Phase::Stopped`, which is a standing operator decision `start_eligible` will
not override, so the re-added unit would never start.

One word is the verb, the marker's contents and the applet's basename. That
is deliberate: a resume reads back what the request wrote, and a mapping
that disagreed anywhere would reboot a machine an operator asked to power
off — silently, since nothing compares the two. A marker that is torn or
unrecognised reads as `reboot` rather than as no shutdown at all, because
the state it was written from is a system already being torn down.

`finish_shutdown` runs `/etc/shutdown` and then `exec`s the applet, so it
does not return on success. It opens `/dev/console` for the teardown rather
than passing on whatever td-svc inherited: the teardown's last act is a
marker the boot oracle latches, and by then the greeter's session leader is
gone, so writes through any descriptor inherited from that terminal return
EIO after the kernel's vhangup. The marker would simply vanish, which is
indistinguishable from a teardown that never ran. If the `exec` fails the
applet is missing or refused; td-svc says so on a timer and PARKS rather than
resuming supervision of a system whose filesystems `/etc/shutdown` has just
released. Exiting would be worse: PID 1 respawns td-svc unconditionally, so a
fresh instance would read the marker, resume straight back to the same missing
applet and exit again — a hot respawn loop through PID 1, no likelier to
succeed on the hundredth try than the first. Parking leaves the machine
diagnosable and the marker in place, so the handoff still completes if what
was wrong is repaired.

**Nothing on the image calls a power applet directly.** `/etc/tty-session`
and `/etc/bootfail` — the two things that decide a boot is over — each
`exec /bin/td-svc reboot`, and the `reboots_run_the_teardown_first` recipe
test holds that over every generated `/etc` file: no direct
`/bin/{reboot,poweroff,halt}`, no inlined `/etc/shutdown`, and exactly two
initiators in generated `/etc` scripts. The separate `vm-power` root unit
also requests only `poweroff` through this existing control socket, after
validating the compositor-owned fixed VM request. It runs after and requires
seat setup, uses ordinary process-group supervision, and has no authority
channel exposed to the human UID. See [td-vm-guest](../td-vm-guest/DESIGN.md#fixed-root-power-worker).
The paired root td-authd also accepts fixed restart/power-off requests from
the compositor after its physical secure-attention confirmation. It invokes
only this supervisor client, with bounded output and exact acceptance checks
(td-authd/DESIGN.md, "Physical console power"). It grants the human UID no
access to this control socket.
The root installation service (`td-install serve`) runs `/bin/td-svc reboot`
or `/bin/td-svc poweroff` likewise, only for the restart or power-off the
live installer asks for while an installation is complete
(td-install/INSTALLER.md "Installation service protocol"), and accepts only
the client's two replies for that verb this socket accepted (`reboot
requested` or `poweroff requested`, `shutdown already in progress (VERB)`).
Unlike `vm-power`'s, this request is reachable from a non-root identity: the
live wizard's, UID 990, over td-authd's setup intake. Before td-svc they
inlined `{ /etc/shutdown; exec /bin/reboot; }` themselves, which was right
when nothing was supervised and resets a machine with live services now that
something is.

### The greeter's exit status is meaningful

`/etc/tty-session` ends `getty … && exec /bin/td-svc reboot`. That `&&` is a
safety property, not sequencing: if getty/login fails to start a session *at
all*, the non-zero exit short-circuits the reboot so the wrapper is
respawned visibly. An unconditional reboot could make td-vmm report
success despite a broken greeter. **"The greeter never started" and "the
user logged out" must remain distinguishable** — losing that yields a green
boot oracle on a machine with no greeter, the worst shape a regression can
take, since the oracle is what would otherwise catch it. td-svc never reads
a non-zero greeter exit as a shutdown request; that is a restart.

Delegating the reboot makes the greeter DEPEND on td-svc being reachable,
which it did not before. If the control socket is gone the client exits
non-zero, the wrapper exits non-zero, and the greeter is respawned — a retry
loop at the console with td-svc's own error printed to `/dev/console` beside
it. That is the right direction to fail: a supervisor that cannot be reached
is broken, and under td-vmm this shows up as a boot that never
ends rather than as a clean exit 0. A hung test is a worse experience than a
failing one but a far better signal, and it is the same trade the `&&` above
already makes. What the cutover must never do is fall back to `/bin/reboot`
when td-svc cannot be reached: that would reset the machine with services
running and the marker unwritten, which is exactly the outcome the invariant
test forbids.

The `exec` matters as much as the `&&`. The greeter is a `restart=always`
unit, so the process td-svc watches for it BECOMES the client asking to
reboot — and stopping the greeter is one of the steps that request triggers.
td-svc must not read that exit as a crash: `stopping` short-circuits the
restart policy before it is consulted, or a `restart=always` greeter would
come back mid-teardown, forever, and the walk would never reach the handoff.

### Observation

An image whose `/etc/group` defines `svc-log` with a gid other than
root's names that group the observer: its members may read service
status and logs, and nothing else. The primary account is its one
member, on the desktop as on the server: with no root login, a log is
where a failure root saw is told, as the `[wayland]` pair's
`/var/log/svc/wayland.log` carries td-authd's own diagnostics and the
stderr of the root helpers it lets inherit it. Every process of that
account holds the group, its shell and what it runs included. A jailed
application keeps it too, as it keeps `wheel`, but reaches a log or the
status socket only through its jail's mounts: `/run` and `/var/log/svc`
are reserved trees no application grant or workspace directory may
name, contain or lie inside.
td-svc reads the gid once, before any service starts.

- **Status.** `/run/td-svc-status/socket`, inside a directory created
  0750, then given the observer group, so the group's members may
  connect and no one else may. Here the socket's own mode matters too:
  connect(2) needs write permission on its inode, which `bind` creates
  root's at `0777 & ~umask`, so it is then given the group and 0660. It
  is served like the control socket, on a thread of its own with the
  same read, write and length bounds, but a request that is not
  `status` or `status NAME` is refused with `error: this socket answers
  status only` before it reaches the main loop, and nothing a client of
  it causes is logged, since its clients are not root and the console is
  PID 1's. `td-svc status` asks the control socket and, refused it for
  want of permission, the status socket, so an observer types the same
  command root does; one who is no observer either is told the control
  socket's refusal. The observer group grants no activation or control.
- **Logs.** A `log=` directly in `/var/log/svc` is created 0640 and its
  directory 0750, and both are given the observer group. A file or that
  directory an older image left private is brought to those modes when
  the log is next opened, each through a descriptor opened without
  following a link, and only when td-svc owns it; a log anywhere else
  keeps 0600 and 0700. A member may hardlink a log it can read into its
  own home on the same volume, pinning a generation rotation would have
  freed: that costs the machine's one administrator its own space and
  grants nothing. Sharing that fails is logged and the log is still
  written. Rotated generations keep the mode they were written with.

Reading a log is reading whatever a service printed, which on a server
includes sshd's record of every login; the observer is the machine's
one administrator, so that is the point. The group cannot write a log
or a directory, cannot connect to the control socket, and gains no
other file: a log outside `/var/log/svc` is not shared.

On both published server images, the `native-boot-server` SSH peer logs
in as the provisioned account. It runs `td-svc status sshd`, reads `/var/log/svc/sshd.log` and
asks `td-svc stop sshd`: the status line and the read must succeed and
the stop must be refused at the control socket's permission. The
health probe that reads the primary's supplementary groups back
through td-login derives them from the shipped `/etc/group`, so it
also checks the account holds the group.

### Primary activation

Only a table with an `activate=primary` unit opens
`/run/td-svc-activate/socket`. It has the status socket's directory and
socket modes (0750 and 0660), owner checks and connection bounds. The
group is the primary human's private gid 1000, which td-login requires
for uid 1000 independently of the provisioned account name. The
separate listener accepts just `activate NAME`. The loop checks the
table for an opted-in unit. The caller supplies no arguments, paths or
environment to the program. These checks leave the supervisor's own
control socket private.

An activation unit runs once at boot in normal order. A clean exit
settles it as successful with status `skipped`, no process and no retry.
A failure uses the usual backoff. `td-svc activate NAME` uses the
activation endpoint and succeeds only on an explicit acknowledgement.
The reply confirms the request was accepted. The caller may still be
holding a lock needed by the daemon to check enrollment. Launch and
readiness are asynchronous.

An idle unit returns to the normal start order. If a launch or a retry
is already pending it keeps its place and deadline. Requests during a
run coalesce into one recheck on clean exit, covering an enable racing
a daemon that has already observed disable. Running work drains without
interruption. A requested recheck starts at least one second after the
previous launch. A request cannot bypass a failed requirement, failed
plan, terminal failure, operator stop or shutdown. Only a requested
launch or an existing retry arms a deadline.

## 9. Ctrl-Alt-Del

`ctrl_alt_del()` does `kill_cad_pid(SIGINT, 1)` when `C_A_D == 0`, and
otherwise schedules `kernel_restart(NULL)` — which runs reboot notifiers and
`device_shutdown()`, but no userspace teardown, no `sync(2)`, no unmount.
`C_A_D` is `/proc/sys/kernel/ctrl-alt-del` (0644); the SIGINT recipient is
`/proc/sys/kernel/cad_pid` (0600), which accepts any live pid.

So PID 1 need not be the target, and the target needs no *handler* — it
needs to **die, observably**. td-svc:

1. writes `0` to `ctrl-alt-del` **first**, reading it back. Arming in the
   other order leaves a window in which a press still hard-resets;
2. spawns `td-svc cad-sentinel` with a pipe on its stdin, **retaining the
   write end**, so the sentinel's `read` blocks rather than seeing EOF. A
   root supervisor starts it, through `Command`'s safe setters, with an empty
   environment at `/` as UID/GID 65533, which no account names and nothing
   else runs as. It only waits, and the kernel's `kill_cad_pid(SIGINT, 1)` is
   privileged whoever its target is, so root buys it nothing;
3. writes the sentinel's pid to `cad_pid`, reading it back. A failed *write*
   of ESRCH means the sentinel died between spawn and here, and is reported
   as such rather than retried in place: the answer is a whole fresh arming,
   which is what the re-arm path already does. A successful write and
   read-back prove only that the kernel stored the pid, not that the sentinel
   lives; liveness comes from the watcher below;
4. watches it like any other child — a thread blocked in `wait`, so a death
   *wakes* the event loop rather than being noticed on its next pass, which
   can be minutes out when a crash-looper sits at the backoff cap. Death by
   **SIGINT specifically** is the press; any other death is a bug to log and
   re-arm from.

What a press then does is the image's, declared on `run`'s command line as
`--ctrl-alt-del reboot` (the default) or `--ctrl-alt-del attention=UNIT`,
UNIT a name in the table's own `[A-Za-z0-9_-]` syntax; a repeated option,
a missing value, any other value and the option on any verb but `run` are
usage errors. `reboot` begins the ordered reboot. `attention=UNIT` asks,
at the press, whether that unit has a live process, spawned and not yet
reaped, whatever its phase: a `failed` unit whose readiness probe timed
out may still be drawing the attention screen that press opened. A pid
td-svc could not wait for (`WaitFailed`, which leaves it in place) counts
as live too, so in that degraded state a press is ignored. A live
process means the press is logged and re-armed, through the scheduled
path below, shutting nothing down; no process, or a unit the table does
not declare, means the ordered reboot, so a compositor in a crash loop or
one that never started leaves the press its restart. `run` says at
startup when UNIT is undeclared, and supervises on. The server image's
inittab takes the default. The
desktop image's, which the live medium boots too, passes
`attention=wayland`, the unit running its paired compositor, which reads
the same keys from evdev as its secure-attention chord
(td-compositor/DESIGN.md, "Physical secure attention"), whose restart
asks first; a reboot behind that screen would discard the session's
unsaved work. A compositor that hangs while its process lives is not
covered: the press does nothing, and the attention screen's R, if the
compositor still draws it, is the restart. The arming, and with it the
disabled hard reset, are the same under both.

Re-arming is required after each press — `cad_pid` holds a reference to the
reaped sentinel's `struct pid`, so delivery finds no task until a new pid is
written — and is suppressed once a shutdown is in flight, so a second press
cannot restart the sequence. Two things shape it:

- **It is scheduled, not immediate, and backs off.** A sentinel that dies for
  a persistent reason dies again as fast as it can be spawned; re-arming
  inline made that a fork loop that starved the event loop and filled the
  console. It rides `backoff::delay`, the same curve a crash-looping service
  gets, so repeated failure settles at `backoff::CAP` instead. The pending
  re-arm is a wake reason like any retry — the machine is unarmed *and* the
  kernel's hard reset is off until it fires, so the loop must not sit on the
  channel through it. The count is CONSECUTIVE: a sentinel that lived at
  least `backoff::MIN_UPTIME` clears it, the same evidence and the same
  threshold that clears a service's restart count. Without that it only ever
  grows, and one unrelated death hours later is answered at the cap — five
  minutes unarmed for a fault that has nothing to do with the boot-time ones.
  A timer already pending when a shutdown begins is DROPPED rather than
  fired: refusing to schedule new ones cannot retract one already made, and
  firing it would spawn a sentinel into a teardown whose walk is computed.
- **A death is only news about the sentinel currently held.** Retiring one is
  done by closing its pipe, so every re-arm leaves the previous sentinel's
  watcher about to report a death. Acting on that report would drop the
  sentinel just armed, whose watcher then reports *its* death — an unbounded
  loop that forks a process per turn and in which every sentinel is correctly
  armed at the moment it is destroyed. The pid in the event is what closes it.

A press whose shutdown is **refused** re-arms too. The arming is spent either
way, but if `begin_shutdown` fails, nothing has been stopped and the machine
is still live — now catching no presses while the kernel's own hard reset is
disabled, which is worse than either behaviour this section chooses between.

Arming that fails **part way** is the same hazard, so it is handled the same
way. Once step 1 has taken, the reset is off; every later failure therefore
schedules another attempt rather than giving up. Step 1 failing is the one
exception, and only when the sysctl is *absent*: on the current kernel that is
the ordinary case and the file will not appear later, so retrying it would be
a timer that can only fail. A sysctl that is present and refuses the write is
retried like anything else.

Two consequences for the sentinel spawned along the way. It must be **reaped**
— td-svc is not PID 1, and a dropped `Child` is never waited on, so an
abandoned sentinel is a zombie for the supervisor's lifetime. And the watcher
thread is therefore started *before* step 3, so that from that point the
reaping is already somebody's job and a failure need only close the pipe. The
one path that spawns a sentinel with no watcher to hand it to is a thread that
would not start, which reaps it in place; the child is passed to the watcher
through a slot rather than moved into the closure, because `Builder::spawn`
consumes the closure whether or not the thread starts.

**Two honest limits.** The trigger is not authenticated: any root process,
or a process holding the sentinel's own UID if one ever existed, can
`kill -INT` the sentinel, so the console should say "shutdown requested
via CAD sentinel", not "Ctrl-Alt-Del pressed". And no test presses the
key: td's kernel has `CONFIG_VT` and an AT keyboard driver, so a press on
that keyboard should reach `ctrl_alt_del()`, but nothing here shows it,
and a USB keyboard's path is whatever the VT's keyboard handler sees.

Testing separates what is proven from what is not, and the split is
deliberate rather than a gap someone forgot to close:

- **Arming** is proven, and proven to *happen*. Both writers read the sysctl
  back and report a value that did not take as a failure, because the write
  SUCCEEDS either way and nothing else distinguishes an armed machine from one
  that will hard-reset with `/var` mounted. The mismatch branch is exercised
  against `/dev/null`, which is exactly that shape — the write returns `Ok`
  and the read-back gives nothing. Separately, a test runs the real `arm_cad`
  and asserts both sysctls hold what they should and that the runtime is
  holding a sentinel: every other test here starts from a *death*, and an
  `arm_cad` that quietly gave up on every path would satisfy all of them.
- **The reaction** is proven: a sentinel death by SIGINT begins a reboot, any
  other death does not; under `attention=UNIT` a SIGINT death while that
  unit has a live process, `starting`, `ready` or `failed`, begins none
  and re-arms, one while it has none reboots whatever its phase, and an
  undeclared unit is reported and reboots; `run`'s routing refuses each
  malformed option; a death arriving once a
  teardown is already in flight
  neither restarts the sequence nor re-arms, a *retired* sentinel's death —
  including a SIGINT — changes nothing, a refused shutdown still re-arms, and
  repeated failure schedules rather than spins.
- **The sentinel applet** is proven, and it needs saying where: a unit test
  cannot run it, because under a test harness `current_exe` is libtest, which
  reads `cad-sentinel` as a filter and exits. So the applet is covered twice
  over instead. In-crate, the read-to-EOF shape it is built from is driven
  against a real pipe — held, it must not finish; closed, it must finish —
  and `route()` is asserted to map `cad::SENTINEL_VERB`, since a verb that
  stopped routing would make every arming "succeed" into a sentinel that
  exits at once. End to end, a `td-svc-test` leg runs the SHIPPED static
  binary against a FIFO with the write end held on fd 9, which is td-svc's
  own mechanism: it must still be alive and not a zombie after two seconds,
  and must exit 0 once the fd closes.
- **The syscall itself** is proven, which the confinement tests cannot do:
  they assert things about `sys.rs`'s *text*, and a `kill` that returned
  `Ok(())` without issuing anything satisfies all of them and every stop
  td-svc performs. Signal 0 is the kernel's own probe for this — it delivers
  nothing and runs the existence and permission checks — so the wrapper is
  exercised against our own pid, against a pid above the kernel's ceiling
  (ESRCH), and against an invalid signal number (EINVAL, the one refusal that
  does not depend on whether the suite runs as root).
- **The kernel path joining them** is covered on the desktop only by the
  `native-deploy-rollback` oracle, which main's integration tier runs: it sends
  Ctrl+Alt+Delete through the native AT keyboard, requires the attention menu, closes it with
  Escape and requires the same `boot_id` afterwards. That shows a press does
  not reboot while the compositor runs, not that the sentinel received it;
  `ctrl_alt_del()` delivering SIGINT to `cad_pid`, and the server's reboot,
  are taken on the kernel's word.
- **The sentinel's identity is proven only on a booted image.** Every suite
  here runs below root, so none reaches the change of identity. A source pin
  holds the code, and boot health under the autotest token reads the process
  `cad_pid` names and requires UID 65533 and no effective capability. A
  supervisor that is uid 0 without that uid mapped, as under `unshare -r`,
  fails to arm and retries; td runs td-svc in no such place.

Because the sysctl paths are `Runtime` fields rather than the constants used
directly, the tests cannot reach the real ones — a suite that did would disarm
Ctrl-Alt-Del on the machine running it and point that kernel at a pid
belonging to the test harness.

### The power button

Linux's ACPI button driver reports a press of the power button as
`KEY_POWER` on an input device named `Power Button`. The supervisor reads
no input device, so a server runs `td-svc power-button` as its own
`power-button` daemon unit, `restart=on-failure`, with no ordering, so a
press is answered from the start of the table. It opens the event device
of each input device under `/sys/class/input` whose name is exactly
`Power Button`, at most eight, and reads whole 24-byte `input_event`
records from each: the first on the main thread, each further one on a
thread of its own when one can be had. A press (`EV_KEY`, `KEY_POWER`,
value 1) sends `poweroff` over the control socket, the request `td-svc
poweroff` makes, so every service stops and `/etc/shutdown` runs before
power goes; a release, an autorepeat and `EV_SYN` are ignored. A machine
with no such device, or no input class at all, logs it and the unit
exits successfully. A button that cannot be opened is logged and passed
over, and fails the unit only when none could be. A device that stops
reporting ends its watch, and once all have, the unit fails and its
restart policy answers. It adds no `unsafe` (UNSAFE.md).

Unit tests drive the search, the event filter and the run's ends over
fixture trees and byte streams. The control-socket request and the
kernel's report are proven on a booted server by `native-boot-devbox`
(INTEGRATION.md), which presses td-vmm's button and requires the guest's
`power-button` line, td-svc's `poweroff: stopping every service` and
the machine's own end.

The desktop runs no such unit: its power button does nothing yet. td-vmm
presses the button over its control socket (td-vmm/DESIGN.md, "Machine
control").

## 10. The shipped table

The system recipe generates `/etc/td-svc.conf` and packs `/bin/td-svc`, and
`td-svc check` validates the table at image-build time, so an ordering
regression reds the build rather than the boot.

PID 1's inittab keeps the pseudo-filesystem mounts, optional KVM permission
setup and `::respawn:/bin/td-svc run`; everything else is a unit with
declared edges. The mounts stay with PID 1 deliberately: td-svc reads
`/proc` for its own group and session and for every containment and
liveness query, and one started before `/proc` exists comes up unable to
signal a group at all. `/proc` itself crosses from the deployment initramfs
with `switch_root`, which needs it to free that initramfs, so it is there
before PID 1 reads its table; `sysinit` runs the rest, cgroup2 beside
`/proc` and `/sys` included, to completion before any `respawn` line. PID 1
and td-svc stay at the hierarchy root under cgroup v2's root exception.
System services get the leaves described in §2.

A console waits at most `CONSOLE_PATIENCE` and then starts with its
ordering ignored (**I5**). On a first boot on a loaded host, td-firstboot's
keygen, rootcheck's process farm and netup's DHCP can exceed that together,
so the forced start is a normal outcome, and getty's output then interleaves
with rootcheck's and netup's markers. The boot oracle latches markers
independently of their order.

The `hostname` unit runs `td-firstboot hostname` to retain the installed
name, initialize an absent value from the deployment default, and activate
and verify the kernel hostname. It is first in the serialized sysinit chain.
Deployment success strictly requires this unit, alongside graphical
readiness; a failed hostname operation cannot acknowledge the deployment as
healthy. On the desktop it equally requires the `zram` oneshot, and the
health target reads `/proc/swaps` for `/dev/zram0` at priority 100: a
deployment that cannot turn on its compressed swap is not acknowledged, so
td-boot falls back to the one before it rather than keep a desktop that has
lost its memory headroom. The console has only ordering edges and retains
I5. `td-install/INSTALLER.md` owns the saved name format, file validation
and default-preservation contract.

### A table with no units

`td-init` fails the boot when `/etc/inittab` is unreadable or yields no
jobs: PID 1 reports it and returns, the kernel panics, and `panic=-1`
reboots, spending a pending deployment's boot attempt. It offers no
console shell, which would be root's with no login
(`applications/privilege-separation.md#administration-today-and-retiring-the-escape-hatch`).
td-svc handed an unreadable or missing table has no such exit: it prints
the load error, comes up with zero services, and — having no exit path —
idles forever while PID 1 never respawns it. One line, then silence
indistinguishable from a healthy boot, and no reboot for the rollback to
count.

The build-time guards cover the *generated* table (`td-svc check` runs over
it during the image build, and the recipe derives the inittab's `-f`, the
generated file, and that check from one constant). A damaged erofs or a
storage refusal while reading the table or preparing the initial service
records (§3) can still leave the supervisor without units. td-svc keeps
*saying* so, on a slow throttle rather than once: a supervisor with no
units repeats that fact every `SILENT_TABLE_COMPLAINT` and names the file
to go look at. Repeating is not recovering. The fix is td-init's answer
one level up — fail the boot so the rollback counts it — never a fallback
console.

### Nothing reconciles a supervisor that died

Inserting td-svc between PID 1 and the services buys one failure mode the
inittab could not have: **if td-svc dies, its children do not.** They
reparent to PID 1, which reaps them but knows nothing about them, and the
respawned td-svc starts from `Down` and launches its own. An orphaned
`sshd` keeps `:22` while its replacement takes `EADDRINUSE` and
crash-loops into a hold — the service works, the supervisor reports it
broken — and two greeters read `ttyS0` at once, which is worse.

What keeps this narrow is that **td-svc has no exit path at all**:
`Runtime::run` is `-> !`, there is no `process::exit`, no `exec`, and a
table that fails to parse still enters the loop with no units rather than
exiting into a respawn spin (§5 records the `Disconnected` arm choosing to
idle for exactly this reason). Nothing here voluntarily terminates, so
reaching this state takes a signal or an abort.

That is a reason it is unlikely, not a reason it was left unhandled. The
fix is **eviction**, and it is described in §11.

### Profiles

The system recipe generates a desktop or server table. The
desktop (`system-x86-64`) is everything above. Its `forge-worker`
daemon runs `td-forge worker serve` via `td-login exec-primary` in
the session cgroup after seat and netup. It requires seat and
td-firstboot and uses `activate=primary`. It checks enrollment at boot
and exits successfully when disabled. Enabling requests activation,
and disabling lets jobs drain before exit. Only explicit enrollment
in the primary user's home enables outbound check work
([worker lifecycle](../td-forge/DESIGN.md#desktop-worker)).
Its `forge-reviewer` runs `td-forge reviewer serve` the same way
([the reviewer as a service](../td-forge/DESIGN.md#the-reviewer-as-a-service)).
It also follows workspace-intake, which starts the td-sandboxes that the
reviewers have on a desktop. The edge is ordering only: without an intake
such a reviewer fails and is tried again.
A server's table has the same two units. Both carry the
devbox marker's `condition-path=`, so any other server skips them. They
require td-firstboot alone and follow devbox-keys and healthwatch, so
that no check slows the health probes or starts on a boot that
healthwatch is about to end.
On an installed desktop, `td-jobs` runs as the primary account in the
session group after wayland and netup. It owns the personal schedule,
including the check for an unlocked desktop
([personal jobs](../td-jobs/DESIGN.md)). The supervisor stops its whole
group like any other daemon's (§4). It has no part in boot health.
The desktop's td-agent unit uses primary activation too. It runs
the existing broker as the human after fetchd and workspace-intake.
The broker requests its isolated desktop worker from that intake.
A clean idle exit permits activation by the next client.
The server
(`server-x86-64`) runs the same supervisor and boot path. Its inittab
omits the desktop KVM grant and leaves `run`'s Ctrl-Alt-Del option at
the ordered reboot (§9). Its
accounts include the desktop's root, primary (UID 1000), profiler,
td-sshd privilege-separation, installer, td-admin and td-admin-build accounts.
It omits the compositor, broker, portal, audio and notebook
accounts. Its principal table still
reserves the primary session's identities, which the account preflight
requires; no account holds them. It has no notebook row: the preflight
requires an active notebook's account
(`applications/privilege-separation.md`, the personal notebook), and
the server ships none. Its table is the desktop's units
restricted to what a headless machine needs: hostname, td-firstboot,
rootcheck, the profiler and its evidence, netup, network, td-admin, sshd and
bootsuccess, plus the server's own server-setup, power-button, metadata,
cloud-metadata, devbox-glibc, devbox-kvm, devbox-keys, forge-worker and
forge-reviewer (skipped unless the volume is a devbox's;
td-forge/DEVBOXES.md, "Foreign glibc programs", "KVM", "Check worker and
reviewer", and "Instance metadata") and healthwatch. A server's
rootcheck also follows devbox-glibc and devbox-kvm, so td-sshd never
starts before a devbox's glibc layout and KVM grant are settled. Both
edges are ordering only: either unit's failure delays nothing further.
The desktop's `zram` oneshot, which
turns on compressed swap
in RAM (`unsafe/td-init.md`, `swapon(2)`), is not among them: a server has no
swap. It shares the kernel, which has zram built in, and `/bin/zram-swap`,
which nothing there runs, so its `zram0` stays an uninitialized device.
The optional `builder-server-x86-64` variant (`./build-server-image
--builder` on raw or VHD disks) uses the server accounts and service
table. After mounting devtmpfs and before starting td-svc, PID 1 runs
the desktop's `td-seatd assign-kvm 1000`. This grants the primary
account access to a present KVM character device (10:232, root:1000,
0660), including all SSH sessions admitted to that account. A machine
without KVM can boot and must be checked before running guests.
Any other server grants the node only on a devbox, where the
`devbox-kvm` unit runs `td-firstboot devbox-kvm`: the same grant,
through td-kvm-node, after that command validates the marker. A missing
node is success. td-svc skips the unit when the marker is absent or its
path is untrusted (a link, not a regular file, not root's, or writable
by others); a marker that only the command's stricter check refuses, or
another device at that path, fails the unit. Neither changes anything.
Neither the ordinary server nor the forge grants this access. The
builder image starts no worker and cannot also select `--forge` or `--mail`.

The optional `forge-server-x86-64` variant defines eight daemons after
sysinit. `forge-db` runs as td-git; its probe, `td-forge appliance
database-ready`, migrates the store to the packaged schema within a
300-second `ready-timeout` (td-forge/DESIGN.md, "Local branch
transactions"). The queue preparer and two independent publication
loops require the database. Two receive-pack transports run as the
service-only td-publish user. The review HTTPS gateway and its
persistent SCGI handler each require the enrollment file
`/var/lib/td/forge-review` via `condition-path=` after td-firstboot.
With deferred ACME, the gateway launcher waits for the forge
operator's persistent approval. Service startup alone establishes
neither approval nor certificate availability.
The `review-https` unit execs a fixed root launcher. In direct mode
this binds ports 80 and 443 and passes them through the service
identity switch to the gateway. The supervisor and sibling units never
hold these sockets. Gateway diagnostics still go to the unit log via
stderr. The enrollment is root-provisioned and fixed. The hostname is
the forge operator's state outside it, which the supervisor does not
watch: each launcher stays the parent of its service, stops it when
the operator renames the origin and exits 0. These two units use
`restart=always`, so that clean exit after a long run restarts them at
the base delay for the new name. A launcher has no parent-death
signal: one killed on its own leaves its service in the leaf, which an
unexpected leader exit keeps, and the next launcher's service then
fails on the ports, socket or lock still held and backs off. A
requested `td-svc restart` of the unit ends the whole leaf.
The review handler also requires the database. The six core units
stay supervised independently of web enrollment. All eight use leaf
shutdown.
Boot health still depends on the server services, so an
uninitialized repository or unreachable remote leaves SSH available.
See [the account and storage contract](../td-forge/DESIGN.md#td-server-profile).

The optional `mail-server-x86-64` variant adds the desktop's `time` daemon,
the oneshot `mta-disk`, which mounts the store's disk, and six daemons.
`mta-db` requires the disk, and opens the store only under a clock that can be
used, for which it waits up to ten minutes after a start without a network
([why](../td-mta/SERVER.md#what-the-server-is)). Its probe takes a store of the
version before to the packaged schema
([how](../td-mta/SERVER.md#a-new-version-of-the-store)) and waits until the
store answers with that. The other five require the disk too
and start after `mta-db`: if it has not answered in time they wait for it
themselves. A `requires=` would keep them off for as long, and nobody would
tell other mail servers meanwhile to come again later.
Three of them exec a fixed root launcher that binds one port and gives the
listener to a service account, as `review-https` does. Before `/var` is
unmounted at shutdown, the script unmounts the store's disk. Boot health does
not depend on mail, so a server without its disk still admits its
administrator.
See [accounts and units](../td-mta/SERVER.md#accounts-and-units).

Each shared unit is the desktop's stanza key for key, which a recipe test
holds, except three. hostname is ordered after
metadata, which may save the name it applies ("Instance metadata"
below). td-firstboot provisions the identity alone, with no
application homes or session principals. bootsuccess requires sshd's
readiness and the hostname instead of graphical readiness, so a
candidate whose only way in does not listen is never acknowledged,
and waits for cloud-metadata, which may change the hostname it checks
("Cloud metadata").

The server has no greeter. No unit holds `tty=`, no console logs anyone
in. On live media server-setup opens the local console for the installer.
Installed boots leave the serial port available for boot output. The primary account observes the
services instead: it is the one member of `svc-log`, which reads
td-svc's status socket and `/var/log/svc` and nothing else (§8,
"Observation"). Without a greeter there is no failed-candidate park, so
bootfail is absent and healthwatch takes its place. It is ordered
`after=bootsuccess` with no strict edge, so it runs once bootsuccess has
decided: it succeeded, failed, timed out, or was skipped because sshd or
the hostname failed. If the health record (`/run/td-boot-success-ok`)
reads success, healthwatch prints `TD-SERVER-HEALTH-STEADY` and the
machine stays up. Otherwise it asks `td-boot acknowledged` whether the
running deployment has an attempt record on the volume. A candidate has
one: healthwatch prints `TD-SERVER-HEALTH-REBOOT` and asks
td-svc to reboot, so the candidate spends its attempts unattended
and td-boot's countdown falls back to the previous deployment (td-boot
owns that contract). A machine with no console would otherwise hold an
unreachable candidate until someone power-cycled it. A disk image
provisioned with an admin key can receive a candidate through td-admin.

An acknowledged deployment stays up when its health fails: healthwatch
prints `TD-SERVER-HEALTH-KEPT` and a warning, and the health record keeps
the failure. td-boot would select the same deployment again, so a reboot
could only repeat the fault, without bound, and take the services down
each time; whatever can fail a probe must not be able to do that to a
machine that was working. The first installation counts as acknowledged,
having nothing to fall back to. Two things still reboot any deployment: a
root check that did not pass, and an attempt record or volume that
cannot be read. The probes run in full on every boot either way, so the
image oracle sees each marker, and it refuses the kept marker where it
expects health. Because a failure costs a candidate a reboot, a server's
health transaction retries for its full
ceiling by default, where the desktop's gives up sooner. Because
bootsuccess requires sshd, an sshd whose first start fails or does
not become ready in time fails the boot even if its restart would
have recovered; that is the right answer for a candidate. An
acknowledged deployment relies on td-svc restarting an sshd that exits,
and stays up without a way in while one that runs does not listen.

`native-boot-server` checks these outcomes on td-vmm. A pending
candidate must reach healthwatch’s steady marker and boot again as
current with its attempt counter cleared; a further boot whose health
fails must then reach the kept marker. For failure, the oracle starts
from the same installed candidate and checks the remaining count on each
candidate attempt, healthwatch’s reboot request, td-svc’s shutdown and
the guest’s reset. The next boot selects the previous deployment and
reaches steady health with the same host key.

The shape check asserts the server's start order — metadata before
hostname, cloud-metadata between netup and bootsuccess, profiler
evidence and sshd before bootsuccess, and
healthwatch after it, plus the sysinit edges both profiles share. It
also sweeps `/bin` for every name the desktop links and the server
does not, a list derived from both profiles' staging rather than
written out. The server keeps what its
own units and probes run (td-jail and its product configuration
`/etc/td-app.conf`, git, td-txt and td-util), the
login-key record codec td-secret, td-luks and td-btrfs for the
installer-shared volume tools, and td-net's source and Rust launchers
so the machine can build td itself.

A server is reached through its provisioned account, which its
persistent volume carries. The volume names the primary account and
its Ed25519 public keys. The name goes in `/var/lib/td/username`,
which renames the primary at boot as an installation's saved name does.
The keys go in the root-owned, mode-0644
`/var/lib/td/authorized-keys`. Only a server's SSH policy names that
file, in both its forms, and its render refuses a file the account
could have written (td-login/TOKEN-LOGIN.md, "SSH"). The account has
no password and no console login, and administration stays what
`applications/privilege-separation.md#elevation` describes.

td-recipe-eval's persistent-volume layout writes the pair, and
td-boot's live seed stages it from a server medium's provision
(td-install/MEDIA.md "Live boot"); no installer or bundle stages it.
td-recipe-eval refuses any name the guest would refuse, which would
leave the volume unreachable. That means one outside the guest's
grammar, a reserved session or application form, or the name of
another account or group in the image's tables. It also refuses any
key line that is not one `ssh-ed25519` key without options.
`native-boot-server` stages the account "ada" with a key made for the
run. Its diskless peer logs in over the private Ethernet link as that
account with that key, and holds the host key the client accepted to
the one the console reported. The same key must be refused as root,
and a key the server was never given must be refused.

`server-image` (`./build-server-image`) writes that volume into a disk image
firmware boots, for one account: `--user` (default `$USER`) and the keys of
every `--authorized-keys` file. With no file named, it takes every
`~/.ssh/*.pub` holding only keys the account admits and names each file it
skipped and why. A named file with no key or an invalid line is refused.
Discovery excludes explicitly enrolled administrator
and forge or mail operator keys. Supply `--authorized-keys` to grant those keys
shell access as well. Key
comments are kept. The image is td-install/DESIGN.md §4's layout at a
512-byte sector, sized by `--size` (8 GiB by default, 64 GiB with `--mail`).
The ESP holds the deployment's EFI-stub kernel as the removable-media loader
and a selector carrying the volume's UUID. The volume carries the deployment as `current`
and the provisioned pair, all owned by guest root. It carries no test
scaffolding. For a raw disk or VHD, `--admin-key FILE` grants the fixed
td-admin SSH operations to each listed Ed25519 key. Login, administrator
and forge operator lists each admit one to 64 distinct keys, one per
line, and may overlap. Comments do not distinguish duplicate blobs.
The administrator can install a new server deployment on demand.
Persistent state in `@var` survives activation and rollback.
`--vhd` appends a
fixed-disk VHD footer, the disk format Azure takes and AWS imports, at most
2040 GiB. Its size field is the disk and its CHS geometry the largest, which
every reader takes to mean the size field. "Cloud images" below says what
each cloud needs. An existing output file is refused, and a finished image
is published under its name only once complete. `--iso` writes the same
server as a live medium instead: build-iso's medium of the server
deployment, carrying the account as a provision, which the live seed stages.
It boots from optical or USB media with its volume in RAM, so a live
server's host key and live state are lost at power-off. Its text wizard can
install the same deployment onto a separate disk. The disk receives the
reviewed primary and optional admin keys and generates its own host key. The volume is half
of RAM: td-boot refuses a machine with less than 1 GiB, and the native server oracle boots it with 2 GiB.
`native-boot-server` composes a disk and a live medium with distinct
accounts and keys. Both cold-boot under pinned OVMF with no host command
line, reach steady health and accept the baked key from a td-ssh peer.
The installer oracle also connects a disposable disk to the ISO,
confirms the displayed installation challenge on the serial console,
powers off and boots that disk alone. Its SSH peer checks separation of
the primary and administrator grants and submits a no-reboot source job.
The private test network has no upstream Git service.

### An image from a signed release

`--from-release` composes the same image from a published deployment
(net/RELEASES.md) and builds no recipe. It takes every option but
`--builder` and `--mail`, whose profiles have no release stream. Building from source is
the default and needs no td site. `--release-url` names another
repository, `file:/absolute/path` included, and `--release-root` another
root document. The defaults are the endpoint and root that td-admin
bundles.

td-net admits the release under that root and verifies every payload.
Nothing downloaded runs on the composing host. Beyond the deployment,
composition needs four things:

- the boot selector, which `td-builder erofs-extract` copies out of the
  verified `root.erofs` at `lib/td-boot/selector-initramfs.cpio`;
- `mkfs.btrfs` and `td-btrfs`, both the checkout's `td-btrfs` crate;
- td-builder, which maps the volume's files to guest root;
- for a forge with a `review` enrollment, the checkout's `td-https`, to
  check that enrollment offline.

The host's cargo builds these and td-net, so the host needs Rust 1.95 or
newer, a C compiler and linker, and unprivileged user namespaces. A cold
cargo registry also fetches the locked crates of td-net and td-https.

The account, administrator keys and forge enrollment are written into the
volume on this host, in the checkout's format, and are sent nowhere. The
release may have been built from other source than the checkout, so
before composing, the command reads `etc/passwd`, `etc/group` and the unit
table out of the verified root. It refuses a primary name those tables
hold, as the guest would at boot, and refuses `--devbox` where no unit
reads the marker. Any other difference in format it cannot see. When the
checkout has changes or is at another commit, its last output is a
warning that names both commits. Compose from the release's commit if the
machine then does not admit you.

The replay floors and object cache live in `~/.td/server-releases/`, in a
directory for each profile and root document. A second run fetches only
new objects. Under one root it refuses a release older than the newest
this account has fetched, from any repository. A root rotation starts the
floors again, as it does for every client (net/RELEASES.md). Checkouts
that bundle different roots of one rotation chain share what they
learned. Of the states that trust or have trusted the checkout's root, the
command uses the one at the latest root version with the highest floors.
Where there is none, it starts one. After the fetch it compares that state
with the others that have trusted the root it reached, and refuses the
release if one of them has gone further. A malformed state stops the
command. Runs for one profile wait for each other.

`--release-root` and `--release-url` say what this host composes from.
They grant no update authority on the installed machine.

### Publisher for installed server updates

For a standard server or forge on a raw disk or VHD, with or without
`--from-release`, choose its publisher at composition time. For example,

```text
./build-server-image --publisher-url https://releases.example.org --publisher-root publisher.root
```

Give both options together. The HTTPS repository and public root are
the operator's choices. The host initializes a fresh policy offline
for the target profile in the disk's root-owned `/var/lib/td-admin`
(td-update/ADMIN.md, "Release policy and download boundary"). Failure
to initialize it stops composition. Without these options the standard
server initializes its bundled publisher on first boot and the forge
has no publisher. A running server has no console login for initial
setup. The builder has no signed stream. The ISO cannot carry this
policy.

`./publish --server` publishes the server and forge releases
(net/OPERATIONS.md, "Server deployments"). The command fails where the
repository has none; it never falls back to a source build. A release is
the provider-neutral deployment, never a disk in a provider's format.
`--vhd` and `td-infra package` make those from the composed image on this
host.

### Cloud images

The kernel carries each cloud's disk and NIC drivers (linux-x86-64's
"CLOUD GUESTS"): Hyper-V's VMBus with storvsc, netvsc and the vPCI
frontend for Azure, NVMe and ENA for EC2 Nitro, and virtio-scsi,
virtio-net, NVMe and gVNIC for GCE, with KVM guest support. td-boot
finds the volume on any of their disks (`sd*`, `nvme*`, `vd*`), and
td-netd's watcher leases an address on any Ethernet interface backed
by a device and renews it at half its lifetime. The console is `ttyS0`
at 115200 baud, the serial port all three expose. `native-boot-server`
cold-boots the published disk on virtio under OVMF. Azure, EC2 and
GCE metadata interoperability runs against private fixtures.

Each cloud takes the image as a UEFI disk with Secure Boot off, since
the EFI-stub kernel is unsigned. Azure: upload the `--vhd` image as a
page blob, make a managed disk of Hyper-V generation V2 from it (V1,
the default, boots BIOS) and create a VM of the Standard security type
(Trusted Launch turns Secure Boot on) with it as a specialized OS
disk, or from a gallery image version marked generalized, whose
provisioning the server's ready report ends ("Cloud metadata"). The
admin user name Azure is given is ignored: the image's account wins.
EC2: import the
raw or VHD image as a snapshot and register it with `--boot-mode uefi`
and `--ena-support`, for Nitro instance types. GCE: pack the raw image
as `disk.raw` with `tar --format=oldgnu -Sczf`, upload it and create
an image with the `UEFI_COMPATIBLE` and `GVNIC` guest OS features.

A router outside the leased subnet, as on GCE, whose leases are /32s,
is first given an on-link host route on the leased interface, so the
default route through it resolves. Not yet: td-netd applies no MTU
(option 26), so the interface keeps 1500 bytes where a GCE VPC
defaults to 1460, and no classless static routes (option 121), which
none of the three needs for a default route. A press of the ACPI
power button is an orderly poweroff ("The power button"), so a cloud's
stop that presses it ends cleanly. Hyper-V's integration services
(shutdown, heartbeat, KVP and time sync, which need CONNECTOR) are not
built, so a stop through Hyper-V's shutdown service instead waits out
its grace period and then cuts power. A NoCloud
seed's, EC2's, Azure's and GCE's metadata are read ("Instance
metadata", "Cloud metadata"), so one image serves every machine.

### Instance metadata

A server's first unit, the `metadata` oneshot (`td-firstboot
metadata`), applies the one NoCloud seed attached. A seed is an ISO
9660 volume labelled `cidata`, in either case, on a whole disk or
optical drive (`sr*`, `vd*`, `sd*`, `xvd*` or `nvme*n*`), as
`cloud-localds` or `genisoimage -volid cidata -rock` writes it. The
unit opens the device, checks its primary volume descriptor, mounts
that descriptor's device read-only, `nodev`, `nosuid` and `noexec` at
`/run/td-metadata-seed`, reads `meta-data` and `user-data` and
unmounts it. The file names are Rock Ridge's: a Joliet-only or vfat
seed is not read, since the unit admits only an ISO 9660 primary
volume descriptor and the kernel builds no Joliet. Two seeds are
refused rather than chosen between. The scan runs once and does not
wait: a seed whose device appears later, as a USB stick's can, is
missed.

A file that is not UTF-8 of at most 64 KiB, such as compressed
`user-data`, is skipped, as is a `user-data` that is not
`#cloud-config` (a script or a MIME archive) and a file in JSON form.
The rest is read as block YAML. When a file is a mapping whose keys
start at the margin, as cloud-config is, only the top-level keys td
reads are parsed: every other key is skipped unparsed, with every line
up to the next key at the margin. A file indented throughout is parsed
whole, and a top-level sequence asks for nothing. What is parsed must
be in a strict subset: mappings, sequences, plain and quoted scalars,
comments, flow sequences of scalars, one-line flow mappings, kept
opaque, and block scalars. Anchors, aliases, tags, duplicate keys, tab
indentation and a plain value continued on another line refuse the
seed, as a second document does wherever it starts, and the unit
fails having changed nothing. Two things are honoured, everything
else is ignored, and nothing is executed:

- The hostname: the first label, as cloud-init sets by default, of
  `user-data`'s `hostname`, else of `meta-data`'s `local-hostname`,
  lowercased; the first that meets the installed hostname grammar
  wins, and each passed over is reported. It is saved as
  `/var/lib/td/hostname`, which the `hostname`
  unit then applies, so it persists through a later boot with no seed,
  as a name an installation chose does.
- Keys: `ssh_authorized_keys` (or `ssh-authorized-keys`) at the top
  level and under each entry of `users`, and `meta-data`'s
  `public-keys`, each a sequence of lines or one block of them. A
  user entry's `name` and everything else in it are ignored: every key
  admits the image's one primary account, whose name its volume fixed.
  Each line must be one `ssh-ed25519` key without options whose blob
  is exactly one Ed25519 public key; any other is skipped and counted.
  A comment that is not printable ASCII of at most 256 bytes is
  dropped, a key offered twice is kept once with its first comment,
  and at most 64 are kept, the rest counted apart.

The kept keys go to `/run/td-metadata-authorized-keys`, root-owned,
mode 0644 and written through a temporary and a rename, before the
hostname is saved, so a name that cannot be saved does not withhold
them. A seed with neither file is reported as such. A server's SSH
policy names it after the provisioned keys (td-login/TOKEN-LOGIN.md,
"SSH"). `/run` is volatile, so a metadata key admits the account only
on a boot whose seed offers it: dropping it from the seed and
rebooting revokes it, which a provisioned key's revocation cannot do.
A devbox, a server whose volume carries the root-owned marker
`/var/lib/td/devbox`, also keeps them in persistent
`/var/lib/td/devbox-authorized-keys`, root-owned, mode 0644 and
through a rename, replacing the keys an earlier seed offered, and
reports `TD-METADATA-KEPT devbox keys=N` before the applied line. Its
policy names that file too, so they admit the account on later boots
without a seed (td-forge/DEVBOXES.md, "Provisioning"). The console
reports `TD-METADATA-NONE`, or each skip as
`TD-METADATA-SKIPPED` followed by `TD-METADATA-APPLIED nocloud DEVICE
hostname=NAME keys=N`. Whoever can attach a disk can admit a key: on
a cloud that is the instance's owner, and on hardware it is physical
access, which can already boot a medium of its own, since the image's
Secure Boot is off, and read a server's unencrypted volume
(`td-login/threat-model/assets-and-adversaries.md`). A live medium's
provisioned keys are as trusted as whoever can write the medium, and a
seed attached to a live boot adds keys for the same reason.

`native-boot-server` attaches a read-only NoCloud seed disk to a fresh
copy of the published server disk. Its `meta-data` names the host `td-seeded`, and its
`user-data` offers a key made for the run, under another user's name,
and an RSA key. The boot must report the RSA key skipped, the seed
applied from `/dev/vdb` with one key and `TD-HOSTNAME-READY
td-seeded`. A diskless OpenSSH peer logs in as the image's account
with each of the seed and baked keys. A direct boot also requests the
`td.test.nocloud-key` boot probe, which hashes the live key file sshd
reads. Its digest must match the single offered Ed25519 key and newline.
On the same boot, `td.test.isolated-network` reads the status written by
`td-netd up` and runs `td-netd resolve fixture.test`. The oracle requires
the applied lease and the answer from the monitor's private DNS peer.
The server must reach steady health and leave the seed unchanged. Unseeded
boots report `TD-METADATA-NONE`; unseeded SSH logins refuse the seed key.

Not yet: seeds named by the kernel command line or fetched over the
network, `vendor-data`, and every other cloud-config key, `fqdn` and
`preserve_hostname` among them: where cloud-init would take `fqdn`'s
label or keep the name, td takes `local-hostname`'s.

### Cloud metadata

The `cloud-metadata` oneshot (`td-firstboot cloud-metadata`) runs
after netup, and bootsuccess waits for it. It stands aside when a
NoCloud seed was found (`/run/td-metadata-nocloud`), as cloud-init's
NoCloud comes before its cloud sources, and reports
`TD-CLOUD-METADATA-SKIPPED nocloud`. Otherwise the firmware's DMI
names the cloud: `/sys/class/dmi/id`, which linux-x86-64 builds with
DMIID. A machine no cloud's DMI names asks nothing and reports
`TD-CLOUD-METADATA-NONE`, so a laptop or a td-vmm guest never waits on a
service that is not there.

EC2 is a system vendor of `Amazon EC2`, which its Nitro instances
carry. Its IMDSv2 at 169.254.169.254 issues a session token for a PUT
to `/latest/api/token`, and every request after it carries the token.
IMDSv1's tokenless requests are never made, so an instance that
requires IMDSv2 works. A std-only HTTP/1.1 client retries each request
whose connection fails, or that is answered 5xx, 429 or 410, until one
deadline 150 seconds after the first: long enough for the network
daemon to take the lease when netup's DHCP gave up. Each attempt
connects, sends and reads to the response's end within two seconds,
and each response is bounded at 272 KiB, a 16 KiB head and GCE's
largest value. `local-hostname` gives the
hostname and each
`public-keys/N/openssh-key` a key, both held to the seed's rules
("Instance metadata"). EC2's key pairs are often RSA, which is
skipped and counted. The keys go to the same
`/run/td-metadata-authorized-keys`. The hostname is saved and then
set, so health's comparison of `/etc/hostname` with the kernel's name
holds, and the network daemon, `td-netd watch`, which alone writes
`/etc/hosts` once netup has run, renders it for the kernel's new name
at its next poll, normally within a quarter second, and retries a
render that fails. Once a token is issued its GETs have at least 30
seconds, however late it came, as GCE's requests after the hostname do.
On the first boot the `hostname` unit has already applied the image's
default, before the network was up. The console reports each skip as
`TD-CLOUD-METADATA-SKIPPED` and then `TD-CLOUD-METADATA-APPLIED ec2
hostname=NAME keys=N`. A service that does not answer fails the unit
and changes nothing; health does not require it.

Azure is a chassis asset tag of `7783-7084-3265-9085-8269-3286-77`,
which every Azure VM's firmware carries. Its IMDS, at the same address,
answers only a request that says `Metadata: true`: the unit asks for
`compute/osProfile/computerName` and then each
`compute/publicKeys/N/keyData`, from 0 until one is absent (404), in
API version 2021-02-01's text form, with the same retries and rules.
The computer name, which every VM has, is also retried on 404 while
the IMDS settles, as Azure's own agents retry it; once it is served, a
key index's 404 ends the list, which Azure documents for an element
that does not exist and no live VM has yet confirmed. The admin
user name Azure was given is not asked for. Azure's tools make RSA
keys unless told otherwise, so a VM given only those reports `keys=0`
and a skip. Then, whatever the IMDS gave, the VM reports ready to the
wireserver at 168.63.129.16, at the paths Azure's own agent uses: a
GET of `/machine/?comp=goalstate` names the incarnation, container
and role instance, and a POST of `/machine?comp=health` says that
instance's state is `Ready`, which ends a generalized VM's
provisioning; without it the platform marks the VM's creation timed
out, though it runs. Both requests carry `x-ms-version: 2012-11-30`,
each attempt has 15 seconds, either is asked again on a 404 as on a
410, and the report has the fetch's deadline or at least
60 seconds. Each echoed field is the goal state's own text, of at
most 256 bytes, with no markup, control character or `&` that does
not begin an entity, so the report carries only what it echoes. The
console then reports `TD-CLOUD-METADATA-READY azure incarnation=N`; a
report that fails fails the unit, with the fetch's failure beside it
if there was one. A fetch that failed is still reported ready, since
the VM booted and its image's account is reachable: Azure then shows
the VM provisioned though its keys were not applied, which the
console's failure says.

GCE is a product name of `Google Compute Engine`; the vendor `Google`
alone is also a Chromebook's. Its metadata server, at the same address,
answers only a request that says `Metadata-Flavor: Google`, and the
retries and rules are the same. Below `/computeMetadata/v1/`,
`instance/hostname` gives the hostname, whose first label is the VM's
name. The keys are the lines of the `ssh-keys` attribute, the
instance's and then, unless the instance's `block-project-ssh-keys`
says otherwise, its project's. Each line is `USER:KEY`. Only a line
whose user is exactly the image's primary account is taken; every other
is skipped and counted, because a project's keys name whoever may enter
any of its machines, and this image has one account for them all to
share. So a VM is created with `ssh-keys` naming the account its image
was composed with. A key whose comment begins `google-ssh`, as Google's
tools write a temporary one, is skipped once the `expireOn` of the JSON
that follows has passed or cannot be read. Expiry is judged once, at
boot: a key admitted then admits the account until the next boot. Where
`enable-oslogin` is set, on the instance or, where that says nothing, on
its project, no key
is taken, as Google's own agent takes none; td does not implement OS
Login. A set `enable-oslogin` or `block-project-ssh-keys` counts as yes
unless it is empty or says `0`, `f`, `false`, `n` or `no` in any case,
so a misspelled one admits nobody.

A forge on GCE, a server whose volume carries `/var/lib/td/forge-key`,
asks for nothing and reports `TD-CLOUD-METADATA-SKIPPED forge`: its name
and keys are those td-infra composed it with, and whoever may edit its
project's metadata is not thereby its administrator. A `forge-key` that
is not root's alone to write fails the unit, which then changes nothing.

Whoever controls the metadata service can admit a key: on EC2, the
account that launched the instance with its key pair, which is fixed
for the instance's life, on Azure, whoever set the SSH keys the
VM was created with, which Azure's access control governs, and on GCE,
whoever may set the instance's metadata or, unless the instance blocks
it, the project's, at any time before a boot. A machine that is not
that cloud but whose firmware claims to be, and whose network answers
at 169.254.169.254, is one whose hypervisor or physical holder chose
that (`td-login/threat-model/assets-and-adversaries.md`).

The Azure, EC2 and GCE boots in `native-boot-server` share a provisioned
disk and a host identity. Each boot detects its provider through SMBIOS and
contacts a diskless peer at the provider's actual IPv4 addresses over a
private Ethernet link. On Azure the peer requires the IMDS metadata
header, serves the hostname and one key, then returns 404 for the
second key. At the wireserver address it requires the protocol version
and accepts the ready report only with the goal state's incarnation,
container and instance IDs. On EC2 it requires a token request followed
by token-bearing reads of the full hostname, key index and selected key.
On GCE it requires the flavor header, offers an expired key and keys for
two other users, and gives the account's key in the project's attribute.
The server must report the expected hostname's first label and one key,
the exact installed key digest, and Azure's ready incarnation. A client
logs in as the named account with both the baked key and the current
provider's key, verifies the host fingerprint and checks refusal of root
and an unrelated key. The peer protocol is in `td-cloud-fixture/DESIGN.md`.

Not yet: GCE's OS Login, its deprecated `sshKeys` attribute and a change
of its metadata while a machine runs, EC2's and Azure's user-data, EC2's
IPv6 endpoint and Xen instance types, whose DMI names `Xen`, Azure's
provisioning medium (`ovf-env.xml`), the wireserver's other reports
(extension and failure states), and a goal state that changes between
its GET and the report: a 410 then repeats the same report until the
deadline, where Azure's agent would read the goal state again.

## 11. Evicting a previous supervisor's services

PID 1 respawns td-svc unconditionally, so a td-svc that dies leaves its
services running — reparented to PID 1, which does not supervise them. The
replacement knows nothing about them and starts its own copies: two sshds on
one port, two greeters on one terminal. It is the same duplicate `abandon`
refuses to create (§4), reached by a different road, and the same trade
applies — **better one degraded service than a duplicate nobody owns**.

The fix is not adoption. Orphans are PID 1's children and td-svc cannot
`wait4` them, so **I4** ("stopped" needs the leader REAPED) is unreachable
for them by construction; emptying the containment is the most that can be
observed, and saying so when it cannot is the rest of the contract.

**The record.** `/run/td-svc/started`, one line per live service, `pid
starttime tty name`. `/run` is tmpfs, so a fresh boot has no file and nothing
to evict — the ordinary case, not a special one. It is written from the live
set on every spawn, whole, rather than appended to: an append-only record
grows without bound under a crash-looping service and this lives in RAM.
Rewriting also makes it self-cleaning, so no exit path has to remember to
remove an entry — a stale one is filtered on the way back in.

The writer borrows names from carried orphans and live services and
streams each line directly to the staging file through a fixed stack
buffer without allocating heap memory. If writing or renaming fails, the
staging file is removed, the previous record survives, and the next
spawn rewrites the whole snapshot. A failed write keeps a gated launch's
start gate closed.

Three things about what is in a line:

- **`starttime` is what makes this safe.** A pid alone is a promise the
  kernel does not keep: the recorded process may be gone and its number
  reissued to something td-svc must not touch. This file is a list of things
  the supervisor is about to KILL, so it carries the same `(pid, starttime)`
  identity check that closes the TERM→KILL reuse window (§4). Field 22 is set
  at fork and never changes, so a match means that process, not its number.
- **`tty` is recorded because it cannot be recovered.** The device a console
  unit actually got lived in the dead supervisor's memory, and the child never
  carries it — td-svc opens the console `O_NOCTTY`, so its field 7 is 0 for
  life. Re-deriving from `/proc` would narrow a console unit to its wrapper
  and leave the login tree `Containment::Console` exists to reach still
  running. Everything else in the line IS recoverable and is read fresh.
- **A service whose `starttime` could not be read is left out.** Recording a
  pid nothing can verify would hand the successor a number to kill on faith,
  which is the one thing this must never do. The cost is an orphan that
  outlives its supervisor; the alternative is signalling a stranger.

**A torn record is skipped line by line, never refused whole.** Refusing over
one bad line leaves every orphan it named running, which is the failure this
exists to prevent. Skipping is safe precisely because parsing is not the
check that matters: a line that parses still has to name a process that is
really there. Reader-side, a pid that is not positive is refused outright —
`0` and `-1` are the two `kill(2)` targets that mean something td-svc never
does, and the record is the one input here a foreign writer can shape.

**A missing leader is not an empty containment.** The dangerous shape is a
service that forks its children into its own process group and then dies: the
recorded pid is unfindable, but the group is exactly what `Containment` exists
to reach, and skipping the entry leaves those children running and starts a
second copy beside them. So a vanished leader is followed by a scan of its
containment — but only when the pid is WHOLLY ABSENT rather than reissued. A
process group keeps its id as long as a member lives, and nothing can create
group N without first holding pid N; with the number unused, members of group N
must be what is left of the recorded service. If it has been reissued that
argument collapses — the new holder may lead a new group N — and td-svc drops
the entry rather than guess. The scan must also have FOUND something: an
unreadable `/proc` must not turn into a teardown and a refused unit (I5).

**Identity is re-checked before the KILL, not only before the TERM.** The grace
period is long enough for the recorded process to exit, be reaped by PID 1, and
have its number reissued — and every containment but a console's is keyed off
that number. Escalating on the strength of a check that old is how this
mechanism would kill the stranger it was written to protect. A console keeps
its escalation because its device, not the pid, is what addresses it.

**Who may write the record is part of the design.** These lines name processes
td-svc signals as root, so writing them is choosing them. `/run/td-svc` is
created at 0700 by whichever of `control::bind` and the record reaches it
first, which since eviction runs before the socket is bound is usually the
record — hence not `create_dir_all`, whose `0777 & ~umask` would be world
writable under the umask PID 1 never sets. A record found in a directory that
fails that test is IGNORED rather than narrowed, for the reason `bind` already
gives: narrowing does not revoke a descriptor somebody already holds.

**Ctrl-Alt-Del is armed before the eviction, not after.** Until §9's sentinel
is in place the key combination is the kernel's own hard reset, and a boot that
can now spend `EVICT_GRACE + EVICT_SETTLE` killing orphans is exactly when
somebody reaches for it. Reading the I6 marker still comes first — it changes
no process, and arming depends on knowing whether this is a resume — but the
sentinel is armed before anything is signalled. It is this supervisor's child
and appears in no record, so the eviction that follows cannot touch it.

**Eviction runs first**, before anything starts.
Whatever the last instance left is running right now whichever way this boot
goes: if td-svc goes on to supervise, a second copy is the duplicate; if it
goes on to finish a teardown, an orphan holding `/var` is a mount that will
not come away. Orphans are signalled together and waited on together, so a
machine with eight wedged services is delayed once rather than eight times —
TERM, `EVICT_GRACE`, KILL, `EVICT_SETTLE`. Both bounds exist because this is
the boot path and **I5** forbids delaying a console indefinitely; the grace is
deliberately shorter than a unit's own `stop-timeout`, because an orphan has
already lost the supervisor a graceful exit would report to.

**A unit whose orphan survives is not started**, and is left `Failed` with no
`retry_at` — the one state `start_eligible` will not leave on its own, so
nothing brings the duplicate back on a timer, while an explicit `start` still
can once an operator has dealt with the copy that is there. An unreadable
`/proc` counts as surviving: **I3** says unreadable is an error, not an
emptiness, and not knowing whether the recorded process is there is not
permission to assume it is not.

This does not violate I5 when the refused unit is the console. A greeter that
survived eviction is still holding its terminal, so the machine is still
repairable from its own console — what it lacks is supervision, not a
console. Starting a second getty on that device would take the working one
away.

**An orphan that could not be cleared stays in the record.** Whole-file
rewriting would otherwise drop it on the next spawn, and the failure would
compound: this supervisor refuses to start the unit, then dies, and its
successor reads a clean file and starts the very duplicate the refusal was
protecting against. Only a process proven gone leaves the record, so the file
is never deleted — it is rewritten, and the difference is what the successor
inherits.

**The window this cannot close** is between `spawn` returning and the record
being written. A td-svc killed inside it leaves an orphan its successor never
hears about. It is unclosable rather than merely unclosed: the pid does not
exist to record until `spawn` returns.

`td-svc-test` proves this against the SHIPPED binary and not only in-crate: it
hand-writes a record naming a live process, starts td-svc on a table holding
that unit, and requires both that the process is gone and that the unit then
ran — the second half being what separates evicting from refusing everything.

## 12. Early OOM

`td-svc oom-watch` is the desktop's early OOM killer, run by the desktop
table's `oom-watch` daemon unit (`restart=always`, a leaf under
`/system`); the server has none. It is the same binary as the supervisor
but its own process, and reads no table. It sets its own `oom_score_adj`
to -1000 so the kernel's killer does not take it first.

The kernel's OOM killer acts only when an allocation cannot be met. With
compressed swap on (`zram`, `unsafe/td-init.md`) that comes long after
the desktop stopped answering, because pages leave for zram and return
at once while every task waits. So the watcher reads `/proc/meminfo` and
`/proc/pressure/memory` once a second and acts on either of two signs:

- **Pressure:** `full avg10`, a moving average over about ten seconds of
  the time every non-idle task was stalled on memory at once, at or above
  50% for 20 seconds by the clock while `MemAvailable` is under 20% of
  `MemTotal`. The system-wide figure also counts an application stalled
  at its own `memory.high` (`applications/resource-caps.md`), which is
  that throttle working, not the machine thrashing; on a machine with
  memory to spare it never triggers. One reading that is not both starts
  the clock again.
- **Floor:** `MemAvailable` under 5% of `MemTotal` and `SwapFree` under 5%
  of `SwapTotal` (or no swap at all), earlyoom's rule, for a spike that
  pressure has not yet caught. It acts at once.

A kernel without PSI (`/proc/pressure/memory` absent) is said once in the
log and leaves the floor alone in force; a failed read of `/proc/meminfo`
is said once and retried at the next poll, never fatal.

Either sign gathers every populated leaf (by `cgroup.events`) under a
workload delegation (`td-user-*`, `td-app-*`, `td-workload-*`,
`td-runtimes`) and ranks what one kill would end by what it holds:

- an instance leaf, which td-jail creates per application or workspace
  instance, by `anon` plus `shmem` from `memory.stat` plus
  `memory.swap.current` (absent on a kernel without swap, and then
  zero). Page cache the kernel can drop by itself is left out. It is
  killed whole by writing `1` to its `cgroup.kill`, as its
  `memory.oom.group` already asks of the kernel; td-jail's cleanup
  watcher, in the account's session leaf, then drains and removes it;
- a leaf named `session`, any account's, never whole: it holds the
  human's terminal and every `cgroup=session` unit (`terminal`, `fetchd`,
  `egressd`, `vm-guest`, `forge-worker`, `forge-reviewer`, `media-watch` and
  `td-jobs` for the human, `dmabuf-evidence` in its test boot, an
  application account's `mail-fetch`,
  `news-fetch` and `web-fetch`) and td-jail's stage 1 and cleanup
  watcher. A sandbox's sibling `builders` leaf has the same treatment
  because unrelated checks share it. In either case
  the candidate is its largest process alone,
  ranked by that process's `RssAnon`, `RssShmem` and `VmSwap`, since that
  is all its kill frees, and sent `SIGKILL` through `send_signal`. The
  process's start time is read first, then its `/proc/PID/cgroup` must
  name the leaf, then its figures, then its start time again, and again
  just before the signal: a listed pid that exited and was reused
  elsewhere is not judged as the session's. pid 1 and below are refused.
  A process with an `oom_score_adj` of -1000 is passed over, though
  nothing in td sets one there today.

The watcher streams complete pid lines from `cgroup.procs`, with room
for 32 bytes per decimal pid and no limit on the number of lines. It
reuses one buffer for polling and discovery. A 4 KiB read covers the
few flags in `cgroup.events` and the single number in
`memory.swap.current`. The larger tables of kernel counters, including
`memory.stat`, and individual procfs records get 64 KiB each. Every
read probes for EOF. An oversized record counts as unreadable, so a
prefix can never decide a kill.

The caller supplies storage for the scan. Paths under construction
use fixed buffers. The watcher admits growth of the leaf and victim
vectors, retained paths, process names and lossy status text through
`td-alloc`. It ranks in place, breaking ties by discovery order.

A refused reservation or a reported out-of-memory error during discovery
cancels the entire ranking before any kill. A failed enumeration of the
delegation root also cancels the scan. The watcher drops the candidates,
keeps vector capacity for reuse, reports the failure and waits the usual
settling interval before sampling again. Standard library directory
iteration and path handling can still allocate internally, as can the
post-selection signal and cgroup operations.

The largest goes first. No victim holding under 1% of `MemTotal` is
killed: memory held where the watcher does not look must not cost every
small workload in turn. A kill that fails moves on to the next candidate.
A victim that exited before its signal ends the action, since its
memory is already free. After each action it waits 15 seconds for what
was freed to show. Only a calm reading, `MemAvailable` back at 20% of
`MemTotal` or more, forgives: memory still scarce, pressured or not,
does not, so after three actions with no calm reading between them it
says so once and doubles the wait each time, up to four minutes.
"Nothing it may kill" is said once until a calm reading.

Never scanned: `/system`, where td-svc's own services run, the compositor,
td-authd, the bus, audio and the watcher among them, and
`/system/td-admin/build`, the administrator's source build
(`td-update/ADMIN.md`): a desktop short of memory during that build
loses workloads, not the build, and the floor on victim size and the
slowing above bound how many; and the hierarchy root, where PID 1 and
td-svc are. A cgroup the scan cannot read, most often one that went
away while it ran, or deeper than four levels under its delegation, is
passed over and counted in the log. The verdict, what was killed and
why, goes to the unit's log and the console.

Restart policies still apply to what it kills. A `restart=always`
session unit comes back on td-svc's backoff (§6), and `[firefox]`'s
`restart=on-failure` relaunches the browser, whose leaf the next action
may kill again if it is again the largest.

Known limits: the watcher is not locked in memory and allocates on its
kill path, so under the hardest thrash its own reads can stall; `mlockall`
would be a new syscall (`unsafe/td-svc.md`). Tmpfs charged to an instance leaf
counts toward it, though a file another cgroup holds open outlives its
kill; a session process counts only the shared memory it maps, so tmpfs
a session filled and unmapped is counted by no candidate.

`td-svc-model/src/pressure.rs` fixes the thresholds for every desktop.
It parses leaf population and membership, candidate process IDs and
per-process resident and swapped memory, borrowing the process name.
`oom.rs` supplies elapsed monotonic time and the sampled readings, then
performs the selected action and waits for the requested interval.

## Trusted-main administrator

The installed system runs `/bin/td-admin serve` as a root `stop=leaf` daemon
with `restart=always`, ordered after sysinit. Its supervised leaf owns the
nested Git, build and operation cgroups; it delegates none to the builder.
Requested replacement and shutdown drain the whole leaf. After an
unexpected leader exit, the new admin leader drains these subgroups itself
before accepting requests, since the supervisor preserves descendants. Completed admin
updates request the existing orderly reboot command by default;
`td-update/ADMIN.md` specifies their authorization and job lifetime.
