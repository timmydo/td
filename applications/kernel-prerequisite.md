# The kernel prerequisite

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

This section is first because it gates every other one.

`recipes/src/recipes/linux-x86-64.rs` resolves the kernel config in
**three** steps. The result must then equal the committed
`linux-x86-64.config` lock, line for line (`UPDATING.md`, "Kernel config
lock"):

1. **`allnoconfig`** answers `n` to every
   *prompted* symbol regardless of its `default`. A symbol whose prompt
   is guarded `if EXPERT` keeps its default instead, because
   `allnoconfig` turns `EXPERT` off and an invisible prompt cannot be
   answered.
2. **An explicit pin list** (the recipe's `CONFIG` table) forces symbols
   on or off by name.
3. **`olddefconfig`** then "takes defaults for newly-visible
   symbols" — the recipe's own words. This is the step that matters: a
   symbol invisible at step 1 because its dependency was off becomes
   visible once step 2 pins that dependency, and **olddefconfig takes its
   `default`, which may be `y`.**

So a symbol's final value is not "whatever allnoconfig said". Checked
against the pinned `linux-7.3.11` source and against the resolved config:

| symbol | Kconfig shape | unpinned |
|---|---|---|
| `NAMESPACES` | `bool "…" if EXPERT`, `default !EXPERT` | **y** — the menu is on |
| `MULTIUSER`, `SHMEM` | `bool "…" if EXPERT`, `default y` | **y** |
| `USER_NS` | `bool "User namespace"`, `default n` | **n** |
| `NET_NS` | prompted, `default y`, `depends on NET` | **y** — see below |
| `PID_NS`, `UTS_NS`, `TIME_NS` | prompted, `default y` | **n** |
| `IPC_NS` | prompted, `default y`; `depends on SYSVIPC \|\| POSIX_MQUEUE` | **n**, deps also off |
| `SECCOMP` | explicit `prompt` line above `def_bool y` | **n** |
| `SECCOMP_FILTER` | `def_bool y`; depends on `SECCOMP` **and `NET`** | **n** |
| `CGROUPS`, `FUSE_FS`, `INOTIFY_USER`, `SYSVIPC` | prompted | **n** |
| `OVERLAY_FS` | — | **n**, and the recipe *asserts* it stays off |
| sound (`CONFIG_SND*`) | — | **n**, nothing enabled |

**`NET_NS` is on even unpinned.** It is invisible at step 1 (`NET` is
off, so its prompt never appears), the pin list turns `CONFIG_NET=y` on
at `:569`, and step 3 then takes its `default y`. It arrives as a side
effect, which is why the pin list names it explicitly. It is the
mechanism to remember: **pinning a dependency can enable its
dependants.**

The target explicitly pins both `SYSVIPC` and its dependent `IPC_NS`.

Unpinned, `USER_NS` and `SECCOMP` are off, so `unshare(CLONE_NEWUSER)`
returns `EINVAL` and `seccomp(2)` returns `ENOSYS`. `SECCOMP` is the
subtle one: its explicit `prompt` line makes an otherwise-`def_bool y`
symbol answerable, so allnoconfig says no and no later step revisits it.
Note also that `SECCOMP_FILTER` depends on `NET` as well as `SECCOMP`,
which is satisfied but should be stated rather than discovered.

`SECCOMP`'s prompt is not `EXPERT`-gated like `NAMESPACES`', which would
leave it `y` under `EXPERT=n`. In the pinned `linux-7.3.11`,
`arch/Kconfig:664`:

```
config SECCOMP
	prompt "Enable seccomp to safely execute untrusted bytecode"
	def_bool y
	depends on HAVE_ARCH_SECCOMP
```

The `prompt` carries no `if`, so `allnoconfig` answers it `n` — unlike
`NAMESPACES`, whose prompt *is* `if EXPERT` and which is therefore on.
The difference between those two symbols is one `if` clause, and it is
the whole of why one needs a pin and the other does not; a reader who
checks only one of them will draw the wrong conclusion about the other.
`SECCOMP_FILTER` (`arch/Kconfig:681`) is `def_bool y` with **no** prompt,
so it cannot be pinned directly at all — it follows from `SECCOMP && NET
&& HAVE_ARCH_SECCOMP_FILTER`, which is step 3 doing exactly what this
section is about. The pin list must therefore name `SECCOMP`, not
`SECCOMP_FILTER`.

**Turning these on is a real argument rather than a formality, and the
maintainer approved it.** This is a distro that keeps legacy `KEXEC` off
expressly "to not widen the surface" and that reasons explicitly about
`SECURITY_DMESG_RESTRICT`. Unprivileged user namespaces have
historically been one of the largest local-privilege-escalation surfaces
in the kernel, and turning them on to run foreign binaries is exactly
the trade that deserves its own reviewed decision.

The boot oracle must detect a kernel that regresses `USER_NS` or
`SECCOMP`. `FUSE_FS` remains deferred until the Documents portal.

Consequences worth stating separately:

- **System V IPC** provides PostgreSQL shared memory. The target pins both
  `SYSVIPC` and `IPC_NS` so each workload can own its objects.
- **No FUSE ⇒ no Documents portal in its standard form**
  (`applications/portals.md`). The document store is a FUSE filesystem
  mounted at `$XDG_RUNTIME_DIR/doc`, and without FUSE that exact
  mechanism is unimplementable rather than merely unimplemented. The
  narrower claim is the correct one: what is foreclosed is the
  *fd-passing document store*, not every conceivable FileChooser, since
  a portal that returns a real path under a granted directory needs no
  filesystem of its own. `applications/portals.md` builds that one.
- **No inotify ⇒ GLib file monitoring degrades to polling.** Cheap to
  pin now, tedious to diagnose later.
- **Overlayfs is refused on purpose**, so `/app`+`/usr` composition is
  bind mounts. That is what bubblewrap does anyway; it just forecloses an
  alternative someone would otherwise reach for.

The pins, with `MEMFD_CREATE`/`EPOLL`/`FUTEX`-class symbols included
defensively in the recipe's existing style even though they are
EXPERT-gated and already on:

```
CONFIG_USER_NS=y  CONFIG_PID_NS=y  CONFIG_NET_NS=y  CONFIG_UTS_NS=y
CONFIG_SECCOMP=y                   # NOT SECCOMP_FILTER — see below
CONFIG_INOTIFY_USER=y
# audio (`applications/audio.md`), landing with td-audio rather than with the jail:
CONFIG_SOUND=y  CONFIG_SND=y  CONFIG_SND_PCM=y
CONFIG_SND_VIRTIO=y
CONFIG_SND_PCI=y  CONFIG_SND_HDA_INTEL=y  CONFIG_SND_HDA_GENERIC=y
#   SND_HDA_INTEL depends on PCI itself since 7.2, not on the SND_PCI
#   menu; SND_PCI stays pinned as that menu, not as the codec path's gate
#   NOT CONFIG_SND_HDA: SND_HDA_INTEL selects it and it has no prompt of
#   its own, so olddefconfig drops a line naming it and writing one would
#   read as a pin without being one
CONFIG_SND_ALOOP=y                 # explicit-only in-guest audio test oracle
# CONFIG_SND_PCM_OSS stays OFF — present in 7.3.11, deliberately refused (`applications/audio.md#the-wire-protocol`)
# resource caps (`applications/resource-caps.md`) — NOT deferred after all, see below:
CONFIG_CGROUPS=y  CONFIG_MEMCG=y  CONFIG_CGROUP_PIDS=y
CONFIG_CGROUP_SCHED=y  CONFIG_FAIR_GROUP_SCHED=y  CONFIG_CFS_BANDWIDTH=y
# CONFIG_RT_GROUP_SCHED is not set  # fair-scheduler bandwidth only
CONFIG_SYSVIPC=y  CONFIG_IPC_NS=y
# FUSE_FS deferred: lands with the Documents portal, not before
```

`CGROUPS` is not deferred on the grounds that "rlimits cover the first
need". They do not, and `applications/resource-caps.md` explains why:
rlimits are per-process and inherited, so a browser's content processes
multiply the cap rather than share it.

The functional namespace probe has two deliberately different homes.
`td-jail`'s own recipe test runs the target-static binary against the
build host as a policy smoke test. The authoritative image assertion is
the td-vmm boot oracle: as uid 1000 on the target kernel it creates the
complete user, mount, pid, UTS and isolated-network set, reads the
identity maps back, proves stage 2 is PID 1, uses exactly the one-capability
mount bridge, enters the fresh immutable root, clears and reads back every
capability set, installs and reads back no-new-privileges and the compiled
filter, reaps a filtered reparented descendant, and gates boot success on
`TD-JAIL-TRANSITION-OK`. A non-shipped target probe staged only into the td-vmm
fixture exercises the exact filter's errno and kill actions. A third leg then
proves `applications/testing.md` stage-1 teardown check on the same
kernel: it builds an instance through that same transition, SIGKILLs
stage 1, and gates boot success on `TD-JAIL-KILL-REAPS-OK` once PID 1
and a descendant it never spawned have both stopped executing — gone
from the host's `/proc`, or a zombie, which has exited and released all
it held. Both processes must have occupied a dedicated application
cgroup, and the marker is withheld until the production detached watcher
removes that leaf. Failure disables application launch with a named
diagnostic; it never silently selects a weaker sandbox.

The pins above are in `linux-x86-64.rs`, each held by the RESOLVED
config's lock rather than by the pin list; and the greeter carries a
kernel-capability farm that prints `TD-SANDBOX-KERNEL-OK` once the
RUNNING kernel has been observed to have every one that can be
witnessed from `/proc` — all of them but `MEMCG`, for the reason below.
The farm READS `/proc` and does not ISSUE `unshare(2)` or `seccomp(2)`.
Those two calls belong to the `unsafe/td-jail.md` surface, and a prober
elsewhere would be an `unsafe` surface outside the crate that owns it.

What the `/proc` reads DO cover, beyond the features themselves, is the
one class of failure a config guard structurally cannot see: a value.
Each namespace has a ucount ceiling in `/proc/sys/user/max_*_namespaces`
that a compiled-in namespace cannot survive being set to zero — the
feature is present, its `/proc/self/ns/` node is there, and `unshare`
returns `ENOSPC`. The boot oracle reads the user, PID, UTS, IPC and
network namespace ceilings.

The gap that leaves is narrow and worth stating precisely, because
"reads `/proc`" sounds much weaker than it is: procfs builds
`/proc/<pid>/ns/<kind>` from a table whose entries are `#ifdef`ed on
their namespace symbol, and writes `Seccomp:`/`Seccomp_filters:` into
`/proc/self/status` only under `CONFIG_SECCOMP`/`CONFIG_SECCOMP_FILTER`
— so those nodes exist *if and only if* the feature is compiled in. What
is unproven is the sysctl and LSM policy around the calls rather than
the features themselves, and `/proc/sys/user/max_user_namespaces` covers
the one sysctl that turns a compiled-in `USER_NS` into an `EPERM`. td's
kernel builds the LSM framework (`SECURITY`) only so securityfs
registers for the TPM event log (td-install/ENCRYPTION.md "Prediction");
it builds and orders no security module, so no LSM policy stands around
these calls.

**`SECCOMP_FILTER` must not be pinned.** It has no prompt at all, so
kconfig computes it from `SECCOMP && NET` and `olddefconfig` DROPS a
line naming it — leaving a pin list that reads like a guarantee nothing
made. It is guarded instead, which is the only place a derived symbol
can be observed. Resolving the pinned `linux-7.3.11` end to end confirms
it: with `SECCOMP` pinned and `SECCOMP_FILTER` absent from the list, the
resolved config carries `CONFIG_SECCOMP_FILTER=y`.

**IPC isolation.** The target kernel enables System V IPC for PostgreSQL.
After mounting fresh procfs in its PID namespace, td-jail stage 2 or the
builder reads `self/ns/ipc`, creates a private IPC namespace, and verifies
that the link changed before it executes any workload. Every network policy
uses the same IPC isolation. On older host kernels a missing link requires
proof that both SysV IPC and POSIX message queues are absent. Any other
failure stops the launch. `UNSAFE.md` specifies those witnesses.

**`MEMCG` needs a different runtime witness, and the reason is a trap
worth carrying into `applications/resource-caps.md`.** `/proc/cgroups`
is the obvious place to look for a controller, and it does not list
`memory` on this kernel even though `CONFIG_MEMCG=y`:
`proc_cgroupstats_show` skips any subsystem where
`cgroup1_subsys_absent()` holds — no v1 interface but a v2 one — and
memcg registers its `legacy_cftypes` under `#ifdef CONFIG_MEMCG_V1`,
which resolves to `n` here. The kernel says as much itself, once, on the
console: *"/proc/cgroups lists only v1 controllers, use
cgroup.controllers of root cgroup for v2 info"*. `pids` is listed
because it registers v1 files unconditionally, so the greeter also
asserts that legacy view — anchored on the `enabled` column, since
`cgroup_disable=pids` leaves the row and clears it, which is the one
failure no config guard can see.

The consequence for `applications/resource-caps.md` is that
**`cgroup.controllers` on a mounted cgroup2 is the interface that
answers whether the v2 `cpu`, `memory`, and `pids` controllers are
available**. The image asserts all three; the session leaf's CFS-only
`nr_periods` row in `cpu.stat` separately witnesses that bandwidth,
rather than only CPU accounting, is active.

---
