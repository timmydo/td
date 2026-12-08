# Applications on td

**Status: incremental implementation.** The milestone ladder records what has
landed; the remaining text is the normative design for running third-party
graphical applications (Firefox, darktable, GNOME apps) inside td's own Wayland
compositor: the package format, identity, confinement, permission model and
state contract, and the components that implement them — `td-jail`, `td-busd`,
`td-portal` and `td-audio`.

The one compatibility claim, deliberately narrow, which no commit message
may widen by accident:

> The curated Firefox package and its declared runtime ship in the image,
> launch without host `/usr` or host libraries, and commit a Wayland frame
> that `td-compositor` paints to the framebuffer.

That implies nothing about audio, printing, cameras, screencast, X11,
arbitrary document access, GPU acceleration, or any application beyond
the one named.

## The model — a curated hybrid

Applications are **built by td recipes**, not installed from an open
repository. A recipe either **seeds** from a prebuilt upstream artifact
pinned by URL and `sha256`, or builds from source; the two produce the
same kind of package and the choice is per application (§B.3).

That removes the network stack, the signature trust root and the repository
format from the **target**. There is no target-side OSTree client, GVariant
reader, OpenPGP verification, HTTP or TLS. §B.3.1 selects a bounded
control-plane reader for exact Flathub commit graphs. The pinned commit
checksum is the authority, as for the kernel tarball and Rust release; a
fresh upstream fetch additionally requires Flathub's signature on that
commit, verified by the control plane against a compiled signing key
(§B.3.1).

The cost is that the curated set is td's to maintain: a seed bump is a
pin review plus a rebuild, and no application td has not packaged can be
installed at all.

## Premises

Settled by the maintainer; these are premises, not conclusions.

1. **Packages ship in `/td/store` with the image**; only writable state
   lives in `~/.td/app`. A source-built application has no install
   step. A Flathub application the image declares (§W.9) is installed
   only when the session owner asks td-software: td-software asks root's
   fixed `application-cache` operation to fetch that reviewed,
   image-declared application into its own account's cache and its
   runtime into the runtime store, admitted under §W.9's rules, and that
   operation is the one installer. There
   is still no package repository, no mutable registry and no install
   of anything the image does not declare. Choosing which installed
   application to run needs no authority beyond the user's own
   launcher.
2. **The first application-capable `td-jail` carries seccomp**, as part
   of the same `UNSAFE.md` surface. The preceding skeleton and mount
   rungs launch no application; their public entry point fails closed.
3. **Portals are `td-busd` + `td-portal`**, outside the compositor
   process (§E).
4. **Per-app uids are the identity direction — v2, not v1.** An
   unprivileged process may write only an identity `uid_map`, so this
   needs `CAP_SETUID` in the parent namespace and therefore a privileged
   component. v1 runs applications at uid 1000 and records the identity,
   so the change is additive.
5. **GPU acceleration is required**, not eventual (§M).
6. **Resource caps are required** — *"I don't want firefox eating all my
   RAM"* (§P).
7. **Keep an open path to other architectures.** Every UAPI layout here
   is x86-64-specific and is marked as such.
8. **The kernel prerequisite (§0) and `UNSAFE.md` surfaces #9, #10 and
   #11 are approved.** Approving a surface approves its existence, not
   its contents: each still lands with its own `UNSAFE.md` section,
   value-pinned roster and confinement tests.

## Trust

A third-party application is a **third zone**. Zone one is the target
graph, built from pinned sources by the Debian build root's and the
upstream Rust toolchain's compilers, with imported Debian glibc/libgcc;
zone two is the host control plane;
zone three is a foreign prebuilt application, confined to one jail.

Zone three lives **in** `/td/store`, admitted by the §B.8 marker rather
than excluded by a layout. The marker's job is to keep the property that
matters while giving up the one that cannot be kept: a foreign payload is
never a tool, compilation or execution input to anything td builds, its
`PT_INTERP` is absent from the image root so it cannot be executed
outside a jail, and it is excluded from the provenance claim in a way a
closure query can check.

The claim that results is narrower than "the store contains no foreign
binary", and the narrowing is deliberate:

> td's target graph contains no foreign binary other than its
> declared build-tool and runtime trust roots, and no foreign APPLICATION binary is an
> input to anything td builds. A curated set of applications ships in
> the store as marked sandboxed-application outputs — foreign prebuilt
> payloads that bring their own root and libc, are consumed by nothing,
> and are reported as such. td RUNS them behind td-owned namespace,
> seccomp, D-Bus, portal and Wayland boundaries.

"Runs them behind" rather than "they execute only behind": §B.8 shows
that nothing prevents the bytes being executed another way, and a claim
this document cannot keep is worse than the weaker one it can.

The sandbox does not *make* an application trusted; it bounds what a
compromised one reaches.

## 0. The kernel prerequisite — the gate, now landed

This section is first because it gates every other one, and because it
was not visible from either design brief.

**Read the next few pages as the BASELINE this rung argued against, not
as the current kernel.** The pins below have landed, so the "today"
column of the table records what the kernel had before them and the
mechanism paragraphs explain how it got there — which is the part worth
keeping, since the same three-step resolution decides every future
symbol. What the kernel carries NOW is at the end of the section, under
the pin block.

`recipes/src/recipes/linux-x86-64.rs` resolves the kernel config in
**three** steps, and reading only the first is how an earlier draft of
this table got an answer wrong. The result must then equal the committed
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
against the pinned `linux-7.3.1` source and against the resolved config:

| symbol | Kconfig shape | before this rung |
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

**`NET_NS` was already on** before this rung, and the earlier draft of
this table said it was off. It is invisible at step 1 (`NET` is off, so
its prompt never appears), the pin list turns `CONFIG_NET=y` on at
`:569`, and step 3 then takes its `default y`. Nothing pinned `NET_NS` —
it arrived as a side effect, which is why this rung pins it explicitly.
That is one fewer symbol to argue for, and more importantly
it is the mechanism to remember: **pinning a dependency can enable its
dependants.**

The target explicitly pins both `SYSVIPC` and its dependent `IPC_NS`.

The conclusions this section exists for survive unchanged: `USER_NS` and
`SECCOMP` were genuinely off, so `unshare(CLONE_NEWUSER)` returned
`EINVAL` and `seccomp(2)` returned `ENOSYS` on the kernel that shipped
before this rung — which is what made it the gate. `SECCOMP` is the
subtle one: its explicit `prompt` line makes an otherwise-`def_bool y`
symbol answerable, so allnoconfig says no and no later step revisits it.
Note also that `SECCOMP_FILTER` depends on `NET` as well as `SECCOMP`,
which is satisfied but should be stated rather than discovered.

**That SECCOMP claim was challenged in review and it holds; the check is
recorded here so the next reader does not have to repeat it.** The
objection was that `SECCOMP`'s prompt is `EXPERT`-gated like
`NAMESPACES`', which would leave it `y` under `EXPERT=n` and make
milestone 1 unnecessary for seccomp. It is not gated. In the pinned
`linux-7.3.1`, `arch/Kconfig:664`:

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

**Milestone 1 is therefore a kernel-config landing, and it is a real
argument rather than a formality.** This is a distro that keeps legacy
`KEXEC` off expressly "to not widen the surface" and that reasons
explicitly about `SECURITY_DMESG_RESTRICT`. Unprivileged user namespaces
have historically been one of the largest local-privilege-escalation
surfaces in the kernel, and turning them on to run foreign binaries is
exactly the trade that deserves its own reviewed commit with its own
prose. If that argument fails, this design is dead and better to learn it
in one commit than in twenty.

**APPROVED by the maintainer, and LANDED.** The pin block below was a
landing to write rather than a case still to argue, and §J's first risk
retired with it.
The boot oracle must detect a kernel that regresses `USER_NS` or
`SECCOMP`. `FUSE_FS` remains deferred until the Documents portal.

Consequences worth stating separately:

- **System V IPC** provides PostgreSQL shared memory. The target pins both
  `SYSVIPC` and `IPC_NS` so each workload can own its objects.
- **No FUSE ⇒ no Documents portal in its standard form** (§E). The
  document store is a FUSE filesystem mounted at `$XDG_RUNTIME_DIR/doc`
  — not `/run/flatpak/doc`, which an earlier draft wrote — and without
  FUSE that exact mechanism is unimplementable rather than merely
  unimplemented. The narrower claim is the correct one: what is
  foreclosed is the *fd-passing document store*, not every conceivable
  FileChooser, since a portal that returns a real path under a granted
  directory needs no filesystem of its own. §E builds that one.
- **No inotify ⇒ GLib file monitoring degrades to polling.** Cheap to
  pin now, tedious to diagnose later.
- **Overlayfs is refused on purpose**, so `/app`+`/usr` composition is
  bind mounts. That is what bubblewrap does anyway; it just forecloses an
  alternative someone would otherwise reach for.
- **Before rungs 25–26 there was no sound of any kind** — not "no
  PipeWire", no ALSA and no `/dev/snd`. That was a statement about the
  shipped kernel, not a non-goal. The audio pins below and `td-audio` are
  now landed; §K specifies the path from those devices to a jailed app.
  An earlier draft said "audio is a non-goal" ten lines above its own
  `CONFIG_SND*` pins, which was left over from before §K existed.

The pins, with `MEMFD_CREATE`/`EPOLL`/`FUTEX`-class symbols included
defensively in the recipe's existing style even though they are
EXPERT-gated and already on. The namespace, resource and audio blocks
have all landed:

```
CONFIG_USER_NS=y  CONFIG_PID_NS=y  CONFIG_NET_NS=y  CONFIG_UTS_NS=y
CONFIG_SECCOMP=y                   # NOT SECCOMP_FILTER — see below
CONFIG_INOTIFY_USER=y
# audio (§K), landing with td-audio rather than with the jail:
CONFIG_SOUND=y  CONFIG_SND=y  CONFIG_SND_PCM=y
CONFIG_SND_PCI=y  CONFIG_SND_HDA_INTEL=y  CONFIG_SND_HDA_GENERIC=y
#   SND_HDA_INTEL depends on PCI itself since 7.2, not on the SND_PCI
#   menu; SND_PCI stays pinned as that menu, not as the codec path's gate
#   NOT CONFIG_SND_HDA: SND_HDA_INTEL selects it and it has no prompt of
#   its own, so olddefconfig drops a line naming it and writing one would
#   read as a pin without being one
CONFIG_SND_ALOOP=y                 # explicit-only in-guest audio test oracle
# CONFIG_SND_PCM_OSS stays OFF — present in 7.3.1, deliberately refused (§K.3)
# resource caps (§P) — NOT deferred after all, see below:
CONFIG_CGROUPS=y  CONFIG_MEMCG=y  CONFIG_CGROUP_PIDS=y
CONFIG_CGROUP_SCHED=y  CONFIG_FAIR_GROUP_SCHED=y  CONFIG_CFS_BANDWIDTH=y
# CONFIG_RT_GROUP_SCHED is not set  # fair-scheduler bandwidth only
CONFIG_SYSVIPC=y  CONFIG_IPC_NS=y
# FUSE_FS deferred: lands with the Documents portal, not before
```

An earlier draft deferred `CGROUPS` on the grounds that "rlimits cover
the first need". They do not, and §P explains why: rlimits are
per-process and inherited, so a browser's content processes multiply the
cap rather than share it. Since the kernel landing is one reviewed
commit either way, the cgroup symbols belong in it.

The functional namespace probe has two deliberately different homes.
`td-jail`'s own recipe test runs the target-static binary against the
build host as a policy smoke test. The authoritative image assertion is
the QEMU boot oracle: as uid 1000 on the target kernel it creates the
complete user, mount, pid, UTS and isolated-network set, reads the
identity maps back, proves stage 2 is PID 1, uses exactly the one-capability
mount bridge, enters the fresh immutable root, clears and reads back every
capability set, installs and reads back no-new-privileges and the compiled
filter, reaps a filtered reparented descendant, and gates boot success on
`TD-JAIL-TRANSITION-OK`. A non-shipped target probe staged only into the QEMU
fixture exercises the exact filter's errno and kill actions. A third leg then
proves §H item 12 on the same kernel: it builds an instance through that same
transition, SIGKILLs stage 1, and gates boot success on
`TD-JAIL-KILL-REAPS-OK` once PID 1 and a descendant it never spawned have both
stopped executing — gone from the host's `/proc`, or a zombie, which has
exited and released all it held. Both processes must have occupied a dedicated
application cgroup, and the marker is withheld until the production detached
watcher removes that leaf. Failure disables application launch with a named
diagnostic; it never silently selects a weaker sandbox.

**LANDED, in staged halves, and the split is worth reading before relying on
it.** The pins above are in
`linux-x86-64.rs`, each held by the RESOLVED config's lock rather
than by the pin list; and the greeter carries a kernel-capability
farm that prints `TD-SANDBOX-KERNEL-OK` once the RUNNING kernel has been
observed to have every one that can be witnessed from `/proc` — all of
them but `MEMCG`, for the reason below. What did NOT land in the kernel
rung is the wording above taken literally: the image oracle READS
`/proc` and does not ISSUE `unshare(2)` or `seccomp(2)`. Those two calls
are surface #9's, and inventing an earlier prober would have meant an
`unsafe` surface outside the crate that owns it. The functional
namespace assertion landed with rung 8; rung 9 adds the mount,
capability-bridge, pivot and readback assertion in `td-jail` and the
target-system QEMU oracle. Rung 10 adds final capability removal and the
orphan-reaping assertion. Rung 11 installs and reads back the compiled filter
and proves its behavior with an interpreter, build-host probe, and target QEMU
probe.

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

**`SECCOMP_FILTER` must not be pinned, and the block above said to pin
it.** That line contradicted this section's own prose eight paragraphs
up and is corrected. `SECCOMP_FILTER` has no prompt at all, so kconfig
computes it from `SECCOMP && NET` and `olddefconfig` DROPS a line naming
it — leaving a pin list that reads like a guarantee nothing made. It is
guarded instead, which is the only place a derived symbol can be
observed. Resolving the pinned `linux-7.3.1` end to end confirms it:
with `SECCOMP` pinned and `SECCOMP_FILTER` absent from the list, the
resolved config carries `CONFIG_SECCOMP_FILTER=y`.

**IPC isolation.** The target kernel enables System V IPC for PostgreSQL.
After mounting fresh procfs in its PID namespace, td-jail stage 2 or the
builder reads `self/ns/ipc`, creates a private IPC namespace, and verifies
that the link changed before it executes any workload. Every network policy
uses the same IPC isolation. On older host kernels a missing link requires
proof that both SysV IPC and POSIX message queues are absent. Any other
failure stops the launch. `UNSAFE.md` specifies those witnesses.

**`MEMCG` needed a different runtime witness, and the reason is a trap
worth carrying into §P.** `/proc/cgroups` is the obvious place to look
for a controller, and it does not list `memory` on this kernel even
though `CONFIG_MEMCG=y`: `proc_cgroupstats_show` skips any subsystem
where `cgroup1_subsys_absent()` holds — no v1 interface but a v2 one —
and memcg registers its `legacy_cftypes` under `#ifdef CONFIG_MEMCG_V1`,
which resolves to `n` here. The kernel says as much itself, once, on the
console: *"/proc/cgroups lists only v1 controllers, use cgroup.controllers
of root cgroup for v2 info"*. `pids` is listed because it registers v1
files unconditionally, so the greeter also asserts that legacy view — anchored on the
`enabled` column, since `cgroup_disable=pids` leaves the row and clears
it, which is the one failure no config guard can see.

The consequence for §P is that **`cgroup.controllers` on a mounted
cgroup2 is the interface that answers whether the v2 `cpu`, `memory`, and
`pids` controllers are available**. The resource-cap landings make all three
image assertions; the session leaf's CFS-only `nr_periods` row in `cpu.stat`
separately witnesses that bandwidth, rather than only CPU accounting, is
active. A first
draft of this rung probed `memory` in `/proc/cgroups` and would have
failed every boot; it was caught in review rather than in QEMU.

---

## A. Architecture and crate split

| crate | binary | deps | unsafe | role |
|---|---|---|---|---|
| `td-jail` | `/bin/td-jail`, plus one `argv[0]` symlink per application | none | surface **#9** | namespaces, mounts, capability drop, seccomp, PID-1 reaping, and resolving `argv[0]` to a spec |
| `td-busd` | `/bin/td-busd` | none | surface **#10** | the session D-Bus broker; SCM_RIGHTS forces the surface |
| `td-portal` | `/bin/td-portal` | none | surface **#12** | the activated desktop portal; the first static process serves Settings without a compositor connection (§E) |
| `td-audio` | `/bin/td-audio` | none | surface **#13** | the PulseAudio-protocol sound server (§K), running as its own `audio` uid |
| `td-login` | new `exec-as` subcommand (§A's Supervision — NOT an applet, so no `/bin/exec-as`) | none | no new syscalls | launch a literal argv as another uid without a shell |

There is no application-manager binary for the packages in the image.
With them there is no install, no uid allocation in v1, and no immutable
package input to generate at run time — the builder compiles the spec at
build time — so the work that would have justified one is either gone or
happens earlier. `/bin/td-software` manages only the Flathub caches of
§W.9 (td-software/DESIGN.md): it installs, checks, removes and deletes
the data of a declared Flathub application through root's
`application-cache` operation.

### A.0 The launcher

**td-authd's supervised launch execs `/bin/td-jail` with the application's
name as `argv[0]`, and td-jail looks that name up in the immutable
build-time application registry.** `/etc/td-applications.tsv` maps the
validated name to the exact content-addressed package path; `td-init`,
`td-util`, `td-login` and `td-sh` are all multicalls keyed on `argv[0]`;
this is a fifth.

**An application runs only as its own account, so only one the login
user runs has a `/bin` name.** td-authd starts a supervised application
after dropping to the UID the deployment assigned it (`application-start`,
td-authd/DESIGN.md), which is the identity its private home, account
cache, cgroup and bus registration belong to. Before any session, cgroup
or cache exists td-jail refuses a by-name launch whose effective UID is
not the one the application policy (the image's
`/etc/td-bus-applications.tsv` joined with the workload account ledger)
assigns that name, in one line: `td-jail: firefox runs only as its own
application account, not uid 1000; td starts it from the desktop, not
from a shell`. Stage 1 checks the same rule again as it resolves the
launch and as it selects the session's display. A `/bin/firefox` would
only reach that refusal, so a service-account application has no `/bin`
name; its unit, and for Firefox the compositor's card, start it through
td-authd. Mail and news likewise run as their own accounts, 65537 and
65538. The image check refuses a `/bin` entry for every application;
launcher cards ask root to start their units.

**`argv[0]` selects, it does not authenticate.** A caller controls
`argv[0]`, but a name the immutable policy does not assign to the caller's
own UID is refused, so the only launch it can select is its own
application's. The security property comes from the tables being in the
read-only image and from the entry point resolving the spec itself.

**But this `argv[0]` is an OPEN key, unlike the four multicalls above**,
and the difference is the whole of the resolver's obligation. `td-init`,
`td-util`, `td-login` and `td-sh` dispatch on closed compiled-in name
sets, where an unknown name is an error. Here any name is a lookup key
into the store, so **the resolver re-validates it** — bounded character
set, bounded length, no path separator, no `..`, no leading dash — before
it is used to build a path. The identity was validated once at build
(§A); that is the wrong place to rely on, because the string arriving
here did not come from there.

**Application names are a seventh applet farm and are registered as
one.** `bin_farms()` enumerates the six closed farms plus this open one,
and `applet_farms_are_disjoint_and_boot_names_stay_static` exists because
a name in two farms would pack conflicting symlinks for one applet. The
image check refuses a `/bin` entry for every application; the whole roster stays in the farm, so an
applet can neither take an application's name nor collide with one that
gains a link. Application names are a new, open-ended, recipe-authored class in
the same directory — authored by whoever packages an application — so
the guard covers them whether or not they are linked, or it goes stale
for exactly the class of name a non-td author picks. "A collision is a
merge conflict rather than a security event" (§A) was written about the application namespace alone and is not true of
its union with the applet farms.

**There is therefore no public `--spec <path>`.** Accepting a spec
pathname from an untrusted caller would let anyone hand `td-jail` a
handcrafted mount plan, which is the whole sandbox. Stage 1 resolves the
spec **by store path** from the table and reads it there; the stage-2
re-exec is internal, reached by a random synchronization token stage 1
sends over a descriptor, and is not a documented entry point. The token
detects a broken handoff; it is not launch authority, because the same
uid controls argv and can create its own namespaces. Stage 0's broker
registration supplies that authority before application launch is
enabled. No
per-instance copy of the spec is written and then re-read — that would
put a writable file back on the path this rule exists to keep immutable.

The registry names the package by its full path and the package's spec names
the runtime by its **full store path**, not by short
name, because td discovers closure edges by scanning output bytes for
store hashes (§B.8): a short name leaves the application→runtime edge
invisible to the closure query and to any future collector.

**Registration is the crate's own obligation, not a separate program's,
and it is split across the two stages the way §D describes.** Stage 0 opens
phase one — `{instance, app-id, permitted service names, owned bus names}`,
for an opaque one-shot token — before it unshares anything, because the pid
the record needs does not exist until after; stage 1 completes it with the
stage-2 pid it gets back from `Command::spawn`. §E rests `Unconfined` —
which grants full portal access — on the registry being complete by
construction, because nothing entered a jail without a registrar running
first. The registrar and the jail are now one binary and `/bin/td-jail` is a
documented entry point, so that premise has to be restated as an invariant
of the crate itself: **stage 1 refuses to proceed without the token stage 0
obtained**, and entering stage 1 without it is a refusal rather than an
unregistered jail. (An earlier draft called registration "stage 1's
obligation" flatly while §D and §E named stage 0, which are the two halves
of one protocol described as though they were rival answers.) The exposure
if it were not is bounded — an unregistered launcher is a uid-1000 process,
which is `Unconfined` anyway — but the argument that makes `Unconfined` a
positive result rather than a default is not.

**Not a shell script.** Directive 3 keeps shell out of these crates,
`/bin/sh` is td-sh, and a launcher composes the argv of the process the
whole sandbox is about — a quoting bug there is a confinement bug. The
symlink form is less code than a script, not more.

**What it launches is generated at build time.** The recipe declares identity,
runtime, entry, environment and typed permission defaults; the builder resolves
the runtime and compiles those values into `spec` beside the payload. The spec
`td-jail` parses is therefore trusted, immutable input. Machine-specific grant
sources and mount targets are still resolved at launch, but the package cannot
author a replacement plan.

**Nothing else moves in.** In particular `td-jail` never extracts an
archive: on a host (§X) the package is materialized by `td-builder` in
the control plane, which already has that code. A NAR reader inside the
crate that holds surface #9 would be exactly the parser-and-filesystem
bookkeeping this split exists to keep out.

**`td-jail` is a separate binary from anything that manages packages**
because `unsafe` belongs in the smallest binary that can hold it: the
sandbox is the security boundary and the thing an auditor must read
whole. That argument survives the manager's disappearance — there is now
simply nothing else to separate it *from*, and the resolver that joined
it is a few dozen lines over immutable input.

### Supervision

`td-svc` has no `user=` field. Literal human-user commands invoke
**`td-login exec-primary -- PROGRAM ARGS`** with literal arguments,
including the initial terminal, its readiness probe and workspace
selection. It resolves the validated UID/GID-1000 account at runtime and
uses the existing credential switch and readback. For the initial
terminal, `PROGRAM` is `/bin/env`, which sets the control socket before
executing td-term. Named service identities use `exec-service-as`:

```ini
[busd]
type=daemon
cgroup=service
exec=/bin/td-login exec-service-as tdb1000 -- /bin/td-busd run-session
after=seat
requires=seat,td-firstboot
ready=/bin/td-login exec-primary -- /bin/td-busd probe /run/td-bus/1000/bus
ready-timeout=30
restart=always

[portal-files]
type=oneshot
exec=/bin/td-authd prepare-portal-files
after=td-firstboot
requires=td-firstboot
timeout=30

[firefox-handoff]
type=oneshot
exec=/bin/td-authd prepare-portal-handoff
after=td-firstboot
requires=td-firstboot
timeout=30

[portal]
type=daemon
exec=/bin/td-portal supervise --bus /run/td-bus/1000/bus \
     --settings /etc/td-portal-settings
after=busd,portal-files,firefox-handoff
requires=busd
ready=/bin/td-login exec-primary -- /bin/td-portal probe \
      --bus /run/td-bus/1000/bus --settings /etc/td-portal-settings
ready-timeout=30
restart=always

[portal-evidence]
type=oneshot
exec=/bin/td-login exec-primary -- /bin/td-portal probe \
     --bus /run/td-bus/1000/bus --settings /etc/td-portal-settings
after=portal
requires=portal
timeout=30
log=/var/log/svc/td-portal-evidence.log
console=yes
```

The image's concrete table additionally orders `portal-evidence` after the
QEMU-only TLS setup one-shot (without requiring it), as it orders every
exact-line evidence unit. On its failure path that one-shot still writes to
the shared console without line framing (`set -eu`'s shell diagnostics,
td-netd or td-test-https errors); waiting for it to settle lets td-svc's
single-write `portal-evidence:` prefix remain an exact attributable line.
The edges stay until QEMU evidence shows they can go. This edge does not
couple portal health to TLS.

`busd` needs its broker-owned `/run/td-bus/1000` runtime, published by
firstboot after durable identity enrollment. Settings and the denied
Background request need that bus and the immutable settings file; UI
portals also use the private compositor socket. Both daemons use
`restart=always`, so td-svc's backoff bounds crash loops.

The broker requires successful seat setup and firstboot enrollment.
`requires=` supplies ordering as well as the success condition; the
explicit `after=seat` remains part of the unit table. Missing or altered
runtime state refuses startup. Requiring the seat also prevents reporting
a healthy session bus when seat setup failed; this is a session-health
dependency, independent of who creates the runtime. `/etc/bootsuccess`
probes the running
broker as the human UID and prints the marker the image oracle requires;
§D states the exact endpoint-evidence boundary.

**The Settings/Request `[portal]` and `[portal-evidence]` units have now
LANDED.** The root supervisor prepares one broker activation capability
and starts one literal `td-login exec-service-as tdp1000 --
/bin/td-portal run ...` direct child while retaining its own bus
connection. The child activates that capability before claiming
`org.freedesktop.portal.Desktop`. Readiness is a separate uid-1000
client performing live `Properties.Get(version)`, synchronous
`Settings.ReadAll`, a pre-subscribed `Background.RequestBackground`
whose caller-derived handle receives a directed denial
`Request.Response`, and the §H item 14 checks that each unsupported
portal is unpublished and refuses; td-svc discards readiness output, so
`portal-evidence` repeats the same bounded exchanges through its
captured service log and `console=yes` for QEMU. Readiness therefore
depends on those five portals staying unimplemented: whoever implements
one must drop it from the probe's roster in the same change, or the
daemon never comes ready. Firefox is ordered after `portal` but does not
`require` it, and neither portal unit is a dependency of `bootsuccess`:
a user-service failure is evidence failure, not authority to reject an
otherwise healthy deployment.

**`exec-as` has LANDED** (rung 2), with three details this sketch did not
settle. It is a SUBCOMMAND rather than an applet — `td-login exec-as`,
never a `/bin/exec-as` symlink — for the reason `verify-credentials` is
one: the units above spell it out in full and never invoke it by
basename, so a symlink would put an unaccounted name in `/bin`, and this
particular name is one a reader could mistake for a general-purpose "run
this as anyone". The `--` is REQUIRED, which is the whole parser: with no
options of its own, a mandatory separator removes the only ambiguity
available and keeps a later option from colliding with an argument that
already works. And the environment is EMPTIED — not merely a login
session's fresh one, which keeps `TERM`, but the five identity variables
and nothing else. A supervised daemon's environment should be a property of
its unit and td-svc has no `env=` key to make it one, so anything
carried across makes what a daemon sees a function of the boot path;
`TERM` is the case that proves the rule rather than an exception to it,
since a process with no terminal has no use for one and its value
changes program output between boots. That is why the units above pass
every path as an explicit argument, and adding a variable is a
unit-level key rather than a flag on `exec-as`.

**No setuid helper and no new root daemon of its own.** One dependency
is not this design's: `td-authd` (§L.1), for elevation and the identity
transition per-app UIDs use. Root on this image is ordinary rather than
exceptional — `build_td_svc_conf` already runs several root oneshots and
root daemons — so the claim worth making is the narrow one: **nothing
here is more privileged than its caller**, no setuid binary exists, and
the runtime path is unprivileged end to end.

### Process tree

```
td-svc
└─ td-authd application-start              root, then one exec chain through
   = td-jail, argv[0] firefox              td-login exec-service-as to
                                           uid 65536, host pid ns; leads
                                           the unit's process group and
                                           waits there;
   └─ td-jail [stage 1]                    parent-death bound; detached from
      │                                    an ambient terminal, or kept in a
      │                                    proved no-terminal supervisor group,
      │                                    before argv[0] resolves
      │                                    the store spec (§A.0), writes the
      │                                    instance dir + /.flatpak-info and
      │                                    registers with td-busd;
      │                                    single-threaded;
      │                                    unshare(NEWUSER|NEWNS|NEWPID|
      │                                    NEWUTS[|NEWNET]);
      │                                    setgroups=deny, then uid_map
      │                                    and gid_map "1000 65536 1";
      │                                    prepare root + loopback; carry
      │                                    only ambient CAP_SYS_ADMIN;
      │                                    drop/read bounding set
      └─ td-jail [stage 2] <token>         PID 1 of the new pid ns;
         │                                 exact caps + CapBnd=0; pivot;
         │                                 fresh proc + dev/tmp; drop/read caps;
         │                                 NO_NEW_PRIVS, seccomp,
         │                                 readback, then spawn and reap
         └─ firefox                        PID 2; interpreter is the
            └─ content processes           RUNTIME's ld.so
```

**The launch parent closes the inherited-terminal boundary without escaping an
existing supervisor boundary.** `setsid(2)` fails for a process-group leader,
so the process selected by its `argv[0]` cannot safely issue it itself. It
spawns a child that cannot yet be that leader, passes its own pid, and waits.
The child first sets `PR_SET_PDEATHSIG=SIGKILL`, proves that exact parent through
procfs, then reads its containment before it resolves authority or creates
application state. A child with non-terminal stdin already in a no-terminal process group
led by that exact parent stays there and reads the group back; this is the dedicated group
td-svc records and later drains. Every other child creates and reads back a new
session with no controlling terminal. Killing the waiting launcher therefore
kills stage 1; the existing proof pipe then kills stage 2, and the independent
cgroup watcher drains the leaf. A containment snapshot predating the launch
cannot name its later-born child. A console snapshot in the brief
pre-detachment window can later kill stage 1, but it cannot name the still
later cleanup watcher, so the same parent-death and leaf-drain path holds.

**The two-stage re-exec is the answer to `pre_exec`.** A target crate has
one scoped `unsafe` allow, in `sys.rs`, and `CommandExt::pre_exec` is
itself an `unsafe fn` — calling it from the module that spawns would need
a *second* allow, which every `UNSAFE.md` confinement test counts and
refuses. So the process boundary is the fork instead: stage 1 unshares in
its own still-single-threaded `main` (`CLONE_NEWUSER` requires a
single-threaded process, so stage 1 spawns no thread before it), and the
first child it spawns through safe `Command` lands as PID 1 of the new
pid namespace with the prepared mount namespace inherited. Rung 8 proves
the default nonzero-identity exec strips every effective capability.
Rung 9 deliberately replaces that default for the real jail: stage 1
puts only `CAP_SYS_ADMIN` in the inheritable and ambient sets, drops and
reads back every bounding-set bit while `CAP_SETPCAP` is still effective,
then execs. Stage 2 reads back that exact one-capability state plus an
empty bounding set, mounts the procfs for the PID namespace it actually
inhabits, pivots, and detaches the old root. That order is load-bearing:
an unprivileged user namespace may mount procfs only while another procfs
is fully visible in its mount tree (`mount_too_revealing`), so mounting
after detaching the old root fails `EPERM`. Rung 10 clears and reads back
ambient, effective, permitted and inheritable, then exercises `wait4(-1)`
with a zero-capability internal child that leaves an orphan for PID 1.
`NO_NEW_PRIVS`, seccomp, application spawn, and survivor termination
remain later steps. Application launch stays disabled across all three
intermediate states.

**Stage 2 does not exec the app over itself.** A PID 1 that is Firefox
reaps only its own children, and orphaned grandchildren pile up as
zombies — so stage 2 stays resident as an init: spawn, `wait4(-1)` until
the app exits, preserve the status, give survivors two seconds after
namespace-wide `SIGTERM`, then force and reap them for at most two more
seconds with repeated namespace-wide `SIGKILL`. `wait4(2)` and `kill(2)`
are on surface #9 for it; PID-namespace teardown is the final hard stop.
The four seconds bound PID 1's userspace polling, not a task's exit from an
uninterruptible kernel sleep. An entry that backgrounds work and exits does
not transfer lifecycle ownership: those descendants enter survivor cleanup.

A draft called that "~40 lines" and used the number to argue the crate
holding surface #9 stays auditable. It does not survive §D: stage 2 also
opens the per-instance activation listener, validates a requested name
against the predeclared set, and spawns a literal `Exec=` argv — an
accept loop, a validator and a spawner. §P adds the cgroup move and §A
the watcher thread. Call it what it is: **a small supervisor, and the
second-most security-relevant loop in the crate after the mount plan.**
The listener's socket has to be created BEFORE step 15, in a directory
the broker can name and the jail does not mount, since `pivot_root` plus
`MNT_DETACH` leaves stage 2 unable to reach anything it did not already
hold — a descriptor, again, rather than a path.

**`PR_SET_PDEATHSIG` needs a liveness check that works in a new PID
namespace**, and the two usual ones do not: stage 2 is PID 1 of a fresh
namespace, so its parent is invisible and `getppid(2)` and
`/proc/self/stat`'s fourth field both return 0 whether or not stage 1
lives. The mechanism that works needs no syscall: **stage 1 holds the
write end of a pipe** and stage 2 the read end. If stage 1 dies the write
end closes and stage 2's read returns EOF; if stage 1 lives the read
blocks. Stage 1 maps the read end onto stage 2's stdin with `Stdio`; an
ordinary `Command` performs an exec and the anonymous pipe is
close-on-exec by default, so merely leaving its original descriptor open
would lose the proof. Stage 2 consumes the fixed-size proof before stdin is
replaced by the application's declared stream in the mount-plan rung.

**The read is on a WATCHER THREAD, and that is what makes it a check
rather than a deadlock** — a draft had stage 2 read inline to close the
`PR_SET_PDEATHSIG` race, which in the healthy case is a process that
blocks forever having launched nothing. A thread blocked on that read
answers the question the right way round: it does not ask "is my parent
alive", it waits to be told it is not, and tears the instance down when
the answer arrives. The race closes for free, since a parent that died
before the read makes EOF immediate rather than late. The thread is
created AFTER step 18 installs the filter, so it inherits it — a thread
made before would need `SECCOMP_FILTER_FLAG_TSYNC`, which is a flag to
get wrong for no gain — and after step 19's readback, so nothing runs
under an unverified filter. It is also why stage 1 must be the
single-threaded one: `CLONE_NEWUSER` refuses a multi-threaded caller,
and this thread lives on the other side of the unshare.

That pipe runs INWARD only, which an earlier draft got wrong by saying it
"doubles as the channel stage 1 uses to report stage 2's pid outward": a
pipe whose read end is held by stage 2 cannot carry anything to the
broker. Nothing needs it to. **Stage 1 completes the registration on its
own broker connection** (§D), with the pid `Command::spawn` just handed
it — and that pid is already expressed in the broker's namespace, because
`unshare(CLONE_NEWPID)` does not move the CALLER: stage 1 stays in the
outer pid namespace and only its first child lands as PID 1 of the new
one. That is why stage 2 is the child rather than stage 1 re-execing
itself, and it is worth stating because the natural reading — that a
process which unshared a pid namespace is in it — makes the reported pid
look unusable when it is exactly right.


### Application identity — short names, not reverse DNS

**An application's td identity is a short flat name: `firefox`,
`darktable`.** Not `org.mozilla.firefox`.

Reverse-DNS identifiers are a collision-avoidance convention for a
*decentralized* namespace — they are not an authentication mechanism, and
nothing verifies that whoever published `org.mozilla.firefox` controls
`mozilla.org`. td's set is curated: a reviewed list in this repository,
every entry a recipe, and a collision is a merge conflict. Paying
reverse-DNS's cost in every path, argv, directory name and diagnostic
buys nothing back.

The name is the identity everywhere td owns the namespace: the launcher
symlink, the store path, the per-app uid allocation, the permission file,
the state directory, the D-Bus `td.AppId` credential, the cgroup, and the
launcher table. Its build-time language has **LANDED**: 1–32 ASCII bytes,
each an alphanumeric, `.`, `_` or `-`, with no leading dash and no `..`.
The single name `.` is also refused. Stock application identities must
also fit the principal registry: lowercase-first, lowercase letters,
digits, dots, underscores and hyphens, within that 32-byte limit and
without `..`. Generic host/test Register retains the broader language.
That is the `td-login` account language
narrowed for an open path key, and it excludes path separators without a
second rule. Runtime package names use the same language. The later launcher
resolver still re-validates its caller-controlled `argv[0]`; build-time
validation is not authentication.

**Foreign applications still announce reverse DNS on wires td does not
own**, so each manifest records at most one such string as its optional
**alias**, used only where a foreign protocol demands one: matching a toplevel
to its launcher
entry, scoping bus-name policy, resolving a `.desktop` reference. The
alias never becomes the identity, and an application with no alias is
ordinary rather than special.
The alias names the package on a foreign application protocol; additional
well-known bus names are permissions, not package identities.

`/.flatpak-info` and `FLATPAK_ID` keep their upstream spelling for one
reason: **the application reads them.** GIO decides whether to route
through portals by looking for that exact path, so a repackaged binary
that does not find it will try to open files directly and fail
confusingly. It is a compatibility surface td writes, not a name td uses.

### Launcher integration

**The image-side contract has LANDED.** Each application recipe supplies a
typed display name and bounded list of search terms. The outer builder binds
the final recipe identity and writes one canonical
`exports/launcher.tsv` row as builder-authenticated metadata:

```
name<TAB>display-name<TAB>space-separated-search-terms
```

Names keep §A's 32-byte application grammar. A display name is 1–128 UTF-8
bytes with no control character or edge whitespace. There are at most 32
distinct search terms, each 1–64 UTF-8 bytes with no control or whitespace.
An export is at most 4 KiB. Unknown JSON fields, duplicate keys and every
noncanonical TSV form are refused.

The native `compileApplicationTables` recipe step takes a literal expected
application identity plus package and paired runtime paths named through its
typed data channel. The expected identity is separate from the catalog key and
must equal the builder-authenticated recipe name. The compiler refuses symlinks
in each metadata path,
parses the canonical manifest, spec and export, and requires all three
identities to agree. The package itself and the exact runtime named by its spec
must both be declared payloads, and the spec's exact runtime must equal the
runtime paired with that package; a Flathub application's runtime is instead
its declared runtime ref (§W.9), which no build stages. It then emits two sorted, duplicate-free
immutable files:

- `/etc/td-launcher.tsv` keeps the three columns above for the compositor
  and adds a fourth, the app id the application's windows announce
  (`xdg_toplevel.set_app_id`), one to 128 ASCII letters, digits, `.`, `_`
  and `-`: the manifest's alias, the foreign id §A keeps for matching a
  toplevel, or for an application with none its entry's file name, which
  a td-ui program gives its window (`td-mail`, `td-news`). No two rows
  share an app id, an alias longer than 128 bytes or outside that
  alphabet is refused here, and a Flathub declaration's alias must be
  its app ref's id, which its windows announce;
- `/etc/td-applications.tsv` carries `name<TAB>exact-package-store-path` for
  `td-jail`'s resolver.

Each table admits at most 256 applications and 1 MiB. Keeping the path out of
the presentation table gives each reader only its own input and closes the
previous design gap where a three-column row gave `td-jail` no way to locate a
content-addressed package. The image now selects Firefox into both tables.
A service-account application's every launch is td-authd's supervised
start, which execs td-jail under the application's name (§A.0). The
compositor's card is table-driven (td-compositor/DESIGN.md, the launcher): it
reads `/etc/td-launcher.tsv` once at startup, shows each application root's
installed set says is installed (td-authd/DESIGN.md, request `23`), activates
a mapped toplevel whose own app id is the row's fourth column or asks root to
start the application's unit by name (`0d NAME`), and never executes td-jail
itself.

An image selection names the authenticated application identity plus its
package catalog key and runtime catalog key. The latter two are data inputs.
`StageRuntimeClosure` follows the exact runtime path embedded in the
spec and refuses it unless that runtime was declared; shared runtime roots are
deduplicated. Only application package roots feed `compileApplicationTables`.

Launcher names are checked at build against every `/bin` provider, including
the six closed applet farms and direct links such as `rg` and `td-netd`.
`applet_farms_are_disjoint_and_boot_names_stay_static` includes the open
application farm and refuses a second provider of a name, and a foreign
package must not be able to claim `sh`.

**The compositor never executes an upstream `Desktop Entry` `Exec=`
line.** Field codes are parsed only to learn file-forwarding intent;
shell syntax, command substitution, environment assignments and arbitrary
executable paths are refused. A `.desktop` file is foreign data in zone
three, and treating it as a command line would hand zone three an argv in
zone one.


## B. Packages

### B.1 Where packages live — `/td/store`, shipped with the image

Application packages are recipe outputs in `/td/store`, marked as
sandboxed applications (§B.8), delivered by the deployment. Only writable
state lives in `~/.td/app` (§B.4).

The reason is delivery, and it is worth one paragraph because it is the
constraint a later reader will try to relax. `/td/store` is inside
`root.erofs` — a read-only image staged at build time — so nothing can be
added to it on a running machine. That argues for a separate writable
tier, and a tier needs packages *delivered* to it: `system-x86-64.rs`
ships no `td-builder` and no toolchain, so a booted machine cannot build
one; §B.6 refuses a target-side fetcher; §Z refuses anything td would
have to serve. The deployment bundle is the only delivery td has
(§W.2), so packages ride it.

**The costs are real and are accepted rather than mitigated:**

- an application update is a whole-system deployment, so a browser point
  release ships the kernel and userland and spends a reboot;
- rolling an application back rolls the system back with it, which can
  undo an unrelated security fix;
- the boot-attempt counter does **not** cover application execution: the
  confined Firefox launch is independent QEMU evidence, so broken application code
  or mutable application state cannot roll back the whole deployment;
- every account on the machine gets the same set of applications, and
  two accounts can no longer disagree about a browser version;
- the image carries every packaged application and runtime.

**Three size constants bound this today, and large applications still owe a
reviewed capacity landing**:

| constant | today | capacity consequence |
|---|---|---|
| `td-boot/src/protocol.rs`'s `MIN_VOLUME_BYTES` | 5 GiB | three deployment-sized copies are transiently live during publish. The profiling policy permits 128 MiB of debug companions in each copy. The floor retains its existing capacity; actual non-debug payloads and Btrfs metadata plus `@var` must also fit. `td-install` enforces this as an admission floor, not a promise that every deployment fits; a larger update can still fail with `ENOSPC` while staging, before selectors change |
| the QEMU oracle's `PERSISTENT_VOLUME_BYTES` / headroom | 14.375 GiB / 1 GiB, `copies = 3` | reserves 384 MiB for three ceiling-sized debug trees, nine GiB for three non-debug deployment copies, four GiB for application caches, and one GiB of Btrfs/headroom. The oracle separately asserts that this remains at or above target admission's 5 GiB floor |
| `ESP_BYTES` | 512 MiB | **not** a problem — the ESP carries kernel and initramfs only. Named here because a reader would otherwise assume it is the partition that grows |

The disk cost is therefore **2× the browser permanently and 3× across an
update** — `current` and `previous` are what a machine retains, and the
third exists only between installing a new deployment and retiring the
old one. A draft said "3×, permanently" and that overstated the steady
state while understating nothing: it is the transient peak that has to
fit, so `MIN_VOLUME_BYTES` is still sized for three. Both numbers belong
beside the reboot in any honest accounting of this decision.

Updating one package without a deployment is the intended sequel, and
§W.2 specifies it. What that needs is a writable package root and a
pointer; what it does *not* have yet is the authority to write a system
location, which is `td-authd`'s (§L.1) and is the honest gap.

**What store placement buys back**, beside deleting the delivery
problem: a package is root-owned inside a read-only image admitted by a
deployment manifest, so it is not writable by the uid that runs it; the tier
has the store's hashing and its collector rather than needing its own;
and a runtime is shared by every account instead of copied per home.

### B.2 What a package is

```
/td/store/<hash>-firefox-141.0/
  manifest            the td-owned declaration (below)
  spec                the builder-compiled jail input (§A.0)
  files/              becomes /app inside the jail
  exports/            launcher entry, icons, mime associations
```

The first seed is still deliberately not shipped or launchable: rung 7 has now
added its authenticated launcher export and the empty image tables, but the jail
does not exist yet. Putting it in the image before that boundary lands would
make an ordinary unconfined package path look like an application path.

**`manifest` and `spec` are two files with two jobs**, and keeping them
apart matters because they have different readers. The manifest is the
*declaration* — what this package is, written for a human and for the
recipe checks. The spec is the immutable compiler output derived from it at
build time — effective environment, typed grants/defaults, the entry point,
and the runtime's full store path, or for a Flathub application its declared
refs (§W.9). It is the only package metadata `td-jail`
parses; the jail resolves grants into the machine-specific mount plan later.

The manifest is td's own format — a small keyfile in the shape
`td-svc.conf` already uses, so the distribution has one config grammar
rather than two:

```
name=firefox                    the identity (§A)
version=141.0
alias=org.mozilla.firefox       what it calls itself on foreign wires
runtime=freedesktop-sdk-24.08   the runtime package it needs
entry=/app/bin/firefox
provenance=foreign              or `source`
```

**That format and its recipe-side generator have LANDED.** The file is at
most 16 KiB, UTF-8 with a trailing LF, and contains no CR or NUL. Blank
lines, `#` comment lines and layout whitespace around keys and values are
accepted and canonicalized away. The six declaration keys above are the
whole root vocabulary: `name`, `version`, `runtime`, `entry` and
`provenance` are required exactly once, `alias` is optional, and an unknown
or duplicate key is a refusal. Provenance has exactly the two spellings
shown. An alias has at least three non-empty reverse-DNS components; the
entry is an absolute child of `/app/`, with no empty, `.` or `..` component.

The manifest's only section is optional `[Environment]`. Its keys are bounded POSIX
environment names, its values are bounded single-line strings, duplicates
are refused, and at most 128 entries are admitted. The canonical writer
sorts them, so recipe construction order cannot change a package hash.
Those entries are immutable package content, not process environment. The
landed spec compiler refuses every package-authored `LD_*` loader-control
name, including `LD_PRELOAD`, `LD_AUDIT` and `LD_LIBRARY_PATH`, and constructs
the jailed environment from its own fixed base before the remaining entries
apply. A reviewed exact application/runtime policy may add one builder-owned
`LD_LIBRARY_PATH`; the spec parser requires that value exactly and refuses it
for every unreviewed pair. The manifest validator already reserves td's own
`TD_*` namespace.
`td_recipe::application::ApplicationDeclaration` carries only the authored
runtime, entry, optional alias and environment. `Recipe::application` attaches
that declaration to the package; it has no fields for identity, version or
provenance. The derivation assembler takes those three answers from the final
recipe JSON and **derives** provenance from its source-pin mark, then renders
the canonical manifest into the outer build contract; it is not passed into the
package PID namespace. An application declaration that contains a direct
`payload_inputs` edge is foreign too: containment deliberately does not taint an
image recipe, but it cannot make the contained application's own manifest claim
`source`. This provenance is deliberately an answer about the recipe's direct
staging, not its transitive runtime closure; the landed store-level closure
query answers that separate question. A package whose runtime is its declared
Flathub ref (§W.9) is foreign as well: its application and runtime bytes come
from Flathub though no payload edge says so.

`Recipe::application_launcher` separately carries the typed display name and
search terms. The derivation assembler binds the final recipe name into its TSV
row. Keeping presentation out of the manifest preserves the manifest's package
identity job, while making `exports/launcher.tsv` builder-authenticated rather
than a command-authored claim from a foreign package.

**The canonical compiled spec has LANDED.** It is a builder-owned keyfile of at
most 48 KiB, not an authored compatibility grammar:

```ini
format=1
name=ripgrep-seed
runtime=/td/store/<hash>-empty-runtime-1
entry=/app/bin/rg

[Environment]
HOME=/home/td
PATH=/app/bin:/usr/bin
...
```

The permission policy sections follow in the same file without a second
`format` key. `Recipe::application_permissions` supplies typed immutable
defaults; an application without that policy, or a policy without an
application, is refused. A runtime a recipe builds resolves through one
matching `payload_inputs` entry, one typed `td-recipe-output` lock row, and
one direct canonical child of the active `/td/store`; a declared Flathub
runtime resolves to its ref, which no build stages (§W.9). The compiler currently
has exactly three reviewed runtime-major environment policies:
`empty-runtime`, `static-runtime`, and `freedesktop-platform-25-08`;
another runtime is refused until its policy is added deliberately. The
parser accepts only the compiler's canonical bytes, including the full
`/td/store` runtime path or the declared Flathub ref.

After PID-namespace teardown prevents any package descendant from running
further code, the outer sandbox parent recognizes the four application-capable
runners and materializes the manifest, spec and `exports/launcher.tsv` as mode
0644 metadata. It creates `exports/` as mode 0755 without following a symlink.
None of the three values is passed into the package PID namespace. The
`rust-dist` toolchain transform refuses application metadata at assembly; its
outer post-build verifier only reserves the root names and can never write
metadata.
This is not a `Step`: applications built with GNU, CMake or Cargo get the same
declaration as a mesboot recipe, and there is no second generic file writer that
can evade step-level guards. The fixed writer decodes and re-parses all three
values, requires canonical bytes and equal identities, refuses to replace any
reserved path, and writes content verbatim, so an environment
value that resembles a build token cannot turn into a store path. Keyfile
parsing and derivation assembly enforce the aggregate byte bound; recipe JSON
shares the typed, per-entry and entry-count validators, and assembly refuses an
oversized declaration before it reaches the derivation.
The root `manifest` and `spec` names plus nested `exports/launcher.tsv` are
reserved in every output built by the six standard recipe phase runners: an
application declaration creates them only in `out`, and their absence
everywhere else requires that the package build did not create one. Builder ABI
4 invalidates realizations from before the launcher reservation existed.
Presence is therefore authenticated by the hashed derivation contract rather
than by self-asserted package bytes.

This is deliberately **not** a generic parser shared with the permission
file. The manifest is immutable package content; the permission file is a
separate policy language with filesystem, bus, socket, device and resource
semantics. Unknown policy keys are not admitted through a reusable string map.

Permissions are a **separate file**, deliberately not part of the
manifest, because they have a different lifecycle: the manifest is
content and changes only when the package does, while a permission grant
is a decision an operator revisits without rebuilding anything.

**The typed permission keyfile has LANDED.** `td_engine::permissions` owns its
parser, canonical writer and construction API. Version 1 remains accepted;
version 2 adds the CPU bandwidth key shown here:

```ini
format=2

[Context]
shared=network
sockets=wayland;pulseaudio
features=allow-devel

[Filesystem]
/mnt/archive=ro
xdg-download=rw:create
xdg-pictures=deny
~/Projects=rw:create

[Session Bus Policy]
org.freedesktop.FileManager1=talk
org.mozilla.firefox=own

[Resources]
memory-high=1073741824
memory-max=1342177280
pids-max=1024
cpu-max=100000 100000
```

The authored file and its canonical rendering are each at most 16 KiB, UTF-8
with a trailing LF and no CR or NUL. `format=1` or `format=2` is required
before the first section. Version 2 requires `cpu-max`; version 1 cannot spell
it. Full-line `#` comments, blank lines and ASCII space/tab layout are
accepted and canonicalized away; sections, keys and list members may not
repeat, unknown intent is refused, and the writer fixes section/key/list order.
Empty sections disappear. A compact boundary input whose normalized rendering
would cross the same cap is refused rather than producing an oversized policy.

`shared` admits only `network`; `sockets` admits `wayland` and `pulseaudio`;
and `features` admits only `allow-devel`. `devices=tty` grants the
fresh-terminal acquisition §C specifies; `devices=dri` is recognized but
refused until §M's hardware-rendering policy lands, which keeps that future
change a policy-table decision rather than an unknown key becoming active by
accident.

Filesystem keys are exactly the six `xdg-*` names §C lists, a lexical `~/`
subpath of the launching user's real home, or an absolute path. `~/` never
names the private `/home/td` assembled inside the jail. Their value is `deny`,
`ro`, `rw`, `ro:create` or `rw:create`; `create` is confined to XDG and
home-relative locations, and the keyfile delimiter `=` is not a path character
in this language. Blanket `host`/`home`, the Flatpak repositories,
`/.flatpak-info`, and the
`/app`, `/usr`, `/opt`, `/bin`, `/run`, `/proc`, `/sys`, `/dev`, `/tmp`,
`/home`, `/root`, `/var/home`, `/var/root`, `/var/run`, `/var/tmp`, `/etc`,
`/boot`, td's `/var/lib/td` system state and td-svc's `/var/log/svc` logs are
refused here. The refusal includes a recursive grant above one of those fixed
trees: `/var/lib` cannot smuggle the system Flatpak repository or td system
state in, `/var/log` cannot smuggle the service logs in, and `~/.local`
cannot smuggle the per-user repository in.
The package and application-state roots remain configuration, not paths baked
into this context-free parser. The rung-6 spec preserves these typed grants;
rung 9's immutable-base mount plan accepts no caller paths. Rung 12b now
resolves the builder-authenticated immutable defaults from the spec: `~/`, XDG
names and absolute sources are interpreted against the current configuration,
then every alias or overlap with reserved roots is refused before file-type
checks, mount-target separation and deny-wins merging. A mutable per-user
override file is not launch authority yet; its exact path, ownership and editor
lifecycle remain a separate landing. The format does not pretend a lexical
parser performed those filesystem operations.

Session-bus keys are exact well-known names, never unique names or general
wildcards, and their values are the ordered capabilities `see`, `talk` and
`own` — an `own` entry confers the two below it, which is what
`BusAccess::allows` states and what the broker implements. The one exception
is the `own`-only suffix grant `BASE.*`, which covers every well-known name
one or more components below `BASE` and never `BASE` itself. Its base has at
least three components and neither equals, lies inside, nor lies above
`org.freedesktop.DBus`, `org.freedesktop.portal` or
`org.freedesktop.impl.portal`, so `org.mozilla.firefox.*` is admitted and
`org.mozilla.*`, `org.freedesktop.impl.*` or `org.freedesktop.DBus.Debug.*`
is refused; `see` and `talk` take no suffix form. Applications cannot own the
broker, the reserved `org.freedesktop.portal.*` and
`org.freedesktop.impl.portal.*` names, or the two bare namespace roots.
Resource values are bounded positive decimal integers. Memory is a byte
count capped at 9,223,372,036,854,767,616, the largest 4096-byte-aligned value
below the first value the pinned kernel rounds to its unlimited page-counter
sentinel, and
`pids-max` is a task/TID count capped at the kernel's 4,194,304-task limit.
`cpu-max` is a quota and period in microseconds, separated by one space. The
quota is 1,000 through 17,592,186,044,415 and the period is 1,000 through
1,000,000, matching the pinned kernel's CFS bandwidth bounds. The format has
no literal `max` spelling; its upper bound is kernel representability, not a
practical CPU allotment. `memory-high` must be below `memory-max` when both
appear.
The spec compiler embeds the immutable authored policy. At launch, omission
selects the reviewed non-unlimited baseline: `memory-high=1073741824`,
`memory-max=1342177280`, `pids-max=1024`, and `cpu-max=100000 100000` — one
fair-scheduler CPU. An explicit format-1 resource section is atomic over its
three keys and inherits that CPU baseline; format 2 requires those three plus
`cpu-max`. Both memory values must be aligned to the target's 4096-byte page
size so kernel readback is exact rather than a silently rounded value. The
compiled application spec stays format 1 and embeds the permission sections
without a second root key; the presence of `cpu-max` selects the embedded
version-2 permission grammar. Mutable operator overrides remain a later
lifecycle landing.

**The runtime/application split is the one piece of flatpak's
architecture worth adopting wholesale.** A runtime is just another
package, shared by reference between every application that names it, and
— more valuable — it gives an application a *stable ABI target* that is
not td's evolving userland. td's own libraries move when td decides; a
foreign binary compiled against a particular glibc, GTK and ICU needs
those exact ones to keep existing. Without the split every application
would pin its whole world separately.


### B.3 The seed path — how a foreign build becomes a package

This is what removes the network from the target. It happens entirely in
the control plane, and the target never speaks a repository protocol.

**A seed is pinned from what upstream already publishes, never from
something td assembled.** That rule is load-bearing rather than
stylistic: a tree somebody assembled locally has no URL anyone else can
fetch, so pinning one would require td to host it, which §Z refuses.

1. **Pin what upstream publishes** as a plain file at a stable URL, in
   `recipes/src/source_pins.rs` — a URL, a `sha256`, a filename and the
   upstream `version`, with its release watch in
   `recipes/src/source_watches.rs` (`UPDATING.md`). The
   mechanism the kernel tarball and Rust release components already use,
   fetched by `td-net`, verified the same way. The pin carries the
   `foreign` taint (§B.8).
2. **A recipe transforms it** into a package: unpack, lay out `files/`, and
   declare the manifest, launcher presentation and typed permission defaults.
   The builder now emits the manifest, compiled full-runtime-path spec and
   launcher export only after the package PID namespace is gone. All three are
   deterministic derivation work, so the artifact is a build output rather
   than a thing needing distribution.
3. **The recipe's checks are ordinary recipe checks**: the entry point
   exists and is executable, the declared runtime resolves, the metadata
   normalization of §B.8 holds, and the entry is either proved fully static or
   its interpreter and needed-library assertions are made against the runtime.

**The first seed and its spec have LANDED.** `ripgrep-seed` packages upstream's pinned x86-64
musl release without executing it and names the td-built `empty-runtime` by
the payload-only channel. The native validation step resolves that runtime only
from `TD_PAYLOAD_MAP`, checks that the exact `/app/bin/rg` entry is an x86-64
world-executable `ET_EXEC` or static PIE whose entry point is in an executable
load segment,
proves it has no interpreter, needed library or run path, and rejects special
file types, special mode bits and every symlink. It also requires every
root-owned package directory to be world-traversable by the uid-1000 application.
Every foreign-source application requires exactly one check whose entry and
runtime are bound to the builder-authenticated manifest. Assembly admits only
native unpack/mkdir/copy steps before that terminal validation, so package code
cannot race or mutate the approved tree. The exception is an application whose
runtime is its declared Flathub ref (§W.9): td-app fetches both its trees, so
it carries no validator, must be a mesboot recipe with no source and no steps,
and must declare the table's entry; td-app runs the same dynamic validator over
the fetched trees before any launch, and the package holds only the metadata
the builder writes. The native archive reader and copy step
do not materialize device entries or xattrs, and the copy step refuses a symlink
in any source-path component or any special-file source rather than
dereferencing it; final validation rejects
setuid, setgid and sticky mode bits. Its empty typed permission policy and the
`empty-runtime` environment table compile into `spec`; its recipe check also
runs the registered-store closure proof described below.

This is the cheapest complete exercise of the seed/trust path. It did not
answer the graphical-runtime question; the package-only Firefox experiment
below now does.

#### B.3.1 The Firefox deploy-tree proof

**Retired as a build input at §W.9's cutover.** The pinned path this
section records — the reviewed commit pair as typed recipe pins, its host
graph cache, `td-feed warm ostree`, the graph transfer, `td-builder
ostree-materialize`, the evaluator's admission receipts and the Firefox
and Freedesktop 25.08 recipes that copied the result into the image — was
deleted when the applications left the image: it pinned bytes Flathub
prunes, and the application commit below is already gone. What it
established stays in force where §W.9 applies it on the target, in td-app:
the signature check of item 1, the bounded object reader, decoders and
acquisition bounds, the materialization rules and the dynamic validator.
The commit pair, counts and sizes below remain the evidence of the review
that chose this route.

The selected binary-distribution route is a bounded, control-plane-only
Flatpak deploy importer. It is not a Flatpak client on the target, and it is
not permission compatibility. The importer converts one reviewed application
commit and one reviewed runtime commit into the same td package/runtime shape
every other application uses.

The package-only experiment pulled Flathub into an isolated scratch
installation with host Guix's Flatpak 1.16.6, deliberately omitting every
related extension, including the locale and graphics extensions. It did not
execute Firefox and did not touch the system image. Mutable refs were used only
to discover the current commits; these are the immutable objects that were
inspected:

| role | ref | commit | publisher deployed/download estimate |
|---|---|---|---|
| application | `app/org.mozilla.firefox/x86_64/stable` | `86ba63a1c2378a9525b495e1ba2c3ed9dc71ee92f67e45d8016cc4972024b410` | 333.8 MB / 125.6 MB |
| runtime | `runtime/org.freedesktop.Platform/x86_64/25.08` | `bd44a6230581917d04f89812a4c21090c304d390edb73995af1c2f9fd8abf4e8` | 659.9 MB / 257.1 MB |

Both commits have a good Flathub signature rooted at fingerprint
`6E5C 05D9 79C7 6DAF 93C0 8135 4184 DD4D 907A 7CAE`. Their OSTree content
checksums are respectively
`e511b540f42135f8703d6ea0f65abe3b798f93d4ab73ad27bf272d372a72fac3`
and
`e8c3f71b355e2248fba4e04492de33242355ddd4b552f809ea06292859200c72`.
Flathub marks `org.mozilla.firefox` manually verified and publishes a manifest
link into Mozilla's mutable `mozilla-central` tree. That link does not
authenticate this exact build. The stronger build-specific evidence is in the
signed deploy: its `application.ini` says Firefox 154.0, build ID
`20260812182057`, source repository
`https://hg.mozilla.org/releases/mozilla-release`, and source stamp
`9ce1ee6baeb9a3c326dbd180bdece65d8fc2eadc`, the
`FIREFOX_154_0_RELEASE` changeset.

This answers E1's layout question. The application deploy's `files/` tree is
the hierarchy td mounts at `/app`; the platform deploy's `files/` tree is the
hierarchy td mounts at `/usr`. The bounded importer independently walked the
same immutable objects. The application graph has 357 unique objects and 480
paths: 184 directories, 151 regular files and 145 symlinks. Its logical file
payload is 333,694,837 bytes; its observed unique object transfer was 125,579,637
bytes. The runtime graph has 14,346 unique objects and 18,196 paths: 1,947
directories, 13,740 regular files and 2,509 symlinks. Its logical file payload
is 656,400,310 bytes; its observed unique object transfer was 241,573,468 bytes.
Transfer size is capacity evidence, not authority: an upstream archive object
may be recompressed without changing its authenticated decoded identity. The
earlier host Flatpak checkout reported five additional nodes (four regular
files and one symlink), but that scratch checkout was removed before their
paths were recorded. The cause was not captured; the authenticated object
graph, not checkout side effects, is the materialization input.

Neither tree contained a device, FIFO or socket node, and neither contained a
setuid or setgid regular file. The publisher estimates in the table total
993.7 MB deployed and 382.7 MB downloaded; they are retained as publisher
capacity guidance, not substituted for the importer's exact graph accounting.
The deployed estimate is smaller than the approximately 1.4 GB uncompressed
closure of the host Guix `mpv` package; its compressed-transfer figure is not
compared with that uncompressed closure. Both sets of figures exclude every
related extension. The runtime is shared by every application on the same
runtime major.

The authenticated object cache and plain-tree materializer are deliberately
not called a td package on their own. Flathub publishes an OSTree repository
rather than a stable deploy tarball, and invoking the caller's `flatpak` from a
recipe would make the derivation depend on ambient programs, remote
configuration and a mutable ref. A locally exported tarball would instead make
td its distributor. Neither is admissible. The typed recipe pin and marked
recursive-store admission below are what turn the exact graph into a td input.

The importer contract is narrower than Flatpak:

1. The input names an architecture, exact app/runtime refs and exact commit
   hashes. A branch name alone is a refusal. Pin review records the signing-key
   fingerprint and independently verified the signatures; on the pinned
   path the fixed commit and every fetched object hash then preserved that
   decision. A fetch re-checks it by machine, as td-app's does for every
   commit (§W.9): before any tree object is requested, it fetches the commit's detached
   `.commitmeta` (at most 64 KiB, outside the graph's transfer accounting)
   and requires one of its `ostree.gpgsigs` to verify over the exact commit
   bytes. `net/src/openpgp.rs` admits one OpenPGP v4 signature packet of
   class 0x00 by an RSA key of at least 2048 bits with SHA-256 or SHA-512,
   refuses partial or indeterminate lengths, non-canonical integers,
   unknown critical hashed subpackets, an issuer hint naming another key,
   expiry, and a creation time before the key or more than a day ahead of
   the clock; `td-primitives` performs the PKCS #1 check. `net/src/flathub.rs`
   compiles Flathub's exact v4 RSA-4096 signing subkey packet, `54A6 CDDD
   8919 FB20 4200 D8AC 5627 02E9 E3ED 7EE8` under the primary key above,
   derives its fingerprint rather than trusting a constant, and requires
   the commit to bind only the requested ref in the `org.flathub.Stable`
   collection (`ostree.collection-binding` and
   `ostree.collection-refs-binding` beside the ref checks below). A good
   signature over another commit, or a signed commit presented under
   another ref, is refused. `https://dl.flathub.org/repo` requires the
   check, and any other spelling of a
   `flathub.org` host (a port, a capital, a trailing dot, another path or
   subdomain) is refused rather than fetched unsigned, and every repository
   authority must be plain ASCII host text, so a percent-encoded or Unicode
   spelling the HTTP client would decode cannot name it unrecognised.
   td-app also verifies a commit a feed serves, since a feed decides only
   freshness (§W.9). Key revocation and the subkey's
   recorded expiry (2027-06-14) are not consulted; replacing or retiring
   the subkey is a reviewed edit to that file.
2. Only the two commit-reachable `files/` trees are materialized. Summary
   browsing, updates, installation state, exports, permissions and activation
   metadata are not imported. No application runtime, launcher or image service
   has Flatpak code, and the only OSTree code on the target is td-app's
   bounded reader (§W.9).
3. The object count, aggregate decoded bytes, path count, path length and file
   size are bounded before publication. Hash, type, mode or tree-reference
   mismatches fail closed, and a temporary tree is renamed into place only
   after complete validation.
4. Device nodes, FIFOs, sockets, setid/sticky bits and file capabilities are
   refused. So are all xattrs and ACLs, rather than copying only the ones the
   importer understands. Imported uid/gid and timestamps are never authority:
   the host staging tree discards them, canonical recursive-store interning
   retains only NAR's structure, content, symlink target and executable bit,
   and the deterministic image writer emits the deployed nodes as root-owned
   with epoch timestamps. Directory modes become 0755 and regular-file modes
   become 0755 or 0644 from the authenticated executable bit before interning.
   Symlinks are retained only when lexical resolution stays in the assembled
   `/app` or `/usr` trees or names the closed application namespace roster:
   td-jail's current roots plus `/bin`, `/lib`, `/lib64` and `/sbin`, which the
   later jail integration must synthesize as `/usr` aliases before admission.
   They are not current td-jail roots. A direct or lexically normalized
   `/run/host` target is refused here. The later assembled-tree validator
   resolves symlink chains and must refuse every indirect route to `/run/host`
   before the package is admitted. The current application has 102 absolute
   locale links under
   `/app`; selecting or omitting the locale extension must be explicit rather
   than leaving an accidental set of dangling links.
5. td generates the manifest, spec and launcher from reviewed typed data after
   import. Flatpak's permissions are evidence for that review, never launch
   authority. Unknown or broader permissions are refused rather than copied
   as strings.
6. A dynamic-package validator binds the entry, application-private DSOs and
   runtime by the builder-authenticated declaration. It accepts a bounded
   shebang only when its interpreter resolves in the selected runtime, walks
   every ELF interpreter/needed-library edge without consulting the host, and
   refuses an unresolved edge or an ambient path. No imported executable runs
   during conversion or checking.
7. A commit carrying `xa.extra-data-sources`, or any other declaration that
   obtains payload bytes from outside the signed commit-reachable object graph,
   is refused. The inspected application and runtime do not use extra data.

**The bounded object acquisition and decoders have LANDED.**
`td_engine::ostree` accepts an expected checksum rooted in the reviewed commit
pin, authenticates the exact commit, dirtree or dirmeta bytes before parsing,
and exposes no unauthenticated public metadata parse route. This is object
integrity, not signature verification; pin review still owns the signing-key
decision in item 1. The metadata decoder parses only the three big-endian
GVariant layouts needed to walk a deploy. It bounds individual metadata
objects, entries per tree and UTF-8 component names; rejects noncanonical
framing, unsafe or duplicate names, xattrs, non-directories and undefined or
special permission bits; and exposes typed child checksums for acquisition and
materialization. Commit metadata is a closed, typed subset
matching the reviewed app and runtime commits: unknown keys,
`xa.extra-data-sources`, duplicate keys or mistyped values, and nonempty
related objects are refused. Acquisition requires both `xa.ref` and a singleton
`ostree.ref-binding` to equal the reviewed exact ref before walking its graph.
It also verifies OSTree's root-tree/root-metadata content checksum from the
pin; no mutable ref or summary is resolved.

The archive decoder accepts only OSTree's `(tuuuusa(ayay))` archive-z2
regular-file and symlink headers. It bounds the transfer, header, decoded file
and symlink target at 257 MiB, 8 KiB, 256 MiB and 4095 bytes respectively;
refuses xattrs, devices, special or undefined mode bits, body-bearing symlinks
and target-bearing regular files; and admits only one exact raw-DEFLATE
stream with at most 1,048,576 blocks. Archive transport bytes are not the
content identity. td reconstructs OSTree's canonical uncompressed
`(uuuusa(ayay))` header, hashes that header plus regular-file contents, and
compares it with the tree-reachable checksum. The existing gzip inflater is
now the shared std-only implementation rather than a second decoder. Tests
pin real Firefox regular-file and symlink `.filez` transfers and their
semantic identities; the regular fixture is linked to the authenticated root
dirtree. This is deliberately not a general repository client or GVariant
implementation.

The acquisition addresses only the immutable object URLs below an exact
commit. HTTPS object requests refuse redirects; the loopback-only HTTP test
exception parses an exact authority and refuses userinfo. It walks only the
authenticated `files/` subtree and admits at most
300,000 unique objects, 262,144 paths, 4095 bytes per path, 64 MiB of aggregate
path text, 2 GiB of unique transfer, 2 GiB of logical decoded payload and 256
directory levels. Each file's structurally admitted size, multiplied by its
tree reference count, is charged before inflation, so a graph crossing the
logical limit does not perform unbounded decompression work. Metadata objects
download and authenticate with at most 16 workers. File objects use at most
eight constant-memory downloads followed by serial archive authentication,
because one archive authentication can hold a 257 MiB transfer and a 256 MiB
decoded file. One graph acquisition also has a 12-hour request deadline;
the platform's blocking DNS resolver cannot be interrupted, but an overdue
lookup is rejected when it returns. Applying the deadline does not re-enable
redirects. Object bytes and their fanout directories are synchronized before
publication. Only a fully authenticated graph and canonical completion
manifest is renamed into the cache. Reuse performs a complete read-only offline
authentication and tree walk; missing, malformed or same-size corrupted
objects are diagnosed before a fresh exact replacement is downloaded.

A destination-derived lock and an exact graph-ownership record serialize td
writers to that path. A destination is permanently bound to one exact
commit. An absent destination is reserved
before network work through recoverable transaction state. Ownership is
checked before publication and again after the old directory is atomically
moved into the private transaction; changed state is restored or preserved,
not deleted. Interrupted reservations, work directories and old-cache moves
are recovered on the next run. These checks prevent accidents and races among
td invocations; they are not a security boundary against a hostile process
running as the same host UID, which can mutate that UID's cache directly.
Synthetic low-limit, redirect, ownership, missing-object, malformed-manifest
and interruption regressions make those mechanisms load-bearing. The full
Firefox and runtime graph counts above were reviewed evidence,
reauthenticated offline when the importer landed, not downloaded test
fixtures. The `net-test` affected-checks preflight runs the td-net suite for
net and td-engine changes.

**The transactional deploy-tree materializer.** td-engine's
`ostree_deploy`, which td-app runs on the target (§W.9), takes the cache
plus the exact ref, commit and content checksums. It ignores the cache
manifest as authority,
re-authenticates the commit and every reachable metadata/file object, repeats
the acquisition graph bounds, and walks only `files/`. Unique regular objects
are decoded once into private staging and hard-linked to authenticated paths
while the filesystem link-count ceiling permits it. Later references receive
independent files with the same canonical content, mode and timestamp.
Symlinks are created only after their path resolves within the closed
namespace roster above. Target existence is checked only after the selected
app, runtime and required `/usr` aliases are assembled, since a link may
intentionally cross those trees; this materializer admits the namespace, not
an accidental extension set. The `/app` or `/usr` interpretation is derived
from the authenticated `app/` or `runtime/` ref, never supplied as a second
role input.
Acquisition and materialization use the same engine-owned object-kind, suffix,
fanout-path and deploy-path definitions as well as the same graph bounds.

The destination must be absent. It appears through one no-replace
publication, a parameter of the materializer, only after the complete tree,
files and directory metadata have been synchronized. td-app checks absence
and then `rename(2)`s under its cache lock, which is safe from an
intervening directory only because td-app alone publishes into that cache.
That rename is the commit point:
pre-publication failure removes normal-process staging and leaves no
destination, while a later parent-directory sync or empty-staging cleanup
failure reports a warning beside the committed complete tree rather than a
false failure that poisons retries. Staging, destination and cleanup paths are
addressed below the held destination-parent descriptor through `/proc/self/fd`,
so a renamed or retargeted caller path cannot split their directory identity.
Abrupt process death can leave an inert
private sibling directory; it is never mistaken for a deploy. The next typed
caller that owns the cache scratch must also own bounded stale-staging cleanup.
Symlink timestamps are staging-clock values because safe `std` has no
no-follow timestamp setter; recursive store interning ignores timestamps and
the deterministic image writer restamps every node, so they are not artifact
authority. The real Firefox and runtime caches materialized with exactly the
357/14,346 object, 480/18,196 path and decoded-byte counts recorded above.

**The pinned import, retired.** Until §W.9's cutover the commit pair
above was a typed `OstreePin`, warmed into a host graph cache, materialized
by the control plane and interned as marked seeds that the Firefox and
Freedesktop 25.08 mesboot recipes copied into packages with native
`CopyTree` steps alone; production builds admitted
`cibdmpgbj2wjy6fzavqxydjnzyv9mxq4-firefox-154.0` and its platform. The
pins, the cache and its transfer, the materializer command, the receipts
and both recipes were deleted together, and roughly 1 GB left every image.

**Dynamic-package admission has now LANDED.** Firefox's recipe declares the
25.08 platform policy, generates its manifest and launcher, and
compiles the first td policy: Wayland, shared network, its read-only
`Opened` handoff directory, the bare `org.mozilla.firefox` bus name and the
`org.mozilla.firefox.*` suffix grant for its remote-control name; its
writable Downloads is the workload grant table's seed row, not a policy
grant (§C, "Filesystem grants"). X11,
blanket devices, development access, audio, printing and smart cards remain
absent. The runtime-major environment table forces
`LIBGL_ALWAYS_SOFTWARE=1`; Firefox's own declaration selects Wayland without
using the obsolete `MOZ_WEBRENDER` switch. It also sets the upstream
`MOZ_DISABLE_AUTO_SAFE_MODE=1` switch. Repeated automated boots found that an
incomplete prior startup can make Firefox exit successfully in order to spawn
an automatic safe-mode replacement; td-jail correctly treats the direct
process exit as the end of the instance and reaps that survivor, so the
replacement cannot become the supervised application. Disabling only that
automatic restart keeps the direct process as lifecycle authority; an explicit
safe-mode launch remains available. The repeated-volume QEMU sequence below is
the regression. Firefox's resource section keeps the baseline's 1 GiB high,
1,024 tasks and one CPU, and raises max to 1.75 GiB on measured jailed-browser
evidence. td-jail sets each process's `RLIMIT_DATA` to `memory-max` (§P).
After Flathub's `stable` Firefox moved from commit `df51b800` to `6e1de891`
on an unchanged runtime, the system boot's navigation soak failed twice the
same way: a mapping by one Firefox process's DOM Worker thread was refused
at 1,439,047,680 and then 1,441,292,288 bytes of private writable mappings,
over the baseline's 1.25 GiB, and Firefox then exited. Those figures are
what the refused requests would have reached, a floor on that process's
demand rather than its peak. The cgroup charge in the same boots, read before
the soak, was under 0.5 GiB, and their consoles report no OOM kill around the
failure, so the max is raised for the per-process reservation ceiling, not
for a larger working set, though the cgroup's hard ceiling rises with it;
reclaim pressure still starts at the 1 GiB high. With 1.75 GiB the same
Firefox commit passes the soak. The 1.75 GiB max stays below the 2 GiB system
test and stock VM guests, so the hard cap there still bounds the browser
below the guest's RAM. Further tuning likewise requires measured evidence
rather than an unreviewed package guess.

The dynamic validator, a recipe's terminal `validateDynamicApplication`
step on a store runtime (no shipped recipe has one since §W.9's cutover)
and td-app's rule 5 on a fetched one, never executes imported code. It
accepts the
bounded `#!/bin/bash` launcher only because `/bin/bash` resolves through the
modeled `/bin -> /usr/bin` alias in the selected runtime, then closes Bash's
own ELF graph. Other package scripts are inert data during admission. A direct
entry must instead be an executable x86-64 ELF. It walks all
regular files in the authenticated application tree, parses every ELF
interpreter, `DT_NEEDED` and run path, and recursively admits regular x86-64
ELF providers only after their resolved paths remain below the reviewed
`/app/lib`, `/app/lib/firefox` and 25.08 runtime library directories. The
exact builder-owned `LD_LIBRARY_PATH=/app/lib:/app/lib/firefox` uses the same
application roots; neither the recipe step nor a package-authored environment
can widen them. Those application roots must be real directories that resolve
to themselves, so package symlinks cannot widen one to `/app` or `/usr`.

The namespace resolver follows at most 64 links in kernel component order,
so a symlink is followed before a later `..` is applied. It models all four
`/usr` aliases, refuses entry-parent indirection, escapes and direct or
indirect `/run/host` paths, and bounds the application walk, unique loader
objects and loader edges at 262,144, 32,768 and 262,144 respectively. Parsed
objects are cached by resolved path and their declared file sizes share a
2 GiB aggregate ceiling. Retained loader-state paths and RPATH ancestry share
a separate 64 MiB aggregate ceiling. Each
foreign ELF is admitted before allocation at 512 MiB, 262,144 dynamic-table
entries and references, 64 KiB per dynamic string and 16 MiB of aggregate
dynamic text. `PT_DYNAMIC` must be aligned and carry its `DT_NULL` terminator
inside the declared file range. The ELF byte ceiling also bounds signed
native-release downloads; OSTree retains its separate 256 MiB decoded-object
ceiling. Interpreter paths must be absolute.
Token-bearing `DT_NEEDED` names and duplicate run-path tags refuse. Required
providers must have the
executable entry point or shared-object ELF role, version, header table and
loadable segments that their edge needs. Every filesystem search candidate,
not merely every `DT_NEEDED` row, consumes the shared edge budget.

Relative run paths are not trusted as admission providers. This matters for
the exact package: `libonnxruntime.so` contains the literal relative run path
`$`. It is application-state-relative inside the jail, but every needed edge
must independently resolve from an authenticated absolute package or runtime
directory. Absolute run paths retain their component order through namespace
resolution. Legacy `DT_RPATH` precedes the reviewed loader environment;
its at-most-64-directory, 64-KiB ancestry propagates to descendants exactly
as a glibc dependency-loader chain. An object's `DT_RUNPATH` suppresses that
inherited RPATH for its direct lookup, follows the environment and does not
propagate. An object carrying both forms is refused rather than closing an
ambiguous graph. Loader audit, dependency-audit, filter and auxiliary object
tags are unsupported and refused. The 102 locale links are the one explicit
omitted extension: the
exact count and target prefix are bound to the reviewed Firefox/runtime
policy. Missing targets are accepted only below
`/app/share/runtime/langpack`; every other dangling application link is
refused. An opt-in offline test ran the validator against the complete
materialized Firefox and platform deploys above and passed. Routine tests
drive the complete validator with a synthetic Bash ELF graph and pin
namespace, alias, symlink-before-`..`, entry, architecture, provider-root,
indirect `/run/host`, optional-prefix and run-path cases, so the ordinary gate
does not depend on the mutable graph cache.

The resulting declaration is authenticated, fully described and selected
into the image. **The dynamic jail mount policy has now LANDED.**
For the exact Firefox/Freedesktop 25.08 pair, td-jail admits only the
compiler-owned `LD_LIBRARY_PATH` above; every other application/runtime pair
must omit it and every other `LD_*` variable remains refused. That decision is
carried through the token-gated stage-2 argv and revalidated there rather than
becoming ambient launcher state.

The dynamic mount plan creates exact immutable `/bin`, `/lib`, `/lib64` and
`/sbin` links to the selected runtime's `/usr` directories, verifies their
type, target and resolution after the pivot, and leaves the static
`empty-runtime` root without aliases it does not need. Offline admission of
the authenticated real deploy also requires each target to resolve to a
directory, so the synthetic smoke cannot manufacture away a pinned-runtime
layout mismatch. State preparation also creates and stage 2 verifies writable
mode-0700
`$XDG_CACHE_HOME/tmp`, which the Firefox wrapper selects as `TMPDIR`.

The permanent host acceptance test compiles Firefox's real declaration,
permissions and runtime policy, then launches a source-built surrogate, a
script run by static td-sh with static td-util beside it, under that exact
spec through the real td-jail namespace, mount, broker-registration and
seccomp path. The surrogate enters through `/bin/sh`, checks the loader
environment, all four aliases and cache tmp, proves cache tmp takes a rename
before it shows the Pulse policy's fixed ancestors refuse one, and writes a
marker through the private volatile runtime bind. It does not execute imported
Firefox bytes as a recipe tool.

The independent target acceptance test is a headless QEMU boot of the built
system image. The image selects Firefox's declaration; the guest fetches
the app and runtime from the host's feed (§W.9), launches Firefox
through td-authd's supervised start and the immutable application registry,
and, only under the QEMU oracle's exact `td.autotest=1` kernel token, passes it
a fixed HTTPS document whose full-viewport background has equal solid panels
of exact RGB `#ff00ff` on the left and `#00ff00` on the right. A trusted root
one-shot mints an ephemeral CA and localhost server identity, writes the exact
certificate-install policy and document under `/run`, and td-net's
`td-test-https` applet serves the document over rustls. The uid-1000
one-shot writes only the fresh automation profile into the application's
private volatile runtime directory. td-jail binds that directory at
`/run/user/1000/td-app`, admits the complete root-owned CA/policy pair into
Firefox's synthetic immutable `/etc`, and Firefox receives the exact profile
and `https://localhost:8443` URL.

The profile carries only Mozilla's own
`browser.preonboarding.enabled=false` and
`termsofuse.bypassNotification=true` test preferences. This is not the
`SkipTermsOfUse` enterprise policy and records no acceptance on a user's
behalf: the profile exists only in `/run`, is selected only by the autotest
kernel token, and disappears on reboot. An ordinary boot launches Firefox
with its default profile and first-run flow, and the content readiness and
evidence probes become successful no-ops rather than failing or delaying the
service while the browser waits for the human's decision.
The exact autotest launch additionally enables Firefox's Marionette server.
Firefox's system-access opt-in is the environment variable
`MOZ_REMOTE_ALLOW_SYSTEM_ACCESS=1`, which td-jail adds only to a launch holding
both the resolved Firefox autotest policy and the `--marionette` argument.
Firefox takes the argument after a flag it does not recognize as that flag's,
so no unrecognized flag may precede the fixed document's URL. Marionette's own
pinned server implementation binds loopback only with a backlog of one, and the
td probe
accepts protocol version 3 with one active session and bounded frames. Ordinary
support/input probes have one 60-second end-to-end deadline; item 10's single
continuity session has a separate 360-second backstop around its 300-second
schedule. This unauthenticated privileged channel is test
machinery, not a product interface: neither `--marionette` nor the opt-in
reaches an ordinary boot,
the profile is volatile, and `td.autotest=1` remains supported only in the
NIC-less or inbound-unreachable QEMU plans described below.
The compositor considers only toplevels that asserted the exact
`org.mozilla.firefox` XDG app id and surfaces in their bounded active
subsurface trees only while every surface from the content leaf through the
app-id root is mapped. A chain member that maps after its descendants
revalidates their retained observations. On each new buffer in such a compound
window it scans at most 1,048,576 four-byte pixels and requires at least 4,096
opaque pixels of the first sentinel color in the left half and 4,096 opaque
pixels of the second in the right half of the same buffer. XRGB is opaque by
definition; ARGB pixels count only when alpha is 255. It publishes a mode-0600
readiness socket only after the matching commit painted successfully and a
comparison render with only that surface omitted attributes at least 4,096
final-output pixels of each exact color to it. The socket returns the app id,
both expected colors and observed
bounded pixel counts, and that client's bounded object, shm-pool, shm-byte,
callback, synchronized-commit, deferred-event, deferred-byte, copied-byte and
copied-buffer high-water marks. Its probe rejects a malformed, over-limit or
identity-mismatched record.
The comparison uses one fallibly allocated, reusable output-sized frame under
the compositor's 64 MiB stride-padded framebuffer ceiling; allocation failure
withholds evidence rather than weakening attribution.

A root-owned evidence unit independently requires that latched compositor
record, a currently live Firefox jail with the exact cgroup caps, and an exact
`-contentproc` argv token on a process revalidated inside that same cgroup. A
nonroot bounded client then opens the test-only loopback Marionette endpoint,
creates one session, selects the privileged browser context and runs one fixed
script. The script calls the same `Troubleshoot.snapshot()` provider as
`about:support`, and requires Wayland, Software WebRender, Seccomp-BPF and
thread synchronization, the selected no-user-namespace fallback, content and
media sandbox availability, and configured plus effective content level 6.
Firefox's privileged namespace support flag must match the presence of
the user, PID, network and IPC namespace entries in procfs. Its separate
probe of whether it can create a user namespace must report false.
It separately asks Firefox for the live child-process table. The td-owned
client maps those namespace PIDs through each candidate's `NSpid` row,
records the host PID's kernel start time, revalidates its namespace PID and
start time inside the one active Firefox cgroup, and takes the sandbox fields
from a fresh bounded status read. Dynamic status counters may change across
that membership check. `NoNewPrivs: 1`, `Seccomp: 2` and
at least two stacked filters are required for every reported live content,
GPU, socket and media role: the first filter is inherited from td-jail, so the
second is direct evidence that Firefox installed its own process-role filter.
Content and at least one RDD/media-utility role must exist. Firefox
through 160 must also have a socket process. Firefox 161 removed that
process. A build that exposes either socket-process attribute on
`nsIIOService` must still report a sandboxed socket PID, as must any
build whose process table reports the role. A separate GPU process is
checked when Firefox reports one under Software WebRender.
All of Firefox's pinned content-process types enter the content role. All
utility processes enter the utility role and need nested-filter evidence, but
only typed `audioDecoder_*`, `mfMediaEngineCDM`, or GMP processes satisfy the
media alternative, so the autotest's unrelated `jSOracle` process cannot
substitute for RDD. Unknown process types and utility actors fail closed; the
known fork server is explicitly outside these post-fork sandbox classes.
The session is deleted before its result becomes evidence.

The unit then atomically publishes evidence and emits the existing
`TD-FIREFOX-FIRST-WINDOW-READY` marker followed by the distinct
`TD-FIREFOX-HTTPS-CONTENT-READY` and `TD-FIREFOX-SUPPORT-READY` markers. The
closed autotest boot has no
other programmed producer for the app id and fixed sentinel document, and
that document exists only behind the declared localhost HTTPS origin.
Firefox has no console descriptor, and the host oracle accepts only all three
exact console lines, a kernel record on a line's end aside. The Wayland
peer is still not cryptographically bound to
the cgroup process, but the evidence now proves deterministic HTTPS document
pixels entered an accepted application buffer, its paint succeeded, and both
sentinel regions from that surface survived placement, stacking, clipping and
occlusion into the compositor's rendered output, a process with Firefox's
exact `-contentproc` role token remained live in the Firefox cgroup, and
resource accounting remained within the compiled ceilings, and Firefox's own
renderer and inner sandbox stayed active in its live process classes. The
first full-system boot now separately proves physical keyboard, absolute
pointer, wheel, Firefox client-cursor, native context-menu open, and
outside-click dismissal without manual inspection. That base gate does not by
itself prove portals, external networking policy, audio, or pixel-for-pixel
correspondence between the accepted buffer and the complete decorated output;
the FileChooser extension below adds a bounded portal pixel and result proof.
The same boot
now focuses td-term, waits for its keyboard-focus acknowledgement, clears its
prompt, physically types `Welcome`, and waits until td-term reports the exact
rendered target cells in the live viewport. It selects those cells,
waits until their highlighted frame is visible, then waits for the seven-byte
core-selection marker. The clipboard stage's own browser-chrome session then
announces that it is open, and only then does the host inject `Control+L`:
opening a Marionette session moves Firefox's focus into the page, so a chord
sent before it is undone. The host waits for a privileged focus
acknowledgement before injecting `Control+V`. If the URL bar has not taken
focus within one bounded wait, the same session emits its ordered exact retry
gate and waits again; the host consumes that gate only while it is still
awaiting URL-bar arm and injects one additional physical `Control+L`. A third
unsettled wait fails the stage, and the guest input unit announces any stage it
gives up on so the host ends the boot at once. Connection, protocol, parser,
or later-stage failures therefore cannot be mistaken for successful URL-bar
focus. The final privileged observation accepts
one through four events from the paste command to tolerate bounded TCG repeat.
If the first paste-command boundary exposes only empty paste data while leaving
the selected URL unchanged, the guest emits one exact paste-retry gate and the
host may inject `Control+V` once more.
Across both bounded commands, every nonempty event must carry exact `Welcome`
text and no other text is accepted. Firefox may expose empty event data while
its default action asynchronously consumes the Wayland transfer, so the URL
bar must contain one or more exact `Welcome` copies, no more than the paste
event count and no fewer than the count of events that expose exact data.
td-term's independent record proves it wrote the exact payload to Firefox's
requested endpoint. A
separate harmless Shift tap follows each paste command; Firefox must observe
that ordered keyup boundary before it may request the retry or publish success,
so a delayed event cannot be assigned to an unobserved command. The
terminal's grid scans, focus/selection
markers and repeat suppression are enabled only by the exact
`td.firefox-input=1` boot token; ordinary boots retain normal repeat and do no
clipboard-proof scanning.

Firefox also materially increases the first profiler report's symbolization
work: the initial 60-second capture can finish sampling before its immutable
report is published. The full input, clipboard, download, FileChooser, audio,
and soak workload produced 4,951 zero-loss records but was still writing its
bounded report when the former 300-second wait expired. The exact attribution
token therefore selects `td-profiler evidence`'s compiled maximum 900-second
wait, with a distinct 915-second service backstop. Ordinary boots retain the
300-second evidence wait and never run the synthetic attribution workload. The
evidence rules are unchanged: the accepted capture must still have complete
bounded reports, zero loss, corruption and omitted diagnostics, and the exact
function attribution sample. The longer proof-only window accommodates
report latency rather than accepting weaker evidence.

The inspected Firefox entry is a short `#!/bin/bash` wrapper that sets
`TMPDIR=$XDG_CACHE_HOME/tmp` and execs `/app/lib/firefox/firefox`. Its ELF
interpreter is `/lib64/ld-linux-x86-64.so.2`, supplied by the platform under
`/usr/lib64`. Therefore dynamic Flatpak packages require a reviewed
runtime-major environment policy, synthetic `/bin`, `/lib`, `/lib64` and
`/sbin` aliases into `/usr`, and a bounded `/etc` assembled from td policy plus
selected runtime data. The exact mount and environment policies and the first
system-image execution are landed.
Runtime links into Flatpak's `/run/host` are never allowed to recreate that
host view; DNS, certificates, fonts, timezone and machine identity receive
td-owned paths from §G. Those are jail/runtime tasks, not reasons to reshape
the imported trees.

#### B.3.2 The Firefox platform stop line

This section was the packaging stop line while the bus and compositor
workstreams owned the dependencies below. The first-window subset is now
discharged and the exact pinned Firefox graph has been selected into the
image. The remaining fidelity and service bullets continue to be live
requirements for the corresponding features and for §H's complete proof.

Those capabilities are necessary, not a claim that Firefox becomes ready when
they land. The resumed application workstream owns the bounded importer,
dynamic validator, runtime aliases, synthesized `/etc`, narrowed td permission
and resource policy, and image-capacity accounting for the 993.7 MB base
deploy. Everything in that list through the aliases and `/etc` is now
complete. E2's toolkit and nested-sandbox experiments are complete; the exact
§H Firefox oracle remains. The Settings slice and bounded Request object core
of `td-portal` are now present. Session-producing interfaces, consent UI, file
mediation and the other service-side interfaces remain separate platform
prerequisites. None of those obligations is discharged by the bus/compositor
list below.

For `td-busd`, full Firefox fidelity needs:

- the per-caller policy and per-jail identity handshake, so Firefox cannot
  borrow the fixture, portal or another application's names and quotas;
- `RequestName`/`ReleaseName` with the bounded owner queue for
  `org.mozilla.firefox.*` and `org.mpris.MediaPlayer2.firefox.*`. The
  MECHANISM and the GRANT are both landed — see §D. `td.Jail1`'s registration
  carries the permission file's `[Session Bus Policy]` `own` entries, and a
  sandboxed application holds exactly the names they list. Both starred
  families carry a suffix the application picks at run time: MPRIS appends
  a per-instance number, and Firefox's remote-control name appends an
  encoding of the profile. §B.2's `own`-only `BASE.*` suffix grant now
  expresses both, and the Firefox
  package grants `org.mozilla.firefox.*` beside the bare name so that its
  remote-control name, which `OpenURI` (§E) calls, can be held. MPRIS is
  not granted; media keys and player integration remain unbuilt;
- `AddMatch`/`RemoveMatch`, authenticated sender stamping and per-recipient
  broadcast filtering are landed — see §D. Portal, MPRIS, file-manager and
  accessibility delivery now depends on the corresponding service and grant,
  not on missing broker match machinery;
- bounded `SCM_RIGHTS` forwarding is landed for directed and matched-broadcast
  traffic between peers that negotiated `UNIX_FD`. Descriptor indices and
  counts stay tied to their message even when several descriptor-bearing
  messages share one `recvmsg`; portal file results now depend on the portal
  service rather than missing broker forwarding;
- per-instance portal activation and Request/Session handle routing are
  landed. The portal namespace remains reserved even while the portal is
  restarting. Settings consumes activation in the image, and the service now
  exports bounded caller-owned Request objects before their replies. Session
  routing is ready at the broker and object-table layers, but no shipped portal
  creates a Session yet;
- a deliberate decision for the imported requests to
  `org.a11y.Bus`, `org.gtk.vfs.*`, `org.freedesktop.FileManager1` and the
  system-bus `org.freedesktop.NetworkManager`. They are not silently granted.
  Accessibility additionally needs §S's second AT-SPI bus; NetworkManager
  either gets a narrow mediated status interface or Firefox runs without that
  integration.

The current broker has authentication, `Hello`, names-and-directed routing,
receive-side descriptor adoption, a global connection ceiling with
per-instance admission shares, and — since the landings
recorded in §D's "what is landed" — the per-caller filter and the per-jail
identity it reads, authenticated pending-reply ownership, and well-known
names with their owner queue, bounded match and descriptor forwarding, and
supervised portal activation. The first bullet above is therefore discharged
for connection admission and routing: a
confined connection is resolved to its instance and answered accordingly, so
all of that instance's processes share one admission key and it cannot see or
ADDRESS the fixture or another application's peers. Not "reach": the bus's
descriptor ceiling below is still a way to affect a peer this filter will
not name, though only with several keys' shares held at once. It can
see and reach the portal namespace, which is the grant that bullet exists to
scope rather than something withheld.

The quota issue is closed on both counts: the connection table no longer
grants one share per process, and the descriptor budget is charged to the
admission key holding each attachment, described below.

The ordering constraint this paragraph carried has been DISCHARGED rather
than deleted, and it is worth keeping the record of why it was here. The
filter decided who may be addressed without deciding what may be sent, so a
sandboxed peer permitted to call the portal was equally permitted to send it
a signal or a forged method return — dormant only because no portal name
could be owned, and a spoofing path for the first owner of one. Both halves
are now closed in §D: pending-reply ownership makes a reply's origin
enforceable, and message-type policy refuses a confined peer's directed
signals. `RequestName` is no longer blocked on them.

The image's assertion of its bus-holding applications no longer rests on
missing broker substrate: the filter, names, match rules, admission, pid
answers, descriptor budget and portal routing are all per-caller now. The
second, web's link intake (td-web/DESIGN.md §7), came with its reviewed
service decision, its exact `org.td.web.*` grant and its boot oracle; a third
needs the same and must not weaken the assertion merely because the broker
mechanisms exist. The other applications — mail and news — hold no name and
did not (§D).

For `td-compositor`, the minimum useful Firefox target is Software WebRender
over `wl_shm`; dmabuf must remain unadvertised until it works. The platform
gap is:

- `wl_data_device_manager` v3 selection and `wl_subcompositor` are landed, so
  §F's two first-window core-protocol blockers are closed for the pinned
  runtime;
- popup outside-click dismissal and edge constraint solving are landed, so
  browser menus close and stay within the usable output;
- `zxdg_exporter_v2`/`zxdg_importer_v2` are landed, so Firefox and GTK can give
  the future private portal path an opaque Wayland parent handle;
- add primary selection, then bounded drag and drop; core data-device
  clipboard transfer is landed;
- add `wp_viewporter` and `xdg_activation_v1` for correct scaling and launch
  focus, and relative-pointer plus pointer-constraints for pointer lock;
- add text-input/input-method only with an actual IME, and fractional-scale and
  presentation timing when td supports non-unit scale;
- before admitting a browser trace, replace the fixture-sized shm/object
  assumptions with §F's per-client pool, aggregate-byte, surface-dimension,
  hidden-subsurface and callback-queue bounds. A 1080p browser copying through
  fbdev is a functionality proof, not a video-performance claim;
- treat `zwp_linux_dmabuf_v1`, explicit synchronization and DRI as a later
  hardware-rendering increment. They are required for full GPU and hardware
  video fidelity, not for the first offline page painted by Software
  WebRender.

Flatpak's authored context is intentionally not the td policy: it asks for
X11/fallback-X11, `devices=all`, `features=devel`, PulseAudio, PC/SC, CUPS,
network, persistent `.mozilla`, and several filesystem and bus grants. td
refuses X11, blanket devices and devel for the first browser proof; uses the
private application home, Wayland, network and narrowly resolved download
grant; and adds audio, printing, smart cards and broader integration only in
their own reviewed increments.

**Replacing a seed with a source build changes nothing above the
recipe.** The manifest, identity, permissions, jail, store path shape and
every consumer stay as they are; the recipe stops consuming a pinned
archive and starts building from source, and `provenance` flips to
`source`. This is the property to protect in review: any design that
makes a seeded package *structurally* different from a source-built one
has broken it.


### B.4 Writable state stays in `$HOME`

Packages are shared between an application's runs; an application's own
data is not. Per-application state lives at:

```
~/.td/app/<name>/{home,config,cache,data,state}
```

bound into the jail as `$HOME` and the `XDG_*` directories (§C). td
spells this itself rather than borrowing upstream's `~/.var/app`, because
nothing reads it from outside the jail.

Keeping state in `$HOME` survived a falsification attempt worth
recording, because it is the argument someone will re-make: moving it to
a read-only volume was proposed on the ground that `$HOME` would
otherwise be the only user-writable persistent execution on an immutable
td. That is false — `td-sh`'s `read_profiles` sources `$HOME/.profile` on
every login shell (`td-sh/src/main.rs:298`), on the writable Btrfs
`/var`. uid-1000 persistence already exists, so moving application state
would not change whether an attacker can persist.

**Per-app uids (§L) are what change who can reach it.** Once each
application runs as its own uid, `~/.td/app/firefox` is owned by that uid
at mode 0700, so one application's escape no longer reads another's
cookies. That belongs to the identity workstream, and it is **not free of
privilege**: an unprivileged process may write only an identity
`uid_map`, so a distinct uid needs `CAP_SETUID` in the parent namespace,
and uid 1000 cannot `chown` a state directory to an unrelated uid without
`CAP_CHOWN` or idmapped mounts. `td-authd` (§L.1) is the natural home for
both as enumerated operations — `map-subuid` over a namespace the caller
already created, and the state chown — authorized once at **enrollment**
rather than prompting per launch, since a prompt on every application
start is exactly the fatigue §L.1's threat table refuses.

The state root is a **configuration value from the first landing**, never
a path baked into a manifest or into jail policy, so relocating it later
is not a migration. §X relies on that, and so does the package root.
The immutable `/etc/td-app.conf` now records the version-1 image contract:

```ini
format=1
package-root=/td/store
state-root=.td/app
registry=/etc/td-applications.tsv
launcher-table=/etc/td-launcher.tsv
```

The relative state root is resolved beneath the real user's home. Rung 7
does not create that writable directory; `td-jail` does so on first launch
once the ownership and confinement boundary exists. One exception is
deliberate: for a program that cannot start without a configuration (mail
and news, §D), `td-firstboot` creates the application's
`config` directory ahead of its first launch, at sysinit, in exactly the
shape the jail requires — 0700 directories and 0600 files owned by the
user, handed over through their own descriptors, written once and never
rewritten. The jail's ownership rules are unchanged: it still refuses state
that is not the user's.

The application-identity preparation supports private account homes at
`/var/lib/td/applications/APP_UID`, retaining the same relative jail layout.
Only an installed, validated application account consumes its reservation.
Firstboot moves existing state behind a root-owned home, converts ownership,
then publishes that home to the app; it preserves credential-store ownership
and the logical human identity. The restart, refusal and startup assumptions
are specified in `td-authd/DESIGN.md` under Application state preparation.
The stock image activates application accounts together with launch,
cgroups, grants and socket authorization (§L).


### B.5 Activation and state — there is no install

There is no install step and no installer binary for the packages in
the image (a Flathub application's cache is §W.9's and td-software's):
they are in the image; nothing is fetched, materialized or verified at
install time because there is no install time. What the earlier
per-user tier needed an installer for now happens in two other places:

| job | where it happens now |
|---|---|
| identity allocation | build time, in the recipe |
| the permission defaults | build time — part of the jail spec (§A.0) |
| the launcher and resolver tables | build time, compiled from every shipped package's builder-authenticated metadata |
| the state directory `~/.td/app/<name>/` | first launch, by `td-jail`; or at sysinit, by `td-firstboot`, for a program that needs a first configuration before it can start (§B.4) |
| the per-user permission *override* | on demand, at first edit — a separate file, so the default stays immutable |

**Widening a grant must stay visible.** A default that is immutable does
not make an override safe, so a launch reports any grant beyond the
package's declared defaults. A permission model whose widening is silent
is not a permission model.

**Every account sees the same applications**, which follows from one
shared store. Where one account should not see one application, the
answer is a per-user hide list read beside the launcher table — not a
per-user package tier.

**Collection** is the store's, not this design's: a package is reachable
while a deployment names it, and deployments are retained two deep.

`verify` and `fsck` verbs do not exist. The deployment's payload digests
are checked at publish and at boot, and the payload is a read-only
image; a userspace hash sweep would re-check it with a weaker mechanism. That is a statement
about *publish-time* integrity, and it is worth being exact: plain EROFS
is not dm-verity, so nothing authenticates each read at run time, and a
process that can rewrite the backing file defeats it. Applications are in
exactly the position of the kernel, the initramfs and td's own userland
in that respect — an attacker who can rewrite the image has already won
more than an application — so a verb that singled applications out would
be theatre rather than defence.

### B.6 Deliberately not built

Recorded as refusals with their reasons, so that a later reader reaching
for one has to argue past this rather than rediscover it:

| not built | why |
|---|---|
| **target-side OSTree client** (repo modes, `.filez`/`.dirtree`/`.dirmeta`, GVariant) | Refused in general. §B.3.1 selects a bounded deploy importer; §W.9 runs the same bounded reader on the target for signed Flathub applications only, with no repository modes, summary or installation machinery. |
| **runtime summary browsing, refs and updates** | Summary browsing stays refused. A mutable ref is never derivation input: no build reads a Flathub ref. §W.9's applications follow one declared ref per application and runtime, as a hint whose answer must pass its admission rules. |
| **OpenPGP verification** | Not in any application, launcher or service. td-app (§W.9), an applet run as an application's account, verifies each Flathub commit with the bounded single-packet verifier of §B.3.1 against the key compiled into td-net; nothing reads a keyring, armor, summary signature or trust database. |
| **HTTP/TLS on the target** | What fetches on the target is all applets of the target-built `td-net`, among them `td-fetchd` (§W.8), which a jailed application reaches over a socket under `sockets=fetch`; td-app (§W.9), which fetches an account's Flathub applications outside any jail; `td-rust` (§G), which downloads the pinned toolchain into an account's cache; Git's `git-remote-http` and `git-remote-https` helpers; and `td-curl`, a small download client also linked as `/bin/curl`, which says it is not curl. The applications themselves carry no TLS, resolve no names and hold no network; the control plane's `td-net` does this under the existing dependency exception, and the target's copy is the same tier rebuilt on the target toolchain. |
| **a target-side `fsck`/`verify` verb** | Refused. A package is in a read-only image admitted by a deployment manifest, so a userspace hash sweep would re-check it with a weaker mechanism (§B.5). This refusal has flipped three times as the layout moved, which is the entry's real content: **a refusal argued from a layout is only as settled as the layout.** |
| **OCI / container registries** | A second foreign format with the same objection as the first. The selected Firefox experiment uses Flathub's signed OSTree commits directly; an OCI translation would add a second parser without removing the first. |

### B.7 Reuse from the control plane

Much shorter than it was, since most of what would have been ported
served the repository client:

| source | decision |
|---|---|
| `builder/src/sandbox.rs` | **rewrite** as `td-jail` — the namespace mechanics are the model, but its build-user ids, offline network, `/gnu/store` paths and trust model are all wrong here |
| `builder/src/store.rs` | **read, do not port** — the store semantics are the control plane's, and with packages in the store there is nothing on the target that creates a store path |
| `builder/src/elf.rs` | **never** — see §G. Its debug handling stays in the builder; the read-only half (header parser, `PT_INTERP`, run-path and `DT_NEEDED` readers, the bounded link search, executable and static assertions) is `engine/src/elf.rs`, shared with the image build |
| `engine/src/rust_dist.rs`, `engine/src/elf_edit.rs`, `engine/src/tar.rs` | **reuse for pinned Rust downloads only** — §G; application admission never invokes the ELF writer |
| `engine/src/dynamic_application.rs`, `engine/src/ostree_deploy.rs`, `engine/src/elf.rs` | **reuse on the target for §W.9 alone** — the dynamic validator, the deploy materializer and the read-only ELF inspection they use, moved from the builder (the ELF readers lose their panicking indexing, nothing else) so `td-app` runs the implementation the image build ran on the pinned path; the materializer's no-replace publication is a parameter, so td-engine gains no syscall |
| `td-inflate/src/gzip.rs` | **shared bounded inflater in the control plane and target** — builder source extraction and the bounded deploy importer share this dependency-free, `no_std` gzip/raw-DEFLATE implementation; target callers also include td-util, PNG consumers and td-fetchd; the deploy importer decodes only authenticated Flathub objects |
| `net/src/http.rs`, `td-feed` | **reuse in the control plane, and on the target through `td-fetchd` and `td-app`** — exact immutable OSTree objects use td-net's bounded HTTP/TLS fetcher and a commit-specific authenticated local cache; the target's network clients are the same tier's fetch service (§W.8) and td-app's bounded Flathub reader (§W.9), and there is no target repository client |
| `builder/src/xz.rs`, `bzip2.rs`, `erofs.rs`, `tar.rs`, `oci.rs` | do not port — these serve source extraction or the image writer on the control plane |
| `builder/src/nar.rs` | **needed, but only in the control plane** — `read_nar` is how host mode materializes a package (§X.1). Nothing on the target extracts an archive. §X.6 records the arbitrary-file-write this design found in it, fixed on main before this landed |
| `engine` SHA-256 | **not needed** — nothing on the target hashes a package; the deployment's manifest is the integrity check |

### B.8 The sandboxed-application marker

A foreign prebuilt payload is admitted to the store by a **type**, not by
a location. The type exists because the safeguards it must not weaken
were built for a different threat: #469 is *undeclared* host ingress —
build-host bits leaking into recipes — which `AssertStatic`
(`recipes/src/types.rs:201`) reds by refusing a regained `PT_INTERP` or
`DT_NEEDED` on the pre-libc rungs. A reviewed pin is *declared* ingress.
A rule that cannot tell the two apart will either admit the leak or
refuse the pin.

**It is a recipe-level marker**, because there is nowhere else to put it:
`Recipe.outputs` (`recipes/src/types.rs:781`) is names-only and no recipe
calls it. It must also reach `Recipe::to_json`, or the rule is enforced
in only one of the two places a plan is built — `td-builder`'s own
`build_plan_auto` sees the emitted JSON and nothing else.

**It cannot reach it by riding the source pin, and that is a real
constraint rather than a detail of where to write the field.**
`Recipe::to_json` (`types.rs:1012`) deliberately drops `source_pins`, and
a test named `source_pins_are_recipe_metadata_not_build_json`
(`types.rs:1108`) exists to keep it dropped: a pin is how a recipe was
authored, and the build JSON is what a derivation hashes. Emitting pins
into it would change every derivation hash in the tree for a metadata
reason. So the taint still ORIGINATES at the pin — §B.8 needs that, for
the reasons below — and what crosses the boundary is a **derived
recipe-level flag**, computed from the pins during evaluation and emitted
as its own key. The pin is the source of truth; the flag is its shadow on
the side of the wall where `build_plan_auto` lives. A landing that adds
the field to the pin and stops has enforced half the rule and will pass
its own tests.

**Both halves have LANDED**, which is what that last sentence was
written to prevent: `SourcePin` carries `foreign`, `Recipe` derives its
own flag from the pins at the single funnel every pin reaches a recipe
through, and `to_json` emits `"foreign": true` — only when true, so
every recipe in the tree hashes exactly as it did and landing the mark
rebuilt nothing. Three things about the shape are worth recording
because each was a choice with an alternative:

- **The recipe's answer is COMPUTED from its pins, not cached beside
  them.** A builder method would be a second source of truth for a
  trust answer; so, it turned out, would a cached field, because
  `source_pins` is public and consumers hold it — appending to that
  vector, or flipping a mark on a pin already in it, desyncs a cache
  silently. Both cross-model reviewers found that independently. There
  is one source of truth and `is_foreign()` reads it.
  The taint is also STICKY under the pre-existing dedup: two pins under
  one key disagreeing about the answer is a conflict either arrival
  order could hide, so the mark joins the pin that is kept.
- **The pins name their marks in a ROSTER** rather than carrying
  `foreign: false` on all fifty-odd `PinDef`s, for UNSAFE.md's reason —
  the count is what a reviewer reads. A name-keyed roster has the hole
  this workstream has twice refused, a declaration that reaches nothing
  reading as enforcement, so the roster is checked to name pin KEYS and
  never aliases: `materialize` marks on the pin's own key, and a pin
  foreign under one name and ordinary under another is the same bytes
  admitted twice under two trust answers.
- **What the marker defends against is MISTAKE, not a hostile recipe
  author.** Recipes are compiled Rust in this tree, so anyone able to
  clear a mark could equally not declare the pin. The mark is a review
  artifact and a machine-checkable one; it is not a sandbox around the
  catalog, and reading it as one would be the same overclaim §B.8
  corrects elsewhere.

The roster was empty until the first application landed, which was exactly the
condition under which every test over it passed with the rule inverted. The
decision functions therefore still take their roster as an argument and are
driven with fixtures, including through the production lookup over a real pin
key. The real roster now contains exactly `ripgrep-seed-source`; tests
assert both the count and that it is the only marked pin. The wiring that supplies that roster remains pinned in source, so
replacing `FOREIGN` with an empty slice cannot silently return the seed to the
ordinary trust class.

The planning-time refusal that reads this mark landed after it, and the
containment edge and closure query after that; both are described below.
One thing none of them closes: the mark does not
cross into the four-column source-pin TSV that `td-feed` and the
control-plane bootstrap parse into their own pin types, so the
fetch/warm side cannot yet tell a foreign pin from an ordinary one.

**The taint starts at the source pin, not at the output.** Marking only
the finished package would leave the packaging recipe free to execute the
pinned foreign binary while building it, and would let a second recipe
consume the same archive and emit an *unmarked* output. So `foreign` is a
property of the fixed-output source pin, it propagates to every output
derived from it, and an unmarked descendant of a marked source is a
planning-time refusal in the shape `seed_digests.rs` already uses for
`provenance rejected`.

**The refusal has LANDED, in both places a plan is built**, and what it
enforces is the table below rather than the sentence above — because
those turn out to say different things. "An unmarked descendant of a
marked source" suggests the taint should SPREAD to the consumer; the
table says a marked path on `inputs`/`native_inputs` is *refused*, which
means there is no unmarked descendant to catch. A consumer that names a
payload as a tool does not become foreign, it does not build. The
sentence describes what would be needed if the tool channel admitted a
payload; the table is why it does not.

So marked-ness travels by RECIPE and the refusal reaches as far as the
graph does: `mid` naming a payload in `inputs` is refused, and so is
`top` naming `mid`, because `mid` never builds. Both plan builders
enforce it, which is the reason the derived flag had to reach the build
JSON at all: at eval, `classify_graph_inputs` refuses in the
`provenance rejected` shape; in `td-builder`, `auto_topo` refuses while
walking the emitted JSON, which is all that side ever sees. A `foreign`
key present but not a boolean is an ERROR there rather than "not
marked" — a restriction read from a damaged declaration must not fail
open.

The two channel rosters are named constants and asserted to partition
the same set, so a fourth declaration channel cannot be added to one
alone: added to the walk only, it is a path the table never rules on;
added to the refusal only, it is a path the plan never resolves.

**A marked PIN named as a tool is refused too**, and review is what
found that a recipe-level check alone missed the case this section names
FIRST. A recipe writing `.inputs(&["app-archive"])` for a marked pin has
the payload's own bytes staged as a seed source and builds from them —
and the pin attaches, so 3b-i marks the recipe for it. Nothing refused
the recipe that actually runs the payload; only a *consumer* of it would
have been, and there need not be one. That is precisely "the packaging
recipe free to execute the pinned foreign binary while building it",
arriving through the tool channel rather than through the output. So the
question asked per edge is "is this name a marked recipe OR a marked
pin". `source_input` is admitted only for the owning packaging recipe:
the recipe JSON carries a separate `foreignSource` mark, the assembler
withholds that archive from `TD_INPUT_MAP`, and `Unpack.input` reads it
through the local `{payload:<recipe>-source}` entry. That name is distinct from
the `sourceInput` pin key when a recipe renames or shares a source. The
entry may not also be listed explicitly in `payloadInputs`; only the
source-specific mark moves it to DATA. The aggregate `foreign` mark cannot make
that decision because it may come from some other attached pin.

That half is enforced where the CATALOG is known — at eval, plus a
catalog sweep — and **not** in `td-builder`, which cannot enforce it: a
pin's mark does not cross into the build JSON, so a non-owned input is
just a name the map resolves. It is the same gap as the source-pin TSV
above and closes with it. Until then the division is: `td-builder`
refuses a marked RECIPE on the tool channel, and the pin case is refused
before any recipe JSON exists.

**"Propagates to every output derived from it" cannot be read over the
`payload_inputs` edge, and review caught the two rules colliding exactly
where the design needs them not to.** The image recipe consumes an
application through that channel by construction, so unrestricted
propagation makes `root.erofs` — and therefore the deployment, and
therefore td — a marked foreign output, which is both absurd and the end
of the closure query that was the point. The distinction is real rather
than a carve-out: **a derived output is one built FROM a payload, and an
image is one that CONTAINS it.** Deriving takes the taint; containing
takes a different mark, `contains_payloads: {paths}`, which is what the
closure query reads for its provenance claim, "built from pinned sources
by the declared trust roots, apart from these".
A containment edge is exactly `payload_inputs` and nothing else, which
is why the channel had to exist before this rule could be stated: the
graph could not otherwise tell the two apart, and neither could a
reader.

**Both have LANDED over the recipe graph**, as `td-recipe-eval
payload-closure [TARGET…]` (default `system-x86-64`). It is PURE — it
reads the catalog and builds nothing — so it is a question anyone can ask
of a checkout. Rung 6 added the complementary built-byte query,
`td-recipe-eval application-closure TARGET`; the distinction remains
important because only the latter can prove a store edge created by `spec`.

`contains_payloads` is the ANSWER rather than a declared key — no output
carries a `{paths}` field, and grepping for one finds this paragraph and
the Rust function that computes it. It is COMPUTED from the graph for the
reason `is_foreign` is: a declared set is a second source of truth for a
trust answer, and the graph already carries the edge. What it names are
recipe NAMES, not store paths — a name resolves to a path only in a plan,
and a query that had to build one would not be answerable of a checkout.
The answer is two counts and a line per marked path, TAB-separated and
fixed-arity — shown aligned here, and a parser should split on tabs:

```text
members	66
unmarked	66
audited-seeds	59
payload	recipe	firefox
payload	pin	firefox-archive
```

The counts come out of one walk on purpose. With nothing marked the list
is empty, which is exactly what a query that walked nothing prints — so
`66 of 66` is what tells a true answer from a broken one, and `0 of 0`
is the shape a test refuses. It is the same empty-roster trap the mark
itself had, answered with a number rather than with a fixture.

**The second line is NOT spelled `source-bootstrapped`, and that is a
correction review forced rather than a wording preference.** The count is
members minus marked payloads, and members of this very closure are
prebuilt or built by prebuilt tools: `rust-toolchain` is the upstream Rust
release, the Debian build root compiles the source-built C members, and
`glibc-x86-64` and `gcc-runtime` import Debian runtime bytes. Both are td's
declared trust roots, which TRUST.md's claim names as its own exceptions —
"no foreign binary other than the Debian build root's tools and reviewed runtime exports, the
upstream Rust toolchain, the non-executable pinned upstream data below
and the device firmware after it" — and §B.8's mark is about APPLICATION payloads
and says nothing about them. A line spelled
`source-bootstrapped 66` would therefore deny something td declares, and
a reader parsing it as "nothing prebuilt is in here" would be wrong. So
the wire says `unmarked`, the design sentence stays what it is, and
`audited-seeds` — the distinct seed inputs the planning pass classified —
is printed beside it so the seeds are visible rather than absent.

A member built or imported in the Debian build root (TRUST.md, "Debian build root")
uses tools or bytes td did not build, so the answer names the root
beside it as a build-tool trust root, one fixed-arity line per such
member, after the payload lines:

```text
build-root	debian	linux-x86-64
```

It is still counted as `unmarked`: the mark is about application
payloads, and the kernel is compiled from its pinned source.

The two imported Debian runtime members additionally report
`upstream-runtime\tdebian\t<stem>`. They remain unmarked, like the
upstream Rust toolchain, but are not source-built. Static consumers inherit
their prebuilt code; a closure's runtime lines make that dependency visible.

Device firmware (TRUST.md, "Device firmware") a member stages is named
next, one `device-firmware\tlinux-firmware\t<pin>` line per pin; only
the `device-firmware` recipe may stage it. It is
unmarked and counted among the audited seeds, like pinned data, but it
is code a peripheral runs, so the answer says so rather than leaving it
inside the count. CPU microcode (TRUST.md, "CPU microcode") follows it,
one `cpu-microcode\tvendor\t<pin>` line per pin, staged only by the
`cpu-microcode` recipe, on the same terms for code the host CPU runs.

A marked pin is reported BESIDE the output built from it rather than
instead of it: the archive's bytes are a store path of their own, so the
two are two paths the claim does not cover. Neither is a closure MEMBER
in the count — a pin is bytes, not a recipe — so pins are listed and
members are divided.

The query REFUSES rather than reports when a marked path reached the
closure over a tool edge, and it does so by RUNNING the planning pass
rather than by re-checking after it: the same `classify_graph_inputs`
that decides provenance also carries the tool-channel refusal, so
"everything reported here arrived over a containment edge" is
established by the pass the query runs first. An earlier draft checked
it a second time in the reporting function, which after the
classification landed was a line the product could never reach.

What keeps the taint off the containment edge is one absence, and it is
asserted rather than assumed: `inputs`, `native_inputs` and
`source_input` all attach the named key's source pin to the recipe, and
`payload_inputs` does not. An image naming a payload as DATA is
therefore marked for nothing, which is what stops `root.erofs` — and the
deployment, and td — being a foreign output. The test uses a REAL pin
key, because with a made-up one nothing attaches on any channel and it
could not tell a channel that attaches from one that does not.

`td-builder` has no equivalent and is not getting one here, for the
reason 3b-ii recorded: a pin's mark does not cross into the build JSON,
so that side cannot answer the pin half at all. The query lives where
the catalog is known.

#### What "never a build input" can and cannot mean

Stated flatly it is **false**, and structurally so. The image recipe
declares everything the image contains in one input list and moves each
into the erofs tree by `{in:NAME}` template, so a shipped application
*must* appear there or it cannot be in `root.erofs`; `system-x86-64.rs`
states the rule itself — *"a store item reaches the erofs root by
CopyTree or StageRuntimeClosure; being a recipe INPUT only makes the path
resolvable at build time."* An application must likewise name its
runtime, or the spec cannot spell it.

Worse, the graph **cannot currently express the distinction**: `inputs`
and `native_inputs` are `.chain()`ed into one iterator by every consumer
(`check_runner.rs`'s `classify_graph_inputs`, `catalog_seed_universe`,
`builder/src/main.rs`'s `inputs_from_recipe_json`), and edges carry no
label saying *why* an input is there. A check would see "image recipe →
firefox" and be unable to tell payload from compiler.

So the marker adds a **separate declared channel** rather than a
predicate over the existing one:

| channel | permitted for a marked path | meaning |
|---|---|---|
| `payload_inputs` | **yes** | staged as data — copied into an image, or named as a runtime to be mounted. Never executed, never linked against |
| `inputs` / `native_inputs` | **refused** | the tool, compilation and execution channel — the ingress #469 exists to stop |

and the enforceable claim is **"never a tool, compilation or execution
input to a source-built output"**. The image-assembly and
runtime-reference edges are then ordinary `payload_inputs`, not exceptions
carved out of a rule they would otherwise break.

**Execution is not a graph property, and an argv scanner is not the
answer to it.** A step can name a payload legitimately and still run it:
`Step::Run`'s argv expands `{in:NAME}`, and the image recipe already
executes declared inputs this way. A draft answered that with a scanner
over every recipe's argv and templates, refusing any `payload_inputs`
path that reaches one — and a scanner is SYNTAX. A build tool that can
see the payload can concatenate the path, read it out of a file, walk the
store to find it, or exec something an earlier step already copied. Every
one of those satisfies the scanner.

**What actually enforces it is visibility: a marked payload is never
staged into a `Step::Run` sandbox at all.** Payload data resolve only for
the typed data operations — `Unpack`, `CopyTree`, `CopyFile`,
`StageRuntimeClosure`, and whatever spells a runtime path into a spec —
which are performed by the builder itself rather than by a program the
recipe chose. A step that
runs a command simply does not have the path in its filesystem, so
"never executed, never linked against" stops being a property to check
and becomes one the sandbox cannot express. That is the same move
`AssertStatic` makes: not "did anyone link against the host libc" but
"the host libc is not in there to link against".

**The argv/template scan has LANDED**, downgraded to what it is worth: a
cheap pure pass in `classify_graph_inputs` that catches the honest
mistake — a recipe naming a payload where it meant a tool — and reports
it at planning time with the recipe, step, field, payload name and line,
rather than as a step that fails inside a sandbox for no visible reason.
It is deliberately described as an audit rather than enforcement: the
separate input map and the `noexec` bind below remain the boundaries.
The pass is at `td-recipe-eval`'s production planning boundary; invoking
the runner-private `td-builder build-plan --auto` backend directly is
outside that boundary and still gets the expander's fail-closed error.

**The channel has LANDED (rung 3), and the paragraph above needed one
correction to become code.** "Never staged into a `Step::Run` sandbox at
all" is not implementable as written: every step of a build runs inside
ONE sandbox invocation, and `Unpack`/`CopyTree`/`StageRuntimeClosure`/
`CompileApplicationTables` are performed by `td-builder` *in that same
sandbox* — so a payload the data operations can read is necessarily mounted
while a `Step::Run` also runs. Per-step mount manipulation would close that,
and it would mean a new `unsafe` call site in `build.rs` outside the one the
control plane records. So the enforcement is split in two, and neither half is
a scan:

- **Resolution.** A payload is withheld from `TD_INPUT_MAP` at assembly
  and placed in `TD_PAYLOAD_MAP`. The outer spec compiler resolves an
  application's runtime through the declared payload set for every
  application-capable build system, then the sandbox strips the map before a
  non-mesboot package process starts. Such an application may declare exactly
  that runtime payload and no extra; mesboot reaches other payload data by a
  template token of its
  own, `{payload:NAME}`, which resolves ONLY in `Unpack`'s `input`,
  `CopyTree`'s `from`, `CopyFile`'s `file`, `StageRuntimeClosure`'s
  `roots`, and `CompileApplicationTables`' `packages` and `runtimes`. A
  command-bearing step has no name
  for a payload — `{payload:…}` there is an error, not a miss, and
  `{in:PAYLOAD}` is an error naming the rule rather than the ordinary
  "no such input", which would send a reader hunting a lock entry that
  was withheld on purpose. **A `glob:` argv element is confined to the
  build's own tree** as part of the same half, and review is what found
  that it had to be: `glob:` splices directory entries straight into
  argv, and `{in:<any input>}/..` is the store directory — so
  `glob:{in:zlib-x86-64}/../*-firefox-140` names a payload on a command line
  with no `{payload:}` and no `{in:PAYLOAD}`, defeating this bullet
  through a template that resolves something else entirely. Every
  `glob:` in the tree already reads `{root}`, so the confinement costs
  nothing; what it shows is that "has no name for a payload" is a claim
  about EVERY way argv is built, not only about the expander.
- **Execution.** A declared payload's sandbox bind is `ro,noexec`. That
  is the half the scanner could not be for DIRECT execution:
  concatenating the path, reading it out of a file, or walking the store
  all still find the bytes, and the kernel refuses to run them from
  there.

**`noexec` is not the whole property, and saying so is the point of
writing it here.** A `Step::Run` can copy the payload into `{out}` or
`/tmp` — both writable and executable — and run the copy; a script can
be handed to an interpreter, which never execs the file at all. So the
enforceable claim is *narrower* than "cannot be executed": it is that a
recipe cannot NAME a payload in a command, and cannot execute one where
it lies. What defeats the copy is the payload not being in the
filesystem during a Run step at all — the mechanism §B.8 originally
specified, which needs the per-step mount masking above and a new
`unsafe` call site to implement. Until that lands, the three mechanisms
are in DEPTH rather than complete: resolution stops the accident,
`noexec` stops the shortcut, and the marker plus the closure query
(rung 3's other half) are what make the remaining case auditable rather
than prevented. This is the same shape as §B.8's own "direct execution
outside a jail is not prevented" — a claim about the path td provides,
not about what the bytes cannot be made to do.

Refusals hold the channel shut at both ends, and they are at both ends
because a rule enforced only where a recipe is WRITTEN is a rule a
damaged derivation walks around. At declaration: a name in both
`payloadInputs` and `inputs`/`nativeInputs` is refused outright rather
than resolved by precedence. An explicitly duplicated `sourceInput` is
also refused: a marked source joins the data map from `foreignSource`,
while an ordinary source would still reach the build as `TD_SRC` — the
same channel through another door. A `payloadInputs` that is not an
array, or holds a non-string, is
refused rather than filtered, since a malformed declaration of a
restriction must never be read as an absent one; and an entry no lock
entry resolves is refused, because a declaration that reaches no path
reads as enforcement and is none. At the builder: a `TD_PAYLOAD_MAP`
present but malformed is an error rather than "no payloads", an entry
matching no closure item is an error, and the two maps are checked
disjoint by PATH — a payload aliased under an input name would resolve
for a command-bearing step, since the runtime resolver compares names.
The drv's environment is refused outright if any key repeats, because
its readers disagree about which copy wins: a variable asked for by
name answers with the first, while the environment handed to the build
keeps the last, so a `TD_PAYLOAD_MAP` written twice would plan the
mounts from one map and resolve `{payload:…}` from the other. The
Mesboot alone exposes the map through typed data steps. Other build systems may
declare exactly one payload only for an application's outer spec compiler, and
the map is stripped before their package process starts.

State the limits, since this section's whole method is to. `noexec`
stops execution and NOT linking — a compiler handed the path could still
link against what is there, which is why the mount plan (§C) rather than
this is what makes "never linked against" true at run time. Only the
DECLARED payload roots are marked, not their transitive closure: §B.8's
case rests on a foreign payload being self-contained, carrying none of
td's store hashes, and a marked runtime being its own declared payload —
a payload that did drag td-built dependencies in would leave those binds
executable. And the payload set travels in the drv's own `env`, so it is
hashed derivation data and cannot change without changing the
derivation; every new key is omitted when unset, so landing the channel
left every existing derivation hash byte-identical.

The pass does not borrow `shared.rs`'s `command_texts`: that helper
covers four of eighteen `Step` variants, is `#[cfg(test)]`, and omits
`Step::Run`'s `env` — exactly where an image recipe supplies `PATH`.
Instead an exhaustive match visits every field the builder's template
expander visits, including environment values, and deliberately skips
literal labels and `SubstituteText` edit text that the builder does not
expand. `{payload:NAME}` is admitted only in `Unpack.input`,
`CopyTree.from`, `CopyFile.file`, `StageRuntimeClosure.roots`, and
`CompileApplicationTables.packages` and `runtimes`; `{in:NAME}` cannot
launder a declared
payload through those fields either. That exhaustiveness makes a new
`Step` variant or field a compile failure until its template visibility
is decided, and the test table is checked against the production field
visitor and the builder's ordinary/data expansion-site counts. It is
still syntax; the point of the paragraph above is that it does not have
to be the mechanism.

#### Direct execution outside a jail is not prevented

A marked payload sits at a readable store path, so nothing stops
`execve` on it — a launcher is a convention, not a boundary, and
`/td/store` cannot be mounted `noexec` because td's own binaries are
there too. Three drafts of this subsection tried to close that with the
payload's own interpreter and each was refuted; the argument is recorded
because it is seductive and because the refutations are what a fourth
attempt has to beat.

*The argument.* A seed's `PT_INTERP` is `/lib64/ld-linux-x86-64.so.2`,
which resolves only inside the jail, where mount step 5 links `/lib64`
into the runtime at `/usr`. It does not resolve on td's image root — and
that much is true, though not for the reason a draft gave. It cited
`builder/src/elf.rs`'s interpreter retargeting, whose only production
caller is `toolchain_x86_64.rs`'s `relink_rust_interp` over `rustc`,
`rustdoc` and `cargo`, which were then Rust stage0 and excluded from final
closures. The real reason was that td's shipped userland is **statically
linked**, asserted by `Step::AssertStatic` in about twenty-eight
recipes; nothing in the image then had an interpreter at all. Same
conclusion, and the difference mattered because the stated reason would
survive td shipping one dynamically-linked binary and the real one would
not. Dynamically linked td userland and the on-demand Rust toolchain
executables carry td glibc's store loader as `PT_INTERP`, never `/lib64`;
the conclusion still holds because no seed's `/lib64` interpreter
resolves on the image root. So —
the argument went — a payload exec'd outside a jail fails `ENOENT`
before one instruction of its code runs.

*Four ways it does not hold.* **The loader is a program, and it is in
the store.** `ld-linux-x86-64.so.2 --library-path <runtime> <app>` loads
and runs an executable whose own `PT_INTERP` is never consulted; the
runtime ships that loader at a readable store path, so the bypass needs
nothing the payload does not already ship with. **A static executable
has no `PT_INTERP` at all** — `binfmt_elf` needs no interpreter for one,
so a Go binary or anything against musl runs with nothing to fail on.
**§0 hands every uid-1000 process the jail's own first move**: with
`USER_NS` on for the machine, anything can `unshare(CLONE_NEWUSER |
CLONE_NEWNS)` and bind a `/lib64` of its own, so "absent from the image
root" stops being a property of the machine and becomes one of a
namespace the attacker picks. And **a source-built package is strictly
worse off**, because its interpreter is a store path that exists by
construction.

**So the honest statement is the one §B.8 closes with: a marker is a
claim about provenance, and a jail is a claim about reach.** What runs
outside the jail is a uid-1000 process with exactly the authority the
invoking user already had — it reads that user's files because it IS
that user, not because confinement failed. td loses nothing it had; what
it does not get is a guarantee that the bytes cannot run except behind
§C, and no sentence anywhere may assume one. The `PT_INTERP` property is
still worth asserting, demoted to what it actually is: **a check that the
ordinary path is the jail** — the supervised launch reaches §C or fails, rather
than half-working outside it and leaving an operator to wonder which
happened.

*What would make the strong claim true*, so a later landing amends a plan
rather than inventing one: per-app uids with each payload readable only
to its own, or a payload subtree bound `noexec` that td's own binaries do
not live under. Both are real mechanisms and neither is here. Until one
is, **`AGENTS.md` says "applications are RUN behind td's boundaries",
never "can only run" behind them.**

Deliberately **not** done: retargeting a payload's interpreter into the
store the way the upstream Rust toolchain's is. That would make the
payload no longer the pinned bytes, and it is the jail's job to supply
the runtime.

#### The library check is a smoke test, and is stated as one

`DT_NEEDED` holds sonames, not paths. Resolution depends on
`RPATH`/`RUNPATH`, `$ORIGIN`, the loader cache and the mount namespace,
and `dlopen` is invisible to any static scan — Firefox dlopens ffmpeg and
NSS, glibc dlopens NSS modules driven by the `/etc/nsswitch.conf` the
mount plan writes, and `StageRuntimeClosure`'s own documentation already
records that *"script interpreters and data-only `dlopen` paths are
outside this step's graph"*.

So the check is: every `DT_NEEDED` soname is satisfied somewhere in the
**application ∪ runtime** closure — not "inside the runtime", since
application-private DSOs under `/app/lib` are ordinary and legitimate.
The *guarantee* comes from the mount plan, not the scan: inside the jail
there is no host filesystem and no td `/usr`, so there is nothing else
the loader could bind to. The scan catches a package that would fail at
launch; the namespace is what makes it safe. Calling it "`AssertStatic`'s
inverse" would overstate it by an order of magnitude — that is a per-file
header check with no graph view.

#### The closure query, and the edge it would otherwise miss

Assertion 3 — that a closure query can answer *"built from pinned sources
by the declared trust roots, apart from these marked paths"* — is buildable
today: `store_db_read.rs`'s `closure`/`closure_roots` are the machinery,
and the payload mark's propagation is the precedent.

One gap has to be closed for it to be true. td discovers closure edges by
**scanning output bytes for store hashes** (`builder/src/scan.rs`), and a
self-contained foreign payload contains none of td's. The
application→runtime edge therefore exists only if the recipe-generated
spec spells the runtime's **full store path** — so it must, and §A.0 says
so. A spec naming the runtime by short name would leave the closure
under-reporting and a future collector free to reclaim a live runtime.

**Both halves have now landed.** `payload-closure` walks declared edges in the
catalog; it never opens the store DB and never scans a byte. Everything that
follows from that:

- It is answerable of a checkout, with nothing built — which is what
  makes it useful before the first application exists, and is why it is
  the half taken first.
- It cannot see the edge above. A spec that named its runtime by short
  name would still be *declared* as a `payload_inputs` edge, so this
  query counts the runtime while the built closure omits it. The recipe
  answer and the store answer would disagree, and only the store one is
  about what a collector will do.
- It is therefore not the collector proof. `application-closure TARGET` builds
  an application, reads its canonical `spec`, asks `td-builder store-closure`
  for the root in the accumulating td store DB, and refuses unless the app root
  and the exact runtime output selected by the declared payload edge are both
  present. It also binds every graph-marked recipe and pin to the output or seed
  path the same plan selected, reporting each as `retained` or `build-only`.

For the first seed the result is two retained store members: `ripgrep-seed` and
`empty-runtime`. The foreign recipe output is retained and the pinned upstream
archive is correctly `build-only`: the recipe copied its authenticated bytes
into the package, so the archive remains a provenance input but is not a live
runtime reference. This distinction is why the query prints both the registered
store closure and the reviewed graph marks instead of pretending every build
input is a collector edge. A short runtime name, a mismatched store output, a
missing DB edge, or a missing reviewed pin mapping is a refusal.

Its output is TAB-separated and exposes both answers explicitly:

```text
members	2
unmarked	1
recipe-members	2
audited-seeds	1
application	ripgrep-seed	/td/store/<hash>-ripgrep-seed-15.2.0
runtime	empty-runtime	/td/store/<hash>-empty-runtime-1
store	/td/store/<hash>-empty-runtime-1
store	/td/store/<hash>-ripgrep-seed-15.2.0
payload	recipe	ripgrep-seed	/td/store/<hash>-ripgrep-seed-15.2.0	retained
payload	pin	ripgrep-seed-source	/td/store/<hash>-ripgrep-seed-source	build-only
```

A closure member built in the Debian build root adds the same
three-field `build-root	debian	<stem>` line the closure query prints,
after the payload lines.

#### Metadata, exports, and what the marker does not do

The payload's metadata is normalized at build: no setuid or setgid bits,
no file capabilities, no security xattrs, no device nodes, no symlink
escaping the tree. Foreign `exports/` bytes are not trusted. The launcher row
is the first exception only because the outer builder creates it from typed
recipe metadata after the package namespace has gone; its name is checked
against reserved names and the `/bin` applet farms (§A.0), so a foreign package
cannot claim `sh`.

The fourth assertion is the ordinary one: a **reviewed pin with a
compiled expected digest**, so adding an application is a reviewed line
like every other seed.

**The marker does not make the payload trusted, sandboxed or safe** — §C
does that at run time, and a marker is a claim about provenance where a
jail is a claim about reach.

**And it does not make a seeded package structurally different from a
source-built one**, which §B.3 requires. The marker is *metadata on the
recipe*: the manifest, spec, layout, identity, permissions and jail are
identical either way. A source-built package satisfies neither the
interpreter assertion nor the payload-channel restriction, and does not
need to — it is not foreign. What §B.3 protects is the shape of the
package and everything above it, and that is untouched.

## C. `td-jail` — the sandbox

### Namespaces

After the proved application containment above, one `unshare(2)` in
single-threaded stage 1:

```
CLONE_NEWUSER | CLONE_NEWNS | CLONE_NEWPID | CLONE_NEWUTS [| CLONE_NEWNET]
```

All in one call so the pid namespace is owned by the new user namespace —
the kernel applies `NEWUSER` first, which is what grants the capability
for the rest. `NEWNET` only when metadata lacks `shared=network` (Firefox
has it, so Firefox keeps td's stack). Stage 1 reads back that an isolated
network changed or that a declared shared network did not. Only in the
fresh namespace is loopback **brought up** with a pinned
`SIOCGIFFLAGS`/`SIOCSIFFLAGS` pair on the name `lo` — leaving it down
turns "no internet" into "no sockets" for every app with a localhost
helper, while issuing that ioctl against td's shared stack would mutate
host policy. Stage 2 isolates IPC before workload execution (§0). uid/gid maps are **identity** — `1000
1000 1` — because an app that sees uid 0 mis-chowns its own files, and
`setgroups` is denied *before* the gid_map write (CVE-2014-8989); that
ordering is ported verbatim from `map_userns_id`.

### Mount plan

Stage 1 prepares the new root and performs the privileged entries below
that do not depend on inhabiting the child PID namespace. Before the
safe-`Command` re-exec it makes exactly `CAP_SYS_ADMIN` inheritable and
ambient, then drops and reads back the complete bounding set while
`CAP_SETPCAP` remains effective. Stage 2 reads back the exact one-capability
state and empty bounding set, mounts the fresh procfs for its own PID
namespace while the old procfs is still visible, pivots into the prepared
root, then drops every remaining capability before policy finalization.
The landed application path implements both the closed static/empty-runtime
subset and the reviewed Firefox/Freedesktop 25.08 dynamic pair. It provides
`/app`, `/usr`, fresh `/proc`,
the minimal `/dev`, a selective immutable `/etc`, tmpfs `/run`, the exact
Wayland socket, the session bus socket of step 12, the fetch service's
directory under `sockets=fetch`, the five persistent state directories, and
either a read-back-up loopback interface in an otherwise-empty
network namespace or the unchanged td network namespace selected by
`shared=network`. It deliberately
leaves `/sys`, `/var/lib`, `/var/cache`, `.flatpak-info`, extension
mounts, and mutable permission overrides absent. It accepts exactly optional
`shared=network`, `sockets=wayland`, `sockets=pulseaudio` (§K),
`sockets=fetch` (§W.8), `devices=tty`, the closed filesystem subset below,
resource limits, and `[Session Bus Policy]` `own`
entries, which it forwards to the broker at registration and does not itself
act on; any other policy is
refused, and the refusal names the request so an operator holding a permission
file learns which line to change. Sharing is direct access to td's network
stack, not mediation. A shared-network launch binds td-netd's direct regular
`/run/resolv.conf` read-only when it exists; an isolated launch never exposes
it. Later rungs fill the remaining named rows without making their absence a
degraded launch mode.

The bus is bound unconditionally and is deliberately not a `sockets=`
permission, which is what step 12 has said since it was written. It is
also the one landed row whose enclosing claim — that the broker is the
policy — is now PARTLY a description of what runs rather than wholly a
target: today's td-busd resolves a per-jail identity at accept, filters
what each caller may see, address and own, honours the `own` entries
this row forwards, and filters matched broadcasts per recipient. Its
PRESENCE is a launch precondition as well: `plan_launch` resolves the
socket before the jail unshares, so a missing or non-socket
`/run/td-bus/1000/bus` fails the launch of every application, including
one that never opens D-Bus. §D records what all of that costs.

The compiled application environment crosses the internal exec only as
bounded, canonical argv data:
stage 2 starts empty and applies those entries only to the final child after
its capability and seccomp readbacks. The internal argv also carries the
one-use stage proof token. Before spawning the application, PID 1 becomes
non-dumpable, which denies the unprivileged child access to PID 1's
`fd`, `exe`, and `environ` procfs entries. Linux leaves `/proc/1/cmdline`
readable, so the stage-2 argv must never contain a secret.
The entry arguments and environment are applied to the child and remain
application-visible, so their values must never be treated as secrets. The app
cannot reopen PID 1's executable or proof descriptor, has no td-jail binary in
its namespace, and cannot create the required namespaces after the filter. In
launch mode, stage 2 receives its
proof pipe on stdin, null stdout and one bounded diagnostic pipe on stderr.
After its readbacks it makes PID 1 non-dumpable and verifies that state, opens
the application's null descriptors, and spawns it. PID 1 retains the proof
reader and bounded diagnostic writer: a filtered watcher treats proof EOF as
stage-1 death and terminates the namespace, while the diagnostic remains live
through the application's final status. PID 1 is non-dumpable before the child
exists, so the same-UID application cannot reopen either descriptor through
procfs. A separate trusted Firefox evidence unit probes post-document-frame
readiness, the exact compositor high-water record, the cgroup policy, and a
process with Firefox's exact `-contentproc` role token in the same cgroup. It
skips a process whose bounded cmdline or cgroup membership cannot be read or
changes during the scan, then fails only if no stable same-cgroup process
carries the exact NUL-delimited token. This makes ordinary exit and PID reuse
fail closed without letting one transient process hide a live content role. It
atomically publishes the root-owned
evidence file, emits all three Firefox readiness markers, then atomically
publishes a distinct completion record that releases the autotest greeter.
Its bounded cheap polling covers a second Firefox cold-start attempt without
inheriting td-svc's exponential restart backoff. Once the cheap probes pass,
the unit allows at most three Firefox support sessions, each with one 60-second
end-to-end deadline. The greeter's separate allowance includes both those
sessions and the first Firefox ready timeout that can elapse before the
evidence unit starts. Deployment success does not depend on Firefox or its
mutable state. Once deployment health has finished, missing evidence or
completion releases the greeter when that complete bounded allowance expires,
so QEMU reports the missing marker instead of waiting for the full boot
ceiling. Firefox receives null stdout and stderr from td-jail, so it cannot
forge the console marker. Confinement failures instead use phase-specific
exits 70--74
for status/capability, procfs/host-boundary, mount, loopback, and filesystem
grant verification;
PID 1 reports the raw application status through td-jail's bounded diagnostic.
The old fixture was deliberately both autostarted and present in the launcher,
so a button press could create a second instance over the same state roots.
Firefox is stateful and does not inherit that policy. Its supervised service
owns the one instance, started on request or under the oracle's token
(§W.9); the compositor retains only matching mapped surface keys after
readiness, and activating the Firefox card switches to and focuses one of
those surfaces. If none is mapped, the card asks root to start the
service (`0d`) and never starts a jail itself. There is no direct
`/bin/firefox` (§A.0), but nothing yet stops a second launch under
Firefox's own account from starting another instance: no single-instance
admission lock has landed.

Probe mode alone overlays one read-only executable bind at
`/tmp/td-jail-reaper-probe` after mounting `/tmp` noexec. It is the current
trusted `td-jail` inode, source-identity checked before the old root is detached,
and exists only long enough to prove that PID 1 naturally reaps a direct child
and its orphan, terminates and reaps a second long-lived orphan through the
production survivor-cleanup path, then force-kills and reaps a third through
the same hard-phase implementation. Application mode never creates that mount,
so its entire `/tmp` remains noexec.

Every bind is read-only unless marked **rw**, and a failed read-only remount
on a load-bearing bind is fatal, never degraded:

```
 0  CLOSE every inherited descriptor above 2, and REPLACE 0/1/2 with
        /dev/null or the caller's declared pipes. See "descriptors and
        the terminal" below: this step is not tidiness, it is the step
        without which every other one is decoration.
 1  mount MS_REC|MS_PRIVATE on /
 2  tmpfs <newroot>, mode 0755, nosuid/nodev where compatible
 3  /app   <- app deploy files/                ro, nosuid, nodev
 4  /usr   <- runtime deploy files/            ro, nosuid, nodev
 5  apps on the dynamic runtime only: /bin /sbin /lib /lib64 -> exact
        symlinks into usr/, with or without a package library path.
        Static empty-runtime apps omit the four aliases.
 6  /etc   tmpfs, populated selectively from the runtime's usr/etc, then
        immutable. The closed runtime allowlist is dconf, fonts, gtk-3.0,
        gtk-4.0, ld.so.cache, ld.so.conf, ld.so.conf.d, pango, pulse,
        vulkan and xdg; a present entry must be one direct regular file or
        directory, and each bind plus every nested mount is read-only,
        nosuid, nodev and noexec. Unknown runtime entries remain absent from
        /etc; the complete immutable runtime remains available below /usr/etc.
        td owns passwd, group, hosts, hostname, localtime, machine-id,
        resolv.conf, nsswitch.conf and ssl/certs/ca-certificates.crt.
        Identity and name files are synthesized into the tmpfs; machine-id
        is the validated per-application value from private state; the CA
        file is a read-only bind of the image's pinned store artifact;
        resolv.conf is a read-only bind only for shared network and only
        when td-netd produced it; localtime is a read-only bind of the
        runtime's own compiled zone for the name the system's
        /etc/timezone carries, and absent entirely when nothing names a
        zone.
 7  extension mounts at authenticated extension-point directories
 8  /proc  mount point prepared by stage 1; after step 15, stage 2 mounts
        a fresh procfs for the namespace where it is PID 1, before the
        pivot while the old procfs is still fully visible (required by
        the kernel's unprivileged-userns `mount_too_revealing` rule),
        nosuid/nodev/noexec, then masks sys, sysrq-trigger, irq, bus,
        acpi, scsi, kcore, keys,
        timer_list, sched_debug, latency_stats -- as step 9 masks, and
        for step 9's reason. Most are already closed by DAC here (uid 0
        is unmapped by the identity map), but this section enumerates
        rather than resting on an incidental permission, and it does
        enumerate for /sys.
 9  /sys   RECURSIVE-BIND of the host /sys, read-only; debug, security,
        bpf, firmware AND fs/cgroup masked by over-mounting each with an
        empty ro tmpfs. cgroup is the one an earlier draft left off and
        it is not decoration: §P delegates a subtree that uid 1000 may
        WRITE, so an unmasked view lets the app move its own pid into a
        sibling cgroup and leave the memory.max §P put it under -- the
        cap defeated with memory.events reporting nothing. It is also a
        submount of a recursive bind, so the read-only remount below
        applies to it and the mask is what makes that moot.
        A FRESH `mount -t sysfs` is NOT possible here: the kernel refuses
        it in a user namespace that does not also own the network
        namespace, and `shared=network` apps (Firefox) omit CLONE_NEWNET.
        Bind-and-mask is therefore the only form that works for both
        cases, so it is the only form used.
10  /dev   tmpfs 0755, nosuid/noexec, containing ONLY bind-mounted host
        nodes:
        null zero full random urandom, plus tty (5,0) under `devices=tty`
        ONLY — see "descriptors and the terminal"
        /dev/pts  devpts newinstance,ptmxmode=0666,mode=0620,gid=1000
        /dev/ptmx -> pts/ptmx
        /dev/shm  tmpfs rw, 512 MiB ceiling
        /dev/fd -> /proc/self/fd, stdin/stdout/stderr symlinks
        NO fb0, NO input/*, NO kmsg, NO disks, NO /dev/snd (the app's only
        route to sound is td-audio's socket — §K)
        `devices=dri` is PARSED and REFUSED with a named diagnostic from
        the first landing, so honouring it later (binding renderD128 only,
        never card0) is a policy-table flip, not a parser change (§M)
11  /tmp, /var/tmp   tmpfs rw 1777, noexec, 256 MiB ceiling each;
        /var/lib, /var/cache  empty tmpfs
12  /run   tmpfs, 64 MiB ceiling;  /run/user/1000 mode 0700
        wayland-0 <- bind, when sockets=wayland
        bus       <- bind, ALWAYS (the broker is the policy, not the mount)
        td-fetch/ <- bind, when sockets=fetch (td-fetchd's directory, §W.8)
13  /.flatpak-info  <- ro bind of a file on a jail-created tmpfs, written
        and remounted ro BEFORE pivot_root;  /run/flatpak-info -> it.
        NOT a file under the rw $HOME bind of step 14: a read-only bind
        exposes the inode's current contents, so an app that could
        rewrite the source would rewrite what every reader sees. Nothing
        AUTHENTICATES with it (§E says why), so this is about the app
        not lying to itself and to host tooling rather than about a
        boundary -- but a file the reader can edit is not worth writing.
14  $HOME (/home/td)  <- bind of ~/.td/app/<name>/home         rw
        /home/td/.config       <- bind of  .../<name>/config  rw
        /home/td/.cache        <- bind of  .../<name>/cache   rw
        /home/td/.local/share  <- bind of  .../<name>/data    rw
        /home/td/.local/state  <- bind of  .../<name>/state   rw
        (the five siblings of §B.4, each at the XDG path the
        environment names -- binding their PARENT as $HOME instead
        would leave all five unreachable and every XDG_* pointing at
        a fresh empty dotdir, which an earlier draft of this step did)
    Each granted --filesystem is a separate bind at its declared jail target;
    an absolute target need not be below $HOME.
15  stage 1 makes exactly `CAP_SYS_ADMIN` inheritable and ambient, drops
    every bounding bit while `CAP_SETPCAP` remains effective, reads the
    bounding set back empty, then spawns stage 2. Stage 2 reads back
    effective/permitted/inheritable/ambient = exactly `CAP_SYS_ADMIN`
    and bounding = empty; mkdir <newroot>/oldroot (pivot_root requires
    put_old to EXIST and to
    be under new_root; newroot is a fresh tmpfs, so nothing else makes it)
    mount the fresh procfs at <newroot>/proc while the old procfs is
    still visible;
    pivot_root(newroot, newroot/oldroot); chdir /; umount2(/oldroot,
    MNT_DETACH); rmdir /oldroot; perform step 8's procfs masks
16  PR_CAP_AMBIENT_CLEAR_ALL; capset permitted/effective/inheritable
    empty; then read back capget, PR_CAPBSET_READ per bit, and
    PR_CAP_AMBIENT_IS_SET -- capget does NOT return the ambient set, so it
    is the one that needs its own question
17  PR_SET_NO_NEW_PRIVS, then PR_GET_NO_NEW_PRIVS readback
18  seccomp(SECCOMP_SET_MODE_FILTER, flags, &prog), where flags is zero
    except for the dedicated Firefox seccomp-audit proof variant's compiled
    SECCOMP_FILTER_FLAG_LOG value
19  READBACK: /proc/self/status says NoNewPrivs: 1 and Seccomp: 2,
    or stage 2 refuses to spawn anything
20  spawn argv (the seccomp-audit proof variant starts its fixed helper
    trampoline, which issues the blocked calls and execs the authenticated
    Firefox entry in place); wait4(-1) as the namespace's reaper until the
    direct entry
    exits; preserve that status; kill(-1, SIGTERM), poll/reap for at most two
    seconds, then repeatedly kill(-1, SIGKILL) while polling/reaping for at
    most two more seconds; if PID 1 still has not observed ECHILD, fail and
    let PID namespace teardown provide the final hard stop
```

The two deadlines bound PID 1's polling, not kernel completion for a task in
uninterruptible sleep. Backgrounding work does not detach it from this
lifecycle; once the direct entry exits, every remaining descendant is a
survivor.

`pivot_root` and not `chroot`: chroot is escapable by design for a
process that can chdir out through a descriptor, and it keeps the old
root alive in the mount table. The `MNT_DETACH` is what actually removes
the host filesystem from the app's world.

**Descriptors and the terminal — two escapes the earlier draft left
open, and the second was a claim rather than an oversight.**

*An inherited descriptor outlives `pivot_root`.* Detaching the old root
removes it from the mount *table*; it does nothing to a descriptor
already open on it. A directory fd inherited from the launcher's caller is a
working handle to the host filesystem — `openat` from it walks anywhere,
and `fchdir` to it puts the process's cwd outside the new root, which is
precisely the chroot escape the paragraph above says `pivot_root` avoids.
The same is true of an inherited socket, and worse of an inherited
terminal. So **step 0 closes them**, and it must run in *stage 1 before
it spawns stage 2*, so that nothing unintended is ever in stage 2's
table: enumerate `/proc/self/fd`, close everything above 2 that the jail
did not itself create, and replace 0/1/2. `CLOEXEC` alone is not
sufficient — the caller controls whether its descriptors carry it, and a
jail whose confinement depends on its invoker's hygiene is not a jail.
This is one of the few places where the correct implementation is a loop
over `/proc/self/fd` rather than anything clever, and where getting it
wrong is invisible in every test that does not deliberately leak a
descriptor into the launch. §H owes it exactly that test.

**The caller's directory reaches the entry as a NAME, never as a
descriptor.** An operator who runs a launcher from a directory expects the
program to start there, and the rule above is exactly why that cannot be
done by carrying the caller's directory handle across: an inherited
directory fd is the escape step 0 exists to close. So stage 1 reads its
own directory as a path while it still stands in it — before the unshare
and the mount plan make the answer unreadable — maps that path through the
grant that binds it, and passes the RESULT, a path in the jail's own
namespace, to stage 2 as one more word. The deepest containing grant
spells it, for the reason the next paragraph but one gives.

**Which side enforces what is worth stating exactly, because the
containment is stage 1's and not stage 2's.** Stage 1 derives the word
from a grant it has already resolved and holds itself to the wire format,
so a name it cannot carry — not UTF-8, or past the length bound — becomes
no directory rather than a launch stage 2 would refuse. Stage 2 checks the
SHAPE of the word, a bounded canonical absolute path that is not root, and
then tries to start the entry there. It does not verify that the path lies
under a grant target. So "only somewhere the policy already granted" rests
on stage 1's derivation, and stage 2's check is a structural backstop
rather than the boundary.

**The attempt is the check, and the fallback is real.** A readback could
not promise more than an attempt: `stat` succeeds without the search bit
that `chdir` needs, so a directory the entry's identity cannot enter would
pass every check and still fail, and the directory can be replaced between
the check and the use. So the entry is started in the directory and, if
that fails for any reason, started once more from stage 2's own `/`. A
spawn reports its failure before the entry ever execs, so the fallback
costs one fork and can never run the entry twice. A caller who stood
outside every grant, whose directory the mount plan did not place, or
whose directory the entry cannot enter is therefore not a failed launch:
the entry keeps `/`, which is where every launch started before this.

**Exactly one grant can ever answer.** Admitted grants never overlap: an
exact duplicate is merged, and any other pair overlapping in source or in
target is refused outright when the policy is resolved. So two sources can
never both be ancestors of the caller, and no target can nest inside
another — which is what rules out the case that would otherwise matter
here, a caller under an outer grant mapping onto an inner grant's mount
and starting the entry somewhere real and granted but not where the
operator stood. The mapping still takes the deepest match rather than the
first, so it stays correct for a grant set built directly rather than
resolved.

**One residual**, and it predates this: stage 2 inherits stage 1's
directory until `enter_mount_plan` sets `/`. No untrusted code runs in
that window, and it is why the two cleanup helpers name their `/`
explicitly.

**"That the jail did not itself create" is doing real work in that
sentence, and stage 1 holds exactly two such descriptors — which fixes
their order.** The close loop runs FIRST, and the pipe is created after
it; a pipe made before the sweep is a pipe the sweep closes, and stage 2
then reads EOF and concludes its parent is dead before it has done
anything. The broker connection is the other, and it goes the other way:
it must be closed BEFORE stage 2 is spawned, and not merely marked
`CLOEXEC`. A safe `Command` does exec stage 2 and close-on-exec is a
backstop, but closing the broker connection before spawn makes the
authority absent even if process creation fails before that boundary.
Leaking it would hand the confined side the channel that completes
registrations, which is the one channel in this design whose whole
authority is that only stage 1 has it. So: sweep,
create the pipe, register, close the broker connection, spawn. Stage 2
performs no sweep of its own — the pipe is the only descriptor it is
given above stdio, and a second blind loop would have to exempt it.

*The "no controlling terminal" claim was false.* Surface #9's original
exclusion said an app got no controlling terminal and therefore needed no
`setsid(2)`/`TIOCSCTTY`, but a controlling terminal is a property of the
**session**. Before the fixes in this section, stage 2 inherited the launcher's
session, the mount plan bound `/dev/tty`, and inherited descriptors survived.
An app could therefore reach the operator's terminal. Removing `/dev/tty` and
closing every inherited descriptor fixed the direct paths; the
application-containment bootstrap fixes the signal and future-reacquisition
path.

The remaining third is now closed before authority resolution. A later-born
stage 1 first recognizes one special safe input: non-terminal stdin and a
no-terminal process group whose id is the exact waiting parent's pid. It stays in and reads back that
group so td-svc's recorded stop containment continues to cover stage 1, stage
2 and the application. Otherwise it enters and proves its own session while
its waiting parent keeps the launch lifecycle. Terminal-generated signals and
console containment do not reach that detached tree after the readback; a
console snapshot that names stage 1 before detachment may still deliver its
already-selected signal, and the parent-death/cleanup path handles it.
`CommandExt`'s stable `process_group` is only `setpgid` and would not provide
the terminal boundary.

**`devices=tty` — the fresh-terminal grant.** The containment bootstrap
prevents accidental access; this grant defines deliberate acquisition, and
what is acquired is a fresh terminal, never the operator's. Stage 1, which
the bootstrap has already made the leader of a detached no-terminal session,
requires its own stdin, stdout and stderr to be one open Unix98
pseudo-terminal slave (major 136–143; a console or serial line is refused;
and the same filesystem and inode, since two devpts instances can number a
slave alike), asserts that it leads its session, issues exactly one
`TIOCSCTTY` with argument 0 on stdin, and reads back from `/proc/self/stat`
that its session and process group are unchanged and its
controlling-terminal field decodes to that device. What the kernel enforces
for the zero argument is exact: a terminal *some session owns* is refused,
and stage 1 never steals. A shell's terminal is owned because td-term's
default shell leads a session on it; so a terminal application whose
stdio is a td-term shell's terminal fails with a diagnostic naming
td-term's `--command`, the path that produces a session-less pty for
exactly this purpose
(`td-term/DESIGN.md` §4). "Never the operator's" therefore rests on
that session: a shell started with `--command /bin/sh` leads no session, its
pty is unowned, and an application launched from it would acquire and share
that terminal. Terminal stdin always selects the new-session path, even
when inherited from a supervisor group. It happens before registration, namespaces and the
cgroup, so a refusal costs nothing to unwind, and the cgroup cleanup tree,
which outlives the jail, gets no duplicate of the terminal. The terminal
reaches stage 2 as its stdout, a clone of the stdin `TIOCSCTTY` acted on
taken after the descriptor sweep so the sweep exempts nothing; stage 2, in
the same session, proves before it mounts anything that this descriptor is
the pseudo-terminal slave its own procfs field names, binds `/dev/tty` (5,0)
read-only beside the five fixed nodes, and gives the entry three clones as
stdin, stdout and stderr. Without the grant a launch's stage 2 proves the
field is zero and its stdout is the null device, and `/dev/tty` is absent;
the transition probe, which runs in its caller's session, asserts nothing
about terminals. Stage 1, stage 2 and the entry share one process group,
which is the terminal's foreground group by construction: `SIGWINCH` reaches
the application, and a `^C` or hangup reaches stage 1 too, whose default
disposition tears the jail down through the parent-death protocol, whatever
the application's own handler did. A terminal application that handles `^C`
itself must therefore disable `ISIG`, as every raw-mode program does;
cooked-mode `SIGINT` handling waits on stage 1 being able to ignore terminal
signals, which needs a signal-disposition syscall this crate does not
confine yet. `TIOCSPGRP` is not issued and job control inside the jail is
not a goal. The launcher's `TERM` is forwarded under the closed grammar
`[A-Za-z0-9._+-]{1,64}` beside `TERMINFO=/etc/terminfo`, and the one
description the image's database holds for that name is bound read-only at
`/etc/terminfo/<c>/<name>`, which stage 2 proves is the database's only
entry and requires to be at mode `0444`. A bind shows the store file's own
mode, and the image keeps the packed entry at that mode after its writable
staging copy, because an entry left at `0644` refuses every terminal launch:
that was the terminal applications' first boot. The rule is general: a store
file the jail admits at a fixed mode is restored to that mode by the image's
mode-fixing step, since the builder's staging copy and a NAR restore both
leave it writable, and the root-tree check reads the mode back. An absent or
ill-formed name, or one the database does not describe, refuses the launch.
A spec that sets `TERM` or `TERMINFO` is refused by the compiler and again
by the launcher, and the two derived entries sit outside the compiled spec's
ceilings. Host mode has no database and refuses the grant. The seccomp
filter is unchanged: `TIOCSTI` and `TIOCLINUX`, the requests that reach
another terminal, stay denied. The tty-driver requests an application may
issue on a terminal of its own — `TIOCSETD`, `TCSETS`, `TIOCSWINSZ` and the
rest — were reachable before the grant through the `/dev/ptmx` every jail
binds, so the grant adds a descriptor on td-term's pty and no new kernel
surface. A terminal application still declares `sockets=wayland`, which the
launch requires of every application and which it may leave unused.

*A read-only bind is not recursive, and neither is a read-only remount.*
Binding a granted directory `:ro` makes that mount read-only and says
nothing about mounts nested underneath it, which come across writable
under `MS_REC` — so `--filesystem=$HOME` over a home directory with a
removable-media or network mount beneath it grants write access the
policy did not. `mount_setattr(AT_RECURSIVE)` is the one-call answer and
is deliberately not on surface #9 (the filter denies it, and adding it
would be an amendment). So the jail **enumerates**: after each recursive
bind it reads `/proc/self/mountinfo`, finds every mount whose root is at
or under the target, and remounts each read-only from the deepest
outward, failing the launch if any remount fails. That is the same
fail-closed rule the paragraph above the plan states, applied per
submount rather than per grant. The test is a grant over a directory with
a `tmpfs` mounted inside it, which is cheap to set up and is the only way
this bug is ever caught.

**`mknod(2)` is never called.** A user namespace cannot mint real device
nodes anyway; binding the host's nodes is both how that is avoided and a
guarantee the jail cannot produce a node the host does not already have.

**Capabilities are dropped and read back** (steps 15–16). Mount setup needs
namespace-local `CAP_SYS_ADMIN`; the app must not inherit it. Each
`capset` is followed by `capget` and each `PR_CAPBSET_DROP` by
`PR_CAPBSET_READ`, with any surviving capability fatal. The design does
not rely on `exec` incidentally clearing anything. The stage-1 bridge
sets only `CAP_SYS_ADMIN` inheritable and raises only that ambient bit,
then drops and reads back the bounding set while `CAP_SETPCAP` is still
effective. Stage 2 reads effective, permitted, inheritable, ambient and
bounding state before using `CAP_SYS_ADMIN`, then step 16 explicitly
removes and re-reads the four remaining sets.

**The ORDER across those steps is not arrangement, it is the difference
between working and `EPERM`**, and the step list spells it out because a
plausible reading of "drop the capability sets" fails: `PR_CAPBSET_DROP`
requires `CAP_SETPCAP` in the caller's EFFECTIVE set. Stage 1 therefore
drops and reads back the complete bounding set before exec reduces stage
2 to `CAP_SYS_ADMIN`; asking stage 2 to do it would fail every drop.
After the mounts, stage 2 explicitly clears and reads back the ambient
set before emptying permitted/effective/inheritable. The explicit clear
matters because `capget(2)` never returns ambient state, so relying on
the permitted-set side effect would leave the only set that outlives an
`exec` as the only one nothing observes.

Steps 16–19 are four readbacks in a row and that is the point: nothing
observable distinguishes a jail whose filter did not load from one whose
did — until an attack, which is the wrong place to learn it. Same
argument as `losetup` re-reading its read-only flag out of sysfs.

### Filesystem grants

Implemented for the builder-authenticated immutable defaults:
`xdg-download`, `xdg-documents`, `xdg-pictures`, `xdg-music`, `xdg-videos`,
`xdg-desktop`, subpaths of the launching user's real home, and explicit
absolute paths, each with `:ro`/`:rw`, and `:create` only below that real home.
`~/` resolves from the real home but is mounted under the corresponding
`/home/td` path; it does not name the private home while authority is resolved.
td creates every granted XDG directory on first use, even without an explicit
`:create`, since a fresh image has no `~/Downloads`; explicit `:create` is only
needed for a home-relative spelling. Creation walks one component at a time
and refuses links; a missing source without implicit or explicit creation, or
any invalid component, refuses the whole launch. XDG names are directory
contracts and refuse an existing non-directory; existing explicit sources may
be regular files or directories.

Deny is conservative: if a denied source or jail target intersects an allowed
grant, the whole allowed grant is removed before `:create` can mutate the
host, so denying a child cannot expose or create it through a granted parent.
Two spellings that canonicalize to the same source and target merge with
read-only winning. Deny and allowed-grant comparisons include every visible
mount identity below each source. A distinct bind alias or any other overlap
between allowed sources or targets refuses the launch rather than relying on
mount order. The current rung does not read a mutable per-user override; that
lifecycle remains pending.

**Refused, deliberately stricter than upstream:** `filesystem=host`,
`filesystem=home`, `/`, `/usr`, `/opt`, `/bin`, `/app`, `/run`, `/proc`,
`/sys`, `/tmp`, `/home`, `/root`, `/var/home`, `/var/root`, `/var/run`,
`/var/tmp`, `/etc`, `/boot`, `/.flatpak-info`, the flatpak repo itself, td's
`/var/lib/td` system state, td-svc's `/var/log/svc` logs, socket paths, and
device trees. The configured
package and application-state roots are also refused after source resolution,
whatever their spelling. An app that genuinely needs blanket home access gets
a reviewed per-app override rather than a default.
Sources are canonicalized before the app starts; source type, device and inode
are checked before and after the bind. Regular-file grants require a link count
of exactly one throughout the transition, conservatively refusing hardlink
aliases that path and mount identities cannot distinguish. Canonical paths are
not the only alias. The single-link rule applies to an explicit regular-file
grant root; a directory grant authorizes entries reachable inside that tree.
The source and every nested mount are also compared by mountinfo device/root
identity with every visible mount below the reserved trees and mounted home
trees. An alias physically below the launching user's exact real-home root
remains admissible. A reserved identity that strictly contains that exact
home does not by itself reject a source physically below the home: the source
does not carry its reserved siblings. Conversely, a mount below a reserved
tree that shows a directory strictly below that exact home, and overlaps
no reserved root's own identity, reserves nothing: it is the home's data
seen from elsewhere, as root's grant views of the human's directories
under `/var/lib/td/grant-views` are. Such a projection does not by itself
reserve that directory from another admitted view. Such a view of the home itself,
of anything outside it, or of anything overlapping the mount identity of
a reserved root inside the home (`~/.td`, which td creates as a plain
directory, or an ancestor of one) stays reserved. Where the home's
identity is itself a filesystem root, every mount of that filesystem
below a reserved tree that overlaps no reserved root is the home's in
this sense. Specific state identities and a nested
alias of the backing filesystem remain refused. This exception is
intentionally home-specific. A non-home grant on that backing filesystem, or
a home whose mount identity is itself the filesystem root, may be refused
conservatively. The current allowed-home mount-set check does not distinguish
a plain-directory home alias mounted only inside the launching home from that
user's own nested tree. Their physical roots differ, but using that narrower
rule would also refuse legitimate different-device mounts below the home. The
shipped backing-volume reservation refuses the alias.
Every source and target is preflighted before any `:create` mutation, then
revalidated afterward. Targets in the fresh root are checked component by
component and may not replace or overlap `/app`, `/usr`, `/opt`, `/run`,
`/proc`, `/sys`, `/dev`, `/tmp`, `/var/tmp`, `/etc`, `/boot`, `/.flatpak-info`,
`/oldroot`, `/root-write-probe`, the private-home root, or its fixed config,
cache, data and local-state mounts. A grant may mount a child of the
private configuration directory, but may not replace that directory or an
ancestor. Mail and news use root-published, idmapped grant views to mount
just their own `~/.config/td-mail` or `~/.config/td-news`, read/write,
from the real human home (td-authd/DESIGN.md, "Workload grant table"). Firstboot writes
missing templates there and preserves existing files. There is no migration
or fallback to the old configuration under private application homes.
Their cache, data and state live under their account homes' `.td/app/NAME`;
mail also receives a writable Downloads grant. These defaults are explicit
rows in the root grant table and can be revoked for subsequent launches. Directory grants are recursive binds.
Every mount at or below a granted target is enumerated from mountinfo and
remounted `nosuid,nodev,noexec`; a read-only grant additionally makes every
nested mount read-only, deepest first. Stage 1 and stage 2 independently
read those rows back. Stage 2 exactly enumerates every fresh scaffold
outside the dynamic private home, stopping at each declared grant root. The
lower-level synthetic jail tests prove read-write Downloads, read-only
Pictures, and a read-only regular-file grant, including recursive hardening of
a separately writable nested mount. Those are confinement regressions rather
than the system image's application selection.

An application that runs as an account of its own declares no grant of
the human's files in its policy: what it reaches of them is its rows in
the root-only workload grant table, which td-authd publishes as idmapped
views below `/var/lib/td/grant-views` at each launch and lists in the
account's manifest (td-authd/DESIGN.md, "Workload grant table" and
"Application filesystem grants"). td-jail binds each listed view at
`/home/td/PATH`, read-only or writable as the row says and always
nosuid, nodev and noexec, and nothing else of the human's home; with no
manifest the account has no views. Firefox's `Downloads` is the table's
seed. A row whose source is missing gets no view: publication creates
nothing, so the image's initialization still creates the graphical
user's `Downloads` before `switch_root` when it is missing, mounting
nothing at it, and reports a symlink or non-directory there at boot
("grant disabled"). td-jail derives the identity each view must show
by the one function td-authd publishes it by: the mount covering the
human's home (the topmost mount at the home or, failing one, at its
nearest ancestor), its device and root joined with the home's path below
that mount's mountpoint and then with the source's path below the home;
mounts below the home do not count. It admits a listed view only when the two match and it is the one
mount at its path with the row's access, nosuid, nodev, noexec and its
idmap, so a view of a sibling, an ancestor, a reserved tree, another
device, a mount stacked over the source or over a directory between it
and the home, or a source renamed or removed after publication is
refused. Roots are compared byte by byte, so a removed directory's
`PATH//deleted` root never counts as nested. The next launch releases a
stale view and publishes the source the row names, so renaming or
removing a granted directory costs only the running jail its view, and
the root mount stays until that launch or shutdown. A row whose source
td-authd refuses gets no view and a log line, and the launch goes on; a
listed view meeting the application's own policy grants is left out by
td-jail the same way. A process killed in the create/unlink
window of stage 2's writable grant probe can leave one randomly named
`.td-jail-write-probe-*` file in that host directory. The synthetic client
has the same window for one `.td-jail-rw-*` file in Downloads. The
application user can remove either; normal error paths unlink them.

### Environment

Cleared, then rebuilt — no ambient `TD_*`, host `PATH`, compiler, store
path or build variable reaches the app:

```
HOME=/home/td  USER=td  LOGNAME=td  SHELL=/bin/sh
PATH=/app/bin:/usr/bin
XDG_RUNTIME_DIR=/run/user/1000  XDG_DATA_HOME=/home/td/.local/share
XDG_CONFIG_HOME=…/.config  XDG_CACHE_HOME=…/.cache  XDG_STATE_HOME=…/.local/state
XDG_DATA_DIRS=/app/share:/usr/share   XDG_CONFIG_DIRS=/app/etc/xdg:/etc/xdg
XDG_SESSION_TYPE=wayland  XDG_CURRENT_DESKTOP=td  XDG_SESSION_DESKTOP=td
WAYLAND_DISPLAY=wayland-0
DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus
FLATPAK_ID=<id>  container=flatpak
GDK_BACKEND=wayland  GTK_A11Y=none
```

plus the manifest's `[Environment]` group, then a **per-runtime-major**
software-rendering policy table (§G) rather than one global set, since
each yearly runtime rebases Mesa and GTK. `LD_LIBRARY_PATH` is absent unless
an exact reviewed application/runtime policy inserts it; Firefox 154.0 on
Freedesktop 25.08 receives only `/app/lib:/app/lib/firefox`.

### The seccomp filter

**The standard program is a Flatpak-derived, deliberately stricter deny list,
not an allow list.** Three td-built applications get allow lists instead
("Per-application allowlists" below). This diverges from td's instincts and is argued rather than slipped in:
an allow list over the runtime glibc's whole syscall surface breaks every
time that glibc updates — a new `*_time64` or `statx` variant appears and
every app dies — and td does not control that glibc, Freedesktop SDK does. The deny
list is the part upstream has kept stable for a decade, it is small
enough to roster, and td pins it the way it pins ioctl requests: by
value, in one table, emitted by one function.

Return action is `SECCOMP_RET_ERRNO(EPERM)`, not `KILL`, because apps
*probe* these syscalls and a kill turns a feature probe into a dead app.
Two cases return `KILL_PROCESS`: a wrong `arch`, and an x32 syscall
number. `clone3` returns **`ENOSYS`** — its flags live in a struct cBPF
cannot read, and `ENOSYS` makes glibc fall back to `clone`, where the
flag check applies; `EPERM` would be believed and break thread creation.
A number the reviewed table lacks returns `ENOSYS` too, as below.

| rule | reason |
|---|---|
| `arch != AUDIT_ARCH_X86_64` (0xC000003E) → KILL | a filter keyed on numbers is meaningless under another table |
| `(nr & 0xC0000000) == 0x40000000` (`__X32_SYSCALL_BIT` set, sign bit clear) → KILL | the x32 ABI aliases numbers past the filter. **TWO bits, not one, and not a magnitude compare** — both simpler forms kill `-1`, and review caught the second one after the first had been corrected to it. `nr >= 0x40000000` kills it because `0xFFFFFFFF` compares greater; `nr & 0x40000000` kills it because `0xFFFFFFFF & 0x40000000` is *also* nonzero. An x32 number is a small positive number with bit 30 set, so bit 31 is clear, and the two-bit mask names exactly that set. An invalid syscall number is something libraries genuinely probe with, and the kernel's own answer to it is `ENOSYS`; turning that into `SIGSYS` is a filter that kills for something the ABI permits. The interpreter test below asserts `-1` survives, which is what would have caught either draft |
| `nr` the reviewed table lacks, sign bit clear → ENOSYS | a kernel bump must not widen this filter by itself. `HIGHEST_REVIEWED_SYSCALL` is the top of the newest `syscall_64.tbl` this policy was read against, and a higher number answers what a kernel without it answers, so a program falls back as it would on that kernel. The table's one hole, 337 through 423, answers the same: the table reserves only 387 through 423, and 337 through 386 is where an x86-only syscall lands, as `uretprobe` and `uprobe` did just below it. On the pinned kernel this changes no answer an application sees, since that kernel has none of these numbers either, unless the application nests its own filter returning `USER_NOTIF` or `TRACE` for one, which then loses to this `ERRNO`. A negative number passes to the kernel, whose answer is the same `ENOSYS` |
| `socket` with `arg0` outside `{AF_UNIX, AF_INET, AF_INET6, AF_NETLINK}` → EAFNOSUPPORT | Flatpak's family filtering is the starting point, but td does not carry its `AF_UNSPEC`, `AF_CAN`, or `AF_BLUETOOTH` cases because td has no permission that needs them. Without this rule a jail reaches `AF_VSOCK`, `AF_XDP`, `AF_PACKET` and the rest of a large and unevenly audited surface. `EAFNOSUPPORT` is the answer a kernel without the family gives, and libraries already handle it |
| `ptrace`, `perf_event_open` → EPERM (dropped under `allow-devel`) | cross-process inspection; kernel attack surface |
| `userfaultfd` → EPERM | pause-kernel-paths primitive used by exploit chains |
| `personality` with arg0 outside `{0, 0xFFFFFFFF}` → EPERM | `READ_IMPLIES_EXEC` and historical bypasses. **`0xFFFFFFFF` must be allowed**: it is not a personality to set but the standard *query* form, which returns the current value and changes nothing, and glibc and several runtimes use it during startup. An earlier draft denied every nonzero argument and would have `EPERM`ed a read-only question |
| `ioctl` with `(arg1 & 0xFFFFFFFF) == TIOCSTI (0x5412)` → EPERM | terminal input injection. **The mask is load-bearing** — the kernel truncates the request to 32 bits, so an unmasked compare is bypassed by `TIOCSTI \| 1<<32`, the exact historical filter bypass |
| `ioctl` with `(arg1 & 0xFFFFFFFF) == TIOCLINUX (0x541C)` → EPERM | VT injection, same family |
| `clone` with `arg0 & CLONE_NEWUSER` → EPERM | see the open question below |
| `clone3` → ENOSYS | as above |
| `unshare`, `setns`, `chroot`, `fchroot` → EPERM | namespace creation and joining, and root changes. `fchroot` is the Linux 7.3 addition: unlike `chroot`, `fchroot(FD_FAILFS_ROOT, 0)` needs no capability from a caller with `no_new_privs`, an unshared `fs_struct` and no chroot, so here the filter is what refuses it, not capability arithmetic |
| `mount`, `umount`, `umount2`, `pivot_root`, `move_mount`, `open_tree`, `open_tree_attr`, `fsopen`, `fsconfig`, `fsmount`, `fspick`, `mount_setattr` → EPERM | the whole mount surface, old and new API — filtering only the old one is a hole; `open_tree_attr` is the Linux 7.1 addition |
| `open_by_handle_at` → EPERM | the Shocker escape primitive |
| `add_key`, `request_key`, `keyctl` → EPERM | shared kernel keyring |
| `move_pages`, `mbind`, `get_mempolicy`, `set_mempolicy`, `set_mempolicy_home_node`, `migrate_pages` → EPERM | NUMA policy on other processes' pages, and the family's own-process members alongside |
| `kexec_load`, `kexec_file_load`, `swapon`, `swapoff`, `reboot`, `sethostname`, `setdomainname`, `init_module`, `finit_module`, `delete_module`, `acct`, `quotactl`, `quotactl_fd`, `syslog`, `settimeofday`, `clock_settime`, `iopl`, `ioperm`, `uselib`, `vhangup`, `modify_ldt`, `ustat`, `sysfs`, `_sysctl`, `create_module`, `get_kernel_syms`, `query_module`, `nfsservctl`, `getpmsg`, `putpmsg`, `afs_syscall`, `tuxcall`, `security`, `set_thread_area`, `get_thread_area`, `setgroups`, `epoll_ctl_old`, `epoll_wait_old`, `lookup_dcookie`, and `vserver` → EPERM | privileged or the exact named obsolete x86-64 table slots; denied so the answer never depends on capability arithmetic, or on whether the kernel's configuration builds the call. `quotactl_fd` and `quotactl` also have commands that need no privilege, which a jailed application has no reason to use |
| `bpf`, `io_uring_setup`, `io_uring_enter`, `io_uring_register`, `pidfd_getfd`, `process_vm_readv`, `process_vm_writev` → EPERM | **td additions beyond Flatpak**, each recorded as such: bpf and io_uring are the two largest post-2015 kernel attack surfaces, `pidfd_getfd` steals descriptors, and `process_vm_*` is ptrace by another number |

This is a policy lineage, not a byte-for-byte compatibility claim. Current
Flatpak also admits `AF_UNSPEC`, handles `personality` differently, and returns
`ENOSYS` for newer mount APIs. td keeps only the two query-only personality
values, returns `EPERM` across the mount surface, and adds the
`userfaultfd`, `open_by_handle_at`, privileged/obsolete, bpf, io_uring,
`pidfd_getfd`, and `process_vm_*` denials rostered above. Those stricter deltas
are deliberate and tested rather than inherited accidentally.

**A kernel bump is a policy review, and the build makes someone do it.** A
forgotten ceiling fails closed, so a catalog test
(`td-jail-seccomp-probe.rs`) states the kernel series reviewed, reds when the
pinned kernel passes it, and holds the ceiling, the hole and the probe's number
to that statement. It cannot read the table, so its values are the reviewer's
word. Raising the series means reading the new table, denying what needs
denying, and moving those values together. The table is the minimum: a release's
notes must also be read for new behaviour on existing numbers. `fchroot` is why:
Linux 7.3's number 472 needs no capability under `no_new_privs`, the case a
capability-free program can reach, and the same release gave
`fchdir(FD_FAILFS_ROOT)` that behaviour on a number no table diff shows. On a
kernel without the number the kernel answers `ENOSYS` itself, so the helper's
returned errno cannot show the filter did it; the audit variant's record of that
probe (layer 4 below) can, since it carries the filter's action.

The denial roster above deliberately leaves out `adjtimex` and `clock_adjtime`,
though their write forms need `CAP_SYS_TIME`: cBPF cannot read `modes` from the
`struct timex` they point at, and `modes` zero is an ordinary read, which glibc's
`ntp_gettime` makes through `clock_adjtime`. The one unprivileged write path, a
dynamic clock's device through `clock_adjtime`, is not among a jail's devices.
`name_to_handle_at` also stays: unlike `open_by_handle_at` it opens nothing, and a
handle it returns is useless without that denied call.

Everything else below the ceiling is allowed, including `seccomp(2)` and
`prctl(PR_SET_SECCOMP)` — Firefox installs its own filters in every
content process, and filter stacking under `NO_NEW_PRIVS` is exactly what
the kernel provides. A nested filter can only narrow.

Linux 7.2's `uretprobe`=335 and `uprobe`=336 entries are not ordinary
application syscalls and are not claimed as filter rules. The pinned kernel
unconditionally treats both as seccomp exceptions before running cBPF so an
external tracer can inject its kernel-owned trampoline; a direct `uretprobe`
call is rejected with `SIGILL` and a direct `uprobe` call with `ENXIO`.
Putting either number in the array would describe a denial the kernel does not
enforce. The ordinary tracing entry points remain denied through
`perf_event_open`, `ptrace`, and `bpf`.

**Expressing BPF with no dependencies.** `struct sock_filter` is
`{u16 code; u8 jt; u8 jf; u32 k}` — 8 bytes, built by one `insn()` whose
bit placement is a tested function, because a swapped `jt`/`jf` is a
well-formed program that jumps the wrong way and nothing at the call site
shows it. The standard program is a `const` array whose length is part of its
Rust type, and a program assembled at run time passes its slice's own length,
so `sock_fprog.len` is derived from the program rather than written beside it: `len` is the kernel's read bound over the pointer, and a `len`
larger than the array is an out-of-bounds kernel *read* from code the
compiler reads as safe — the `pollfd`/`nfds` argument in the read
direction. `seccomp_data` offsets are pinned constants (`nr`@0,
`arch`@4, `args[k]`@16+8k) and every argument load reads the low 32-bit
word, which is correct for every rule above by construction — and for the
two ioctls the truncation *is* the point.

**Testing a filter you cannot test by reading**, in four layers:

1. A ~120-line cBPF **interpreter** (test fixture, not shipped) executes
   the exact compiled array against synthetic `seccomp_data` for every
   rostered number, both ioctls with and without high bits set, `clone`
   with and without the flag, `clone3`, a wrong arch, an x32 number,
   `-1` and a second negative number — the case two drafts of the x32
   rule got wrong — both edges of every number the reviewed table lacks,
   and a page of allowed syscalls. This pins the
   program's *meaning* against
   its bytes. Three cases are there because a review found the rule
   above them wrong, and they are the ones a reader would not think to
   write: a **negative** `nr` (which must reach the kernel and return
   `ENOSYS`, not `SIGSYS`), `personality(0xFFFFFFFF)` (allowed) beside
   `personality(READ_IMPLIES_EXEC)` (denied), and an x32 number whose
   low bits collide with an allowed x86-64 one.
2. A **declared, non-shipped target probe recipe** — built by td's GCC, never
   in the closure — installs the production filter and issues the real
   syscalls in children, checking exact errno and termination status.
   This is where `ptrace` and `TIOCSTI` get proved, since safe td code
   cannot issue them; it is why the probe is a C-side test binary rather
   than a `cfg`-gated widening of `sys.rs`.
3. The **QEMU boot oracle** builds that helper-only recipe, rather than the
   host-policy smoke-test recipe, and runs the probe on the booted image,
   because layer 1 proves the program and layer 2 proves *a* kernel
   loaded it — only the target kernel proves the pinned config supports
   every piece.
4. A dedicated variant of the Firefox physical-input boot, selected by the
   private `td.firefox-seccomp-audit=1` token only alongside autotest, physical
   input, kernel audit, backlog, and log-buffer tokens, briefly binds that same
   non-shipped helper into the jail as an executable. It installs the ordinary
   outer application filter with `SECCOMP_FILTER_FLAG_LOG`, runs the 19 blocked
   calls under the installed filter, and `execve`s Firefox in the same process.
   Every helper record except the deliberately forked x32-kill probe must carry
   the exact main-process pid independently read before and after the soak. The
   process-token lookup admits only the token-bearing process whose current
   procfs status proves the installed no-new-privileges seccomp sandbox. A
   token that begins with `-` is a flag and names a process by an exact argv
   word after argv[0]; any other token is a program and names a process by
   the final path component of argv[0], which for a td-jail launch is the
   entry path, so that an application's boot evidence can name the
   program its entry runs as, `td-mail` or `td-news`, without either taking a marker
   argument. Neither form reads the other's field, so a wrapper carrying the
   program's name as an argument is not the program.
   Every token additionally requires a namespace PID greater than 1, so the
   namespace-init td-jail stage, which runs as `td-jail` and carries the
   entry path after `--launch`, cannot substitute for any of them.
   The x32 record must carry a distinct child pid.
   Only that complete variant enables kernel audit and raises its backlog;
   every other QEMU proof boot passes `audit=0`, because the compiled but
   nominally disabled audit subsystem can still print unconditional
   seccomp-kill records if it is initialized. The HDA-authoritative
   physical-input boot and ordinary application filters retain flags zero.
   The audit variant reserves an 8 MiB kernel log, disables printk rate
   limiting, and keeps notice-level audit records in that ring while
   suppressing them on the emulated serial console. Warnings remain visible.
   Kernel audit work measurably perturbs QEMU's HDA timing under TCG even with
   that serial suppression, so the audit variant repeats the complete real
   input workload and five-minute soak with the host-silent audio backend; the
   preceding audit-off physical-input boot remains the waveform authority. A
   root-only helper queues distinct begin and end seccomp records through the
   same kernel audit path, and the unit waits for the end record after the
   workload. The parser therefore sees every earlier queued record before
   accepting the interval.
   It admits at most 32 MiB of rendered `dmesg`, 4,096 audit records, and 4,096
   bytes per line. A `/dev/kmsg` overrun or a drain that reaches that byte
   ceiling becomes an explicit refused incomplete-record marker. It also
   rejects audit loss/suppression anywhere in the bounded snapshot, including
   a direct loss notice printed before the asynchronously queued begin record,
   plus malformed records, a uid other than 1000, and every syscall/action
   class the compiled filter does not refuse. The target kernel enables i386
   execution for the development policy (§C), which admits ordinary i386
   code, and so the standalone probe below can prove the kill; x32 stays
   off.
   The unchanged outer filter kills a non-x86-64 audit architecture before
   examining syscall numbers. The standalone kernel probe requires i386
   exit(0) to work before filtering and to die with SIGSYS afterward.
   Its exact root-owned executable's i386-exit kill, like its x32-write kill,
   is excluded from Firefox evidence only with the fixed human UID, distinct
   child PID, exact ABI, syscall, signal and action. Firefox's own
   compatibility-ABI records remain refused rather than interpreted against
   an incomplete syscall roster. Linux omits
   `SECCOMP_RET_DATA` from the audit action, so the C helper proves each exact
   returned errno while this parser proves the logged action class. All 19
   expected records must appear, including three records for ioctl and the x32
   kill; only the helper's behavioral check distinguishes the three ioctl
   arguments. Denials the compiled filter makes later for Firefox may appear;
   any other denial cannot pass.

Plus negative tests: omitting `NO_NEW_PRIVS` must make installation fail,
and a corrupted-jump or wrong-length program must be refused before
`seccomp(2)`. A build host that inherited no-new-privileges but no filter may
skip only that impossible negative leg. If it already has a seccomp filter,
the probe validates the bounded artifact but skips host behavior: filters
stack and the outer policy could change any result. The QEMU invocation passes
no allowance, requires both states to begin at zero, and always runs the exact
behavior checks on the target kernel.

### Per-application allowlists

The standard program is a deny list because td controls neither Firefox nor the
runtime's glibc. Neither reason holds for `mail`, `news` and `web`, td's own
browser (td-web/DESIGN.md §3): td builds each program in those three packages,
statically, against the imported glibc, so the syscalls it can make are a
property of bytes td has read. Each therefore gets an allowlist program in place
of the standard one, selected by stage 1 from the authenticated name and the
`static-runtime` output, and carried to stage 2 as a closed word it cannot widen.
`web` runs as its own service account rather than the login user; the selection
reads neither. Host mode keeps the standard program, because there the binary is
whatever the host built against the host's libc. So does any other application,
and a package of any of those names on any other runtime. A fourth static
application on that runtime is a decision, not a silent default, which a recipe
test holds, and a compiled program beyond those UNSAFE.md §9 names is an
amendment there.

An allowlist answers `ENOSYS` for what it lacks, as a kernel without the call
does, so that a program reports what failed. It keeps the arch and x32 kills. It
allows `socket` only for `AF_UNIX`, since these programs reach the network through
the fetch service's socket. Its `socketpair` and `clone` rules are the workspace
program's and the standard program's. `setsockopt` is `SOL_SOCKET` with `SO_RCVTIMEO`
or `SO_SNDTIMEO`, which td-ui's Wayland stream and the fetch client need, and
`ENOPROTOOPT` for the rest, `SO_ATTACH_FILTER` among them. And its `ioctl` is an
allowlist too: `FIONBIO`,
and `ENOTTY` for any other. That is the one request whose path through the binaries
any td program takes. The others they name are behind something these jails lack or
an option td never asks for: `TCGETS`, `TCSETSF` and `TIOCSPGRP`, in `tcgetattr`,
td-secret's PIN terminal and `tcsetpgrp`, need the terminal none of these
packages has a grant for; `FIONREAD`, `SIOCGIFCONF` and the other `SIOCGIF*`
requests are glibc's resolver and interface helpers, which no td program calls; `PIDFD_GET_INFO` needs a
pidfd no td program asks for.

**How the lists are derived, and how to do it again.** Tests cannot supply a list:
they reach what they exercise, and what they miss would fail for a person. So the
list starts from the realized binaries in each package, plus the td-jail binary
whose stage 2 stays in the jail as PID 1 under the same program, and takes every
number they can issue from their disassembly: the last immediate written to `eax`
before each `syscall` instruction, and the argument at each call to a wrapper that
takes the number (`syscall`, `__syscall_cancel`). Rust calls libc through the GOT, so
a scan must read each slot's target: a static-PIE binary fills its slots from
`R_X86_64_RELATIVE` relocations at load, so the target is the relocation's addend,
and a non-PIE static one (td-secret and td-jail are) holds it in the slot's own bytes.
A scan that does neither misses every `syscall()` site in the standard library,
`statx` among them, which a first attempt here did. A symbol's name can mislead too:
the linker folds identical functions, so `UnixStream::set_read_timeout` and
`TcpStream::set_read_timeout` are one address, and a caller read off one name looks
unreachable. `td-jail`'s `sys.rs` passes its
numbers through one wrapper, so its calls after the filter are read from the source.

Two things are then done by hand. `restart_syscall` is added, since the kernel issues
it after a signal interrupts a sleep and no binary names it. And what linked code
contains but only an option td never sets can reach is left out, because a call the
program never makes is one an attacker in the jail has and it does not need: through
`Command` or `posix_spawn`, `setsid`, `setpgid`, `getpgid`, `chroot`, the `setuid`
family, `setgroups`, `close_range` and the `sched_set*` calls; a thread's priority
protection, `sched_get_priority_max` and `_min`; a process's pidfd, `pidfd_open` and
`pidfd_send_signal`; and the resolver, `bind` and `sendmmsg`. td-web's
`Ctrl+O` reaches `Command` only where a td-pdf-view sits beside its program
file, which td's image never places (td-pdf/DESIGN.md §8.5): on td it starts
nothing, and finding none makes no call the list lacks. Linked
code an ordinary path might reach stays, whether or not a test reached it: `pause`
is how std parks a thread that loses a race to exit; `waitid` is how glibc reaps a
spawn whose exec failed, so refusing it fails nothing at the time and leaks a zombie
against the jail's pid limit, for a missing `password_command` or browser; and `uname`, `sysinfo`,
`getgroups`, `sched_getparam` and `sched_getscheduler` are reads behind glibc calls
not all traced to an option. Narrowing those would trade a call nothing misuses for a
program that fails for a person.
The vDSO adds nothing of its own: the fallbacks of `clock_gettime` and `getrandom`,
the two vDSO-backed functions these binaries hold, are numbers already listed. The
shared list is what all three packages and td-jail's stage 2 reach. The mail list adds what td-mail and
td-secret reach and td-news and td-open do not; mail and news add td-kv's
`fdatasync`, which td-web does not link; and web adds nothing. td-web's binary names
no number td-news's does not: its render and fetch threads (`clone`, glibc having
tried `clone3`), each thread's malloc arena (`mmap`, `mprotect`, `madvise`), its
decoders and the unwinding that catches a rendering's panic reach only listed calls,
and the spawn and resolver code it links is left out as above. Its saves into a
granted Downloads (td-web/DESIGN.md §5, "Saving") read its own mount table and
create, write, sync, empty and unlink a file (`openat`, `read`, `write`, `fsync`,
`ftruncate`, `statx`, `unlink`), calls td-ui's shared-memory buffers and theme file
already reach, and rename and link nothing, so `renameat2` and `linkat` stay off.
td-charset, which decodes its pages' legacy encodings, is no_std and does no I/O:
its decoders call nothing, and td-web's decoded strings come from the allocator its threads already
use, so it adds no number.

**What proves it.** The interpreter holds each program to exactly its list across
the whole table, and to its argument rules. The realized C probe installs each
exported program through witnesses: `getppid` and `FIONREAD` on a socket succeed on
any kernel without the filter, so their refusal can only be the filter's, and
`fdatasync` on no descriptor, which any kernel answers `EBADF`, tells web's program
from the others. It starts a thread under each. The QEMU leg runs that on the
target kernel with no allowance for inherited confinement, as part of `TD-JAIL-SECCOMP-PROBE-OK`; `td-jail-test` also runs it, and skips it as it
does the standard program's when its build is already confined. A boot then checks
that each application's own stage 2 holds its filter's name, by
`--probe-application-filter`, before it may print `TD-MAIL-RUNNING`,
`TD-NEWS-RUNNING` or `TD-WEB-RUNNING` (asked as `tda65540`, whose cgroup holds
td-web's jail), because an application on the standard program runs as well as ever
and nothing else would notice. That reads what stage 2 was told; that stage 2
installs what it was told is the launch path's unit test and its one call. Whether a
list is sufficient is established by running under it: the boot starts all three
applications, and the deriving review ran the crates' end-to-end tests under the
exported programs with the realized binaries, and the realized td-web, which has
none, in a headless compositor through a fetch service.

**What no oracle establishes is that the lists still fit.** A list goes stale when
what the binaries can call changes: a change to the Rust toolchain or the Debian root's
glibc, and more often an ordinary change to a program in those packages or a crate
they link, such as td-mail, td-news, td-open, td-secret, td-web, td-ui, td-fs,
td-kv, td-html, td-css, td-dom, td-layout, td-charset, td-png, td-jpeg, td-url or td-fetch-client. Each new reach for an
operating-system facility is a question for this section: `std::fs::hard_link`, `UnixStream::shutdown`, `File::set_times`,
`UnixListener`, td-pty's PTY and td-ui's `Connection::waker` datagram pair are all off
these lists today. Deriving them again is
the reviewer's to do; a number gone missing fails as `ENOSYS` in that program, not as
a wider jail, and only on the path that reaches it.

This does not reduce what the allowed calls can reach: a kernel bug in `read`, `mmap`
or a Unix socket is reachable here as anywhere. It removes the rest: over two hundred
calls and the whole `ioctl` space, for the three programs that parse the most
untrusted mail, news and web pages.

### Firefox's nested sandbox

**The two source designs disagreed here; the resolution below required an
experiment.** One holds that upstream flatpak denies `clone(CLONE_NEWUSER)`
and that Firefox detects this and runs its content sandbox in fallback
mode, so td should match upstream exactly and inherit a decade of
ecosystem testing. The other holds that Firefox must be allowed to build
its nested sandbox, and adds a second reviewed `BROWSER_FILTER` profile
permitting namespace syscalls while still blocking ptrace, perf, bpf and
the ioctls.

The security argument for allowing it is real — a nested user namespace
grants capabilities only relative to itself, the host root and store are
absent, and stacked filters cannot be removed — but it is also a
per-app relaxation of the sandbox for the single most-attacked program on
the image, which is precisely where a relaxation is most expensive.

**One thing about that framing is wrong and a review named it: this is
not a free choice between two equally complete outcomes.** Filters
*compose* — a nested filter can only narrow — so whichever profile td
picks, Firefox's own sandbox must still INSTALL. Its content processes
call `seccomp(2)` and `prctl(PR_SET_SECCOMP)` (allowed above, and that
is why), and under the deny profile they additionally call
`clone(CLONE_NEWUSER)` and get `EPERM`. What "match upstream" actually
buys is Firefox's *fallback* content sandbox rather than none; what it
costs is the namespace layer of that sandbox. So the honest statement of
the choice is **"Firefox's content sandbox at full strength, or at
fallback strength"** — not "one filter or two", and never "Firefox's
sandbox on or off". A configuration in which Firefox's inner sandbox
fails to install at all is a bug under either profile, and the proof must
say so: **§H's Firefox item must assert `about:support`'s sandbox section
reports the expected level for EVERY process class** — content, GPU,
socket, utility — rather than merely that the processes exist. Without
that assertion, "Firefox runs" is compatible with Firefox having quietly
disabled its own defences inside td's jail, which is the one outcome
neither design wants and which nothing else here would detect.

**Resolution — E2, 2026-08-25:** Firefox runs under the one standard deny filter;
there is no `BROWSER_FILTER`. The development host had no seccomp filter and
`unshare -Ur true` succeeded, so the kernel and host policy supported an
unprivileged user namespace. Inside the exact pinned Firefox 154.0 deploy,
the stock Flatpak sandbox reported `NoNewPrivs: 1`, seccomp mode 2 with one
filter, and the same command failed `EPERM`. Firefox printed
`CanCreateUserNamespace() clone() failure: EPERM`, continued running, and
installed its own seccomp filters with thread synchronization in eight child
processes observed by `MOZ_SANDBOX_LOGGING=1`.

The same stock run's `about:support` report said Seccomp-BPF and seccomp thread
synchronization were true, user namespaces were false, content and media
plugin sandboxing were true, and both the configured and effective content
sandbox levels were 6. Its headless process list contained Socket, Fork
Server, RDD, and Extension processes. This is the upstream fallback outcome
the standard filter was intended to match: denying a nested user namespace
does not disable Firefox's content seccomp sandbox.

That bounded experiment selected the filter but did not by itself discharge
§H's stronger oracle. Rung 27b now does: the shipped GUI browser opens the
ordinary HTTPS fixture under td-jail, Firefox's own support provider reports
the selected fallback, and the same privileged snapshot requires a distinct
nested seccomp filter in every live required child role. This combines the
global Linux support-page facts with per-process kernel evidence instead of
pretending `about:support` exposes a per-class level that it does not.

### The `workspace` kind

The third launch kind, beside an application launch and §X.1's host
launch, runs an agent's tools rather than a package (td-agent/DESIGN.md
§8). It is selected only by the exact

```text
td-jail --workspace LAUNCHER-PID SPEC [ARG...]
```

under the exact `td-jail` argv[0], never inferred. On a development host
any nonzero identity may launch it; wherever the product configuration
is installed, td's, only a ledger account may, as the initial user
namespace knows it. Its uid must be in the sandbox and workspace range
(98304 through 131071) and held by a `sandbox` or `workspace` row of the
workload account ledger, read through the shared reader
(`engine/src/workload_accounts.rs`), with gid equal to uid. Root's
workspace launch intake starts it so (td-authd/DESIGN.md, "Workspace
launch intake"). The human, a missing or unreadable ledger, an
application's row, or no row refuses before its spec is read.

A uid is the caller's namespace's, so the caller's map must be the
initial namespace's, each id itself: an application is uid 1000 in its
own namespace and is refused by that, and, were it not, by its filter,
which refuses every namespace and mount call. That grants nothing:
td-jail is no more privileged than its caller, and the kind only
narrows what the caller's own tools reach.
Its policy
is a spec its launcher writes: on a development host a direct regular file of
the caller's that no one else can write, and for a ledger account a
direct regular file of root's that no one else can write, of one link,
at `/run/td-authd/workspaces/UID/N` (the account's uid, `N` canonical
decimal), in a directory of root's that neither group nor others can
write, so neither the account nor a link it made stands in for root's;
at most 64 KiB, and an exact, ordered keyfile:

```text
format=1
profile=development
runtime=freedesktop-platform-25-08
entry=/absolute/td-agent
program=/absolute/td-txt
alias=cc /td/store/...-td-link/bin/td-link
path=/td/store/...-uutils/bin
home=/absolute/private/home
worktree=/absolute/worktree
checkout=/absolute/linked/worktree
repository=/absolute/workspace/repository.git
read=/absolute/shared/read-only
write=/absolute/shared/read-write
```

`profile=development` is optional immediately after `format=1`; omission
selects the isolated profile used by reviews and maintenance. Unknown,
repeated or misplaced profile lines are refused. Development shares the
host network namespace and selects the development syscall policy, admitting
Unix sockets and datagram pairs. It binds the canonical regular-file target of
`/etc/resolv.conf` read-only (at most 64 KiB); a missing or invalid resolver
refuses launch. Host-local services and sockets are intentionally reachable;
the filesystem grants do not constrain the authority those services expose.
The stage-2 protocol carries the exact development/confined profile word,
scratch policy word and runtime/native word. Only development may request persistent
scratch: exactly four `scratch` source lines after `home`, mapped in order
to `/tmp`, `/var/tmp`, `/dev/shm` and `/run`. Sources pass the same directory,
overlap, mount-identity and pseudo-filesystem admission as other grants and
must be caller-owned mode 1777 directories. The harness keeps their parent
private and outside all grants. They replace the fresh tmpfs scratch mounts;
there is no tmpfs capacity claim for their disk-backed contents. `/dev/shm`
remains noexec; the other scratch paths permit execution. Stage 2 validates
flags and writability, allowing existing files. The optional host system
link in `/run` is created if absent and refreshed when the host generation
changes; an existing nonsymlink is refused. Unrelated runtime files remain.

A root-owned sandbox spec can add one `device=kvm` line after its home
and optional home location. The jail derives the source from the sealed
spec's own path plus `.kvm`. It holds and checks the source inode
and device number, then binds the node at `/dev/kvm` with read-only,
nosuid and noexec mount flags. Stage 2 checks the device type, number,
owner, mode and mount flags, then opens it read/write with the sandbox's
credentials and empty capabilities. Device I/O is usable through the
read-only bind. The spec line is reserved for ledger sandbox accounts.

The development syscall policy is a default-allow filter for x86-64 and
i386, with unknown architectures and x32 killed. It allows process and thread
creation (including clone3), nested user/mount/PID namespaces, old and new
mount APIs, ptrace of visible processes, io_uring, userfaultfd and performance
APIs subject to kernel permissions. It refuses host keyrings (`add_key`,
`request_key`, `keyctl`), `open_by_handle_at`, BPF, module and kexec loading,
raw I/O privilege, accounting, swap control, syslog and vhangup, and terminal
injection ioctls TIOCSTI/TIOCLINUX, with EPERM. Native and compatibility
syscall numbers have separate compiled tables; legacy i386 socketcall is
allowed. It does not require host setup or privileged helpers and never
retries a refused launch without the boundary. Kernel-disabled features can
still fail. This is a development compatibility policy, not a kernel attack
surface minimization policy.

The live development probe exercises nested user/mount namespaces and tmpfs,
proves inherited readonly mounts cannot be remounted or detached, and checks
that the kernel refuses nonrecursive bind and open_tree clones of a fixture
repository containing locked child mounts. A static i386 program checks
getpid and exit. The fixture uses only Rust and the native Rust linker. Interpreter tests cover both denial tables and
ABI dispatch, including x32, without depending on host kernel defaults.

`runtime`, which may follow the profile, `entry` and `home` appear
once; `program` (with `entry`, at most four)
and `alias` (at most 64) and `path` (at most 16) repeat, as do `worktree`, `checkout`,
`repository`, `read` and `write`, at most 32 of these in all; keys
appear in that order. Admission is §C's filesystem-grant source checks
with the kind's own departures:

- **Runtime** (WORKLOADS.md, "Runtimes"). `runtime=` names a Flathub
  runtime by its td name in `flathub_app::FLATHUB_RUNTIMES`
  (`freedesktop-platform-25-08`, `freedesktop-sdk-25-08`), or is
  `native-glibc` (below); any other value is refused. A td-sandbox
  sandbox's runtime
  (td-sandbox/DESIGN.md, "Runtime") is written here by root's intake,
  and a td-agent
  template's (td-agent/DESIGN.md §8, Runtime), on its workspaces'
  development instances alone. It is td's alone: where no product
  configuration is installed it is refused, since it would replace the
  host's `/usr` and the runtime store exists only on td. td-jail holds
  the runtime store's `current` as an application launch holds it (§W.9,
  "What a launch holds"), retrying three times while a collection races
  it, binds that generation's tree, and keeps the lock through stage 1's
  descriptor sweep until the instance ends; with no `current` it
  refuses, naming the declared applications that install the runtime
  from td-software, or saying that none does yet. A workspace installs
  no runtime. With a runtime, no path directory or alias source may lie
  in `/usr`, `/lib` or `/lib64`, which inside the jail would be the
  runtime's, and stage 2 refuses them again. Its confinement is weaker
  than an application's: the runtime's code runs under the workspace
  kind's seccomp filter (the development profile where that applies),
  as the caller: the sandbox's account for td-sandbox or the
  conversation's ledger account for a confined td-agent workspace on td,
  and the caller on a development host. Reviews use their leased ledger
  accounts on td and name no runtime. The runtime has the workspace's grants (its writable
  worktrees, shares or views, its network and the host-local sockets
  that reaches), and not behind the application kind's D-Bus, portal or
  Wayland boundaries. td's
  own glibc programs in the workspace can load the runtime's code too
  (the loader boundary below), so such a workspace is no host for td's
  control plane (TRUST.md, "Trust zones"), and td-builder refuses
  there, as on any system whose os-release says td and that has a `/usr`
  (td-agent/DESIGN.md §8, Runtime); `cargo` run outside td-builder is
  not refused.
- **td's glibc** (`runtime=native-glibc`, `flathub_app::NATIVE_GLIBC`).
  Not a Flathub runtime and never installed: the workspace keeps td's own
  trees, and td-jail lays out td's imported glibc where a foreign x86-64
  glibc program looks for it (the mount plan below). It is in a runtime's
  place, so the two never meet, and is td's alone as a runtime is: a
  host build of td-jail carries no glibc paths and refuses it, as does a
  host without product configuration. No path directory or alias source
  may lie in `/lib` or `/lib64`, and stage 2 refuses them again. It
  confines no differently from `native`: a workspace already runs
  whatever its account puts in its home, through td's store loader if
  need be, and this only gives that loader its conventional name. Only
  td-sandbox offers it; a td-agent template names a Flathub runtime or
  none.
- **Programs**, the entry first, are direct executable regular files,
  bound read-only and executable at `/opt/workspace/bin/<file name>`,
  their device and inode checked before and after the bind. The entry
  runs as the first of them. No package, manifest or permission file is
  involved, so nothing of §B's identity reaches the instance.
- **Path directories** name where the entry searches for programs
  first, as the host's own `PATH` does: each canonical, no link, a
  directory, holding no `:`, named once, and inside one of the system
  trees every instance binds (below), so naming one binds nothing and
  reaches nothing an instance could not already run by its full path.
  On td a path directory may lie in any output of `/td/store`, a marked
  foreign payload's among them, which the caller can already run by its
  full path outside; naming it binds nothing and makes it no tool of a
  source-built output.
  A store-based host keeps its tools in profiles under the home, which
  no instance binds, but those resolve into its store, which every
  instance does; without these an agent there finds no `git` or
  `cargo` by name. Stage 2 is told them and checks each again by name.
- **Directories** are canonical, links refused, and bound at their own
  real paths rather than below `/home/td`. Any two of them overlapping by
  path or by mount identity is refused, as is any overlap with the
  reserved trees (`/bin`, `/boot`, `/dev`, `/etc`, `/gnu`, `/lib*`,
  `/nix`, `/opt`, `/proc`, `/run`, `/sbin`, `/sys`, `/td`, `/tmp`,
  `/usr`, `/var/tmp`, td-svc's `/var/log/svc`, a linked one by what it
  resolves to), by path or by mount
  identity. As for an application grant, a reserved mount identity that
  strictly contains the identity of the caller's home as it resolves
  (td's maintenance mount of its whole volume at `/run/td-volume`) does
  not by itself refuse a directory whose identity lies strictly below
  that home's: the directory does not carry its reserved siblings.
  For a ledger caller's root-validated private home and scratch alone,
  the same exception admits that exact private root and descendants when
  a reservation strictly contains it. Equal or nested reservations and
  sibling aliases still refuse. This does not exempt a grant or a spec
  supplied by a development-host caller; their home-relative checks remain.
  Refused too is a directory that
  is or contains the caller's own home, as passwd
  spells it, as it resolves, or through a bind mount of it or of a
  directory above it anywhere in the tree: the home is absent except for
  what lies inside it and was admitted. A tree carrying a
  pseudo-filesystem below it (procfs, sysfs, cgroupfs, devpts and their
  kin) is refused, since a procfs reaches the caller's own processes and
  through them the whole host; so is a system tree carrying one. The spec
  home must be the caller's, mode 0700. The spec itself must lie outside
  every directory it grants, since the caller's own jailed tools run as
  the caller, and no directory the instance can write (the home, a
  worktree, a `write` directory) may hold td-jail's own executable or a
  spec program, by path or by mount identity: td-jail runs outside every
  jail, and a launcher may run its entry unconfined.
- **A ledger caller**'s home must be the account's own,
  `/var/lib/td/workloads/UID`, and what it reaches of the human's is its
  grant views alone: those its manifest lists (td-authd/DESIGN.md,
  "Application filesystem grants"), read and checked as an application
  launch reads them, admitted for the account's kind (a workspace's may
  list td-agent's own trees, `workload_grants::validate_view`), each the
  one mount at its view path with the identity derived for the human's
  directory, and bound at the human's own path below the human's home,
  read-only or writable as listed. A sandbox's spec has no `scratch`,
  `worktree`, `checkout`, `repository`, `read` or `write` line, and every
  view its manifest lists is bound as a shared directory. For a sandbox
  td-jail derives the two sources `/var/lib/td/workload-scratch/UID/tmp`
  and `var-tmp` beneath the same uid directory from the ledger identity.
  It binds them at `/tmp` and `/var/tmp` with the persistent scratch
  checks above. The stage-2 word `sandbox-tmp` selects those two mounts
  with a fresh `/dev/shm` and the usual per-launch `/run`. A workspace's
  (td-authd/DESIGN.md, "Workspace instances") may have, with
  `development`, exactly the four `scratch` lines of its own tree,
  `/var/lib/td/workload-scratch/UID/{tmp,var-tmp,shm,run}` in that order,
  and any role lines naming the human's directories by their persistent
  paths: each must be a view its manifest lists, at the access its role
  takes (`read` read-only, the rest writable), of a path
  `workload_grants::validate_role` admits in that role, and each view
  answers one line. `read` and `write` views are bound as shared
  directories; `worktree`, `checkout` and `repository` views are bound at
  the human's paths as those directories, and a checkout's `.git` and a
  repository's chain below are checked and bound from the view, at the
  same names below the human's path. A view no line names, another
  running instance's, is neither examined nor bound, and a line no
  view answers refuses the launch. Every view joins the directories' admission: any two
  overlapping, by source or by target, any overlap with the reserved
  trees, or one that is or contains the human's home, which stands for
  the caller's here, refuses the launch. A listed view whose target is
  reserved is left out with one line on stderr. With no manifest the
  account has none.
- **Git repositories** (td-agent/DESIGN.md §8, The git mount chain). A
  `checkout` is a worktree that is a git linked worktree: its `.git`
  must be a regular file of one name, bound read-only over it. A
  `repository` is a workspace repository, read-write and not executable,
  admitted as any directory, with its chain bound over it in this
  order: `objects/` read-write, `objects/info/` read-only on that;
  `commondir`, `config`, `config.worktree` and `shallow` (files) and
  `branches/`, `hooks/`, `info/` and `remotes/` read-only; `worktrees/`
  read-only, and each entry of it, all of which must be directories, at
  most 32, read-write on that, with its `commondir`, `config.worktree`
  and `gitdir` read-only. Every link must exist when the instance is
  admitted, not be a link, and a file must have one name; its device
  and inode are checked before and after its bind as a grant's are. So
  every directory between a repository's top and a protected entry is
  itself a mount, which the kernel will not rename or remove, and the
  isolated profile refuses every mount call. Development drops capabilities
  in the owning user namespace; nested user namespaces cannot unlock inherited
  readonly mounts or split off their locked child mounts. The chain adds at most 1024 mounts,
  a protected file must be its owner's to write (so a write to it fails
  for the read-only mount alone), and a plan's paths take at most 384 KiB
  of stage 2's argv. When the spec names a
  repository, a plain `worktree` holding a `.git` is refused: a git
  worktree is a `checkout`, whose `.git` is protected.
- **Sandbox home location.** A sandbox's root-owned development spec may
  place `home-location=personal` after `home`. The jail admits the ledger
  account's private home as usual and mounts it at the primary account's
  `/var/home/NAME` in the instance. Each authenticated view has a default
  destination relative to the private home and also retains its original
  absolute path when those paths differ. A `mount=SOURCE<TAB>DEST` line
  overrides these destinations for that source alone. Relative destinations
  resolve under the private home; absolute destinations use the jail root.
  A mount cannot cover the home, another view, or the jail's system trees.
  Views inside the writable home are hardened in private staging and
  recursively bound onto descriptor-pinned real directories.
  The private home and grants retain their own contents and mount policy.
- **Mount flags.** Every directory is `nosuid,nodev`. The home and the
  shared directories are `noexec` in the isolated profile; development's
  private home and admitted shared directories, a ledger caller's views
  among them, are executable. A ledger caller's view must lack noexec,
  and an application's must carry it: td-authd publishes a sandbox's
  views without noexec and publishes none of a source whose own mount is
  noexec (`UNSAFE.md` §16), which stage 2 would refuse as an executable
  grant.
  Worktrees are executable, because the
  agent's shell runs what it builds there. `read` directories are
  read-only. The hardening loop keeps a flag the host already set on a
  row, read-only and `noexec` included, so a grant is never wider than
  its source.

The rest of the plan is fixed. The base trees are an application's:
`/dev`, procfs, devpts, `/dev/shm`, and fresh `/tmp` and `/var/tmp`
unless persistent scratch was requested as above. `/tmp` and `/var/tmp`
are executable, since a worktree is anyway. The host's
`/bin`, `/gnu`, `/lib`, `/lib32`, `/lib64`, `/libx32`, `/nix`, `/sbin`,
`/td` and `/usr` are bound recursively read-only, `nosuid,nodev`,
executable, or recreated as the same link, and are absent where the host
lacks them; a `/usr` or a `/td` directory is required, where the host's
programs are (td has no `/usr`, and its `/bin` and `/etc` links resolve
into `/td/store`). With a runtime, the host's `/usr`, `/lib` and `/lib64`
are not bound: the held runtime tree is bound at `/usr` as an
application's runtime is (`MS_BIND`, remounted read-only, `nosuid,nodev`,
executable), and `/lib` and `/lib64` are links to `/usr/lib` and
`/usr/lib64`, the application kind's loader aliases. The read-only root recreates
td's `/bin` symlinks with `sh` pointing to `/usr/bin/bash` and `curl` to
`/usr/bin/curl`. Stage 2 checks both links and requires ordinary executable files in the
held runtime’s own `bin` directory.
`/sbin` stays the host's. A host `/run` or `/etc` link that names or
resolves into `/usr`, `/lib` or `/lib64` is then not recreated, since
there it would name the runtime's file. With `native-glibc` the host's
`/lib` and `/lib64` are not bound either: `/lib` is a directory of the
read-only root holding one link per versioned shared object of td's
glibc library directory (`libc.so.6`, `ld-linux-x86-64.so.2` and the
rest, never a link-time `libc.so`, archive or object), each to its store
file, and `libgcc_s.so.1` to gcc-runtime's, and `/lib64` is a link to
`/lib`. td-jail's target recipe compiles both store paths in, as
td-link's are, and stage 1 refuses a glibc directory with no loader, a
member that is not a regular file, or one already named
`libgcc_s.so.1`. td's glibc searches `/lib` by default, so
a program whose `PT_INTERP` is `/lib64/ld-linux-x86-64.so.2` runs with
td's loader and finds its glibc sonames there with no cache; the host's
loader files are left out of `/etc`, and a host `/run` or `/etc` link
into `/lib` or `/lib64` is not recreated. td's own programs are
unaffected: their interpreter and `RUNPATH` name the same files in the
store. Without persistent scratch, `/run` holds only a store-based host's
`current-system` link, to its resolved target when that lies in a bound
tree. `/etc` is a tmpfs holding synthesized account, group, host,
hostname and NSS files, the account the caller's identity with the
spec's home, and a compiled allowlist of host entries, a link among them
pointing where it resolves when that is in a bound tree (the dynamic
loader's cache and configuration, certificates, `gitconfig`,
`localtime`, `os-release`, `terminfo` and similar), bound read-only and
`noexec`. With a runtime, the loader's `ld.so.cache`, `ld.so.conf` and
`ld.so.conf.d` come from the runtime's `usr/etc` instead, each present
one a direct file or directory bound read-only, `nosuid,nodev,noexec`,
as an application's runtime entries are, and the host's are absent, so
the runtime's programs find its libraries through its cache. No
`LD_LIBRARY_PATH` is set. The loader boundary: td's own programs on the
workspace's `PATH` are static or linked against td's imported Debian
glibc, and nothing requires one to carry a `RUNPATH` covering every
library it needs (`builder/src/build_root.rs`'s `check_output` only
refuses an interpreter or `RUNPATH` outside the store, and only for
build-root outputs). That glibc keeps Debian's compiled-in `/usr` paths,
so in a runtime workspace a td process's library search after its
`RUNPATH` (the runtime's `ld.so.cache`, then default directories that
`/lib` and `/usr` now name in the runtime), its gconv modules
(`/usr/lib/x86_64-linux-gnu/gconv`) and its locale data
(`/usr/lib/locale`) resolve into the Flathub runtime, as does whatever
it loads or `dlopen`s by name that its `RUNPATH` does not hold (glibc's
own `dlopen` of `libgcc_s.so.1` among them, unless the process already
has it loaded): a td process there can load Flathub code built against
another glibc. This is stated, not prevented. There
is no `/home` but the admitted directories, no `/sys`,
no cgroupfs, and no host Wayland, bus, audio, fetch, tty or runtime
directory. Stage 2 reads all of it back before confinement: the exact
names of the root, of every directory between it and an admitted tree,
and of `/run`, `/etc` and `/opt/workspace`; with a runtime, the `/lib`
and `/lib64` links, `/usr`'s flags and a refused write to it, no mount
below `/usr` or at `/lib` or `/lib64`, and each loader entry again
selected from `/usr/etc` and required to be that file at `/etc`; with
`native-glibc`, `/lib` a directory with no mount at or below it holding
exactly the links derived again inside from the compiled store paths,
each to its planned file, `/lib64` the link to it, and no loader entry
in `/etc`; every
program's flags; every
mount row below every directory; each repository's chain links, derived
again inside from the fixed names and the read-only `worktrees/` and
required to be exactly the plan's in path and mode, only `objects/`
and each linked worktree's directory writable, and a worktree's only
its `.git`;
each link as the one mount at its path, mounted on the link or top it
lies in, `nosuid,nodev,noexec`, of its kind, and read-only or writable
as planned, proved by a write that fails with `EROFS` or succeeds; that
a repository holds no mount but its chain's; and that no mount exists
the plan did not make.

A workspace spec may name up to 64 `alias=NAME /canonical/source` entries
between `program` and `path`. Names are ASCII command names (letters, digits,
`-_.+`, at most 64 bytes, excluding `.` and `..`), unique within the spec.
Each source is a canonical executable regular file in an already-bound system
tree. The jail creates these symlinks under `/opt/workspace/path` in its
read-only root. Stage 2 admits the sources again and checks the exact alias
names and link targets before executing the entry. No host directory is
mounted for aliases.

The launcher discovers aliases from parent PATH directories outside those
system trees using `engine/src/host_path.rs`: only symlinks whose first
executable match in the parent PATH is that symlink, resolving into the
existing system closure. Discovery is bounded to 64 PATH directories (only absolute directories supply aliases),
4096 entries per outside directory and 64 aliases. More than 64 PATH
directories omits alias discovery; excess directory entries and aliases are
omitted, and directory-entry errors skipped, without disabling launches.
The first-match check conservatively uses executable mode bits: an earlier
file the caller cannot execute can cause an alias to be omitted. Ordinary private scripts
and links to executables outside the system closure remain unavailable.
This preserves a user's `~/.local/bin/cc -> gcc` just like any other admitted
command alias; the jail does not choose compiler fallbacks.

An isolated instance isolates the network, with loopback up. Development
keeps the host network namespace and does not change loopback flags. Both keep
§C's user, mount, PID and UTS namespaces, but maps the caller to itself
rather than to uid 1000, so a worktree keeps its owner and git's
ownership check reads it as outside. The isolated profile's seccomp program is a second
compiled one, identical to the standard filter except for its socket
rules: `socket(AF_UNIX, ...)` is refused with `EPERM` and
`socketpair(2)` is admitted for `AF_UNIX` with `SOCK_STREAM` or
`SOCK_SEQPACKET` alone, the type compared with `SOCK_NONBLOCK` and
`SOCK_CLOEXEC` masked off. A network namespace does not separate
pathname Unix sockets, so without that refusal a socket a host service
publishes in a worktree or shared directory would be a way out, and a
datagram pair could address one with `sendto`; a connected
sequenced-packet pair cannot, since the kernel discards its destination,
and Rust's `Command::spawn` creates one for every child it starts.

The launcher's standard input and output must be one stream socket, the
channel: td-jail checks that they are one socket and, in the launcher's
`/proc/net/unix` before it leaves that network namespace, that it is an
unnamed, connected Unix stream socket, since a datagram one could
address any pathname socket on the host (an accepted socket, which
carries its listener's name, is refused too). A ledger caller's channel
is instead an accepted connection: a connected stream socket carrying
exactly the intake's name, `/run/td-authd/1000/workspace`, and no
other. The name proves the channel's shape, not its origin, since any
namespace can bind a socket of that name; what makes it root's intake's
is the caller's class, a ledger account in the initial namespace,
which only root's launch starts. Stage 2 receives a clone
as its
stdout and checks it is a socket and that no terminal controls it, and
the entry receives two clones as its standard input and output, with the
null device as standard error. Its environment is exactly `HOME` (the
spec's home), `LANG=C.UTF-8`, `PATH` (the read-only alias directory, then
the spec's path directories in order, then the read-only admitted program
directory, then the ordinary directories and a store-based host's system
profile, or with a runtime td's `/bin` and then `/usr/bin`), `TERM=dumb` and `TMPDIR=/tmp`. When the assembled root contains
`/etc/ssl/certs/ca-certificates.crt`, the entry also gets `SSL_CERT_FILE`
naming that bundle and `SSL_CERT_DIR=/etc/ssl/certs`. It
starts in the first worktree, else in the home. No cgroup is created and
no data limit set: an instance keeps its launcher's cgroup and whatever
limit it inherits, and says so with one named diagnostic,
`workspace-memory-task-and-cpu-caps=unenforced`.

**Tied to its launcher.** The launcher names its own pid. td-jail's
outer process, before it starts the session bootstrap, arms the
parent-death signal and then requires its direct parent to be that pid,
so a launcher that has already gone, leaving td-jail another parent, is
refused.
Stage 1 dies with that process as it does in every launch, so killing
the launcher with `SIGKILL` ends the instance and every process in it.
The death signal follows the thread that started td-jail, so a launcher
starts it from a thread that lives as long as the process does; a
closed channel ends an entry that reads it.

### `UNSAFE.md` surface #9 (landed target state)

The normative `UNSAFE.md` roster grew with the implementation. Rung 9 landed
the namespace, descriptor, mount and capability-bridge calls; rung 10 added
`wait4(2)` with final capability removal and its reparented-orphan oracle;
rung 11 added `seccomp(2)` plus no-new-privileges operations, the exact
compiled policy and its interpreter, build-host, and target-kernel oracles.
The quoted block mirrors the resulting implemented roster in `UNSAFE.md`;
`transition.rs` is the sole caller.

> ## 9. `td-jail` — the application sandbox
>
> The `td-jail` application sandbox, whose one `syscall5` body in
> `td-jail/src/sys.rs` carries EXACTLY FOURTEEN syscalls — `unshare(2)` with
> a value-pinned namespace set, `close(2)` for inherited descriptors,
> `mount(2)`, `umount2(2)` and
> `pivot_root(2)` for the validated mount plan, `capset(2)` with
> `capget(2)` for the one-capability exec bridge, capability drop and
> their readbacks, `prctl(2)` with
> EIGHT value-pinned operations (`PR_SET_NO_NEW_PRIVS`=38,
> `PR_GET_NO_NEW_PRIVS`=39, `PR_SET_PDEATHSIG`=1, `PR_CAPBSET_DROP`=24,
> `PR_CAPBSET_READ`=23 — the readback mount-plan step 16 requires,
> which an earlier draft mandated in the plan while forbidding it in the
> roster — `PR_SET_DUMPABLE`=4, `PR_GET_DUMPABLE`=3, and
> `PR_CAP_AMBIENT`=47 with its own three pinned
> sub-operations, `PR_CAP_AMBIENT_RAISE`,
> `PR_CAP_AMBIENT_CLEAR_ALL`, and `PR_CAP_AMBIENT_IS_SET`.
> That last one is a correction: a draft left 47 out on the grounds that
> clearing the permitted set clears the ambient set "which the `capget`
> readback confirms", and `capget(2)` does not RETURN the ambient set —
> it carries effective, permitted and inheritable only, so the one
> readback in step 16 that had no way to observe what it asserted was
> the one about the set that survives an `exec`. `PR_SET_SECCOMP` is
> still deliberately absent), `seccomp(2)` with
> ONE pinned operation (`SECCOMP_SET_MODE_FILTER`=1, flags selected only from
> `{0, SECCOMP_FILTER_FLAG_LOG=2}` by the proof plan), `wait4(2)`
> and `kill(2)` for the reaper, `prlimit64(2)` for §P's per-process
> backstop — which is here because `std` exposes NO rlimit API at all,
> and because setting only the soft limit is a bound the application may
> raise on itself, so both halves of the pair are written before `exec`
> and read back through the same call — `setsid(2)` for the application
> transition and cgroup cleanup processes' controlling-terminal detachment,
> and `ioctl(2)` with exactly THREE value-pinned requests:
> `SIOCGIFFLAGS`=0x8913 and `SIOCSIFFLAGS`=0x8914 use a pinned 40-byte
> `ifreq` with interface name pinned to `lo`, while `TIOCSCTTY`=0x540e uses
> scalar argument zero only after the fresh terminal's identity is proved —
> reached only from `transition.rs`,
> the module that executes a mount plan. Two of those are amendments the
> maintainer's premise bought rather than avoided, and each replaced
> something worse:
> `kill(-1, SIGTERM)` then a bounded reap then `SIGKILL` replaces relying
> on the kernel's namespace teardown, which is correct for CLEANUP —
> PID 1 exiting does SIGKILL the namespace — but cannot give a
> reparented descendant the chance to exit gracefully; and the `ifreq`
> pair replaces leaving `lo` down. This is the builder's namespace jail
> arriving on the target side, and the port is a copy of
> `builder/src/sys.rs`'s shapes
> with the grandfathered parts left behind: no `pre_exec` (the stage
> boundary is a spawned process, so the namespace work runs in ordinary
> post-`main` code, and `pre_exec` is itself an `unsafe fn` — taking it
> would be a second scoped allow of a different shape), and no `fork`
> (`Command` spawns stage 2, which IS PID 1 of the pid namespace
> unshared before it).
>
> **`getppid(2)` is deliberately NOT here, and the reason is a corrected
> mistake worth recording.** Two successive drafts gave the PDEATHSIG
> re-check to `/proc/self/stat`'s fourth field and then to `getppid(2)`,
> arguing the second was safer because `comm` may contain spaces and
> parentheses. Both are WRONG for this caller: stage 2 is PID 1 of a new
> PID namespace, its parent is in an ancestor namespace and therefore
> invisible, and both report **0 unconditionally** — a check that cannot
> observe what it exists to observe. A pipe held open by stage 1 answers
> it with no syscall at all (§A), which is why the roster shrank by one
> rather than swapping one entry for another.
>
> `prctl` and `seccomp` are operation-carrying syscalls the way `ioctl`
> is request-carrying, so the operations are the surface: each is pinned
> by value and the two entry points refuse anything outside their named
> arrays before issuing. The seccomp program is compiled-in policy,
> never caller data — a caller-supplied filter would make this contract
> a formality — and its instruction count is part of its Rust type, so
> `sock_fprog`'s length is derived from the array it bounds rather than
> written beside it. The `sock_filter` word layout and the
> length-beside-pointer pair are each built by one tested function,
> because a swapped `jt`/`jf` is a well-formed program that jumps the
> wrong way. Capabilities are dropped and READ BACK, no-new-privs is set
> and read back, and the filter is read back out of the fresh
> `/proc/self/status` (`Seccomp: 2`, `NoNewPrivs: 1`) before anything is
> spawned, because nothing observable distinguishes a jail whose filter
> did not load from one whose did — until an attack, which is the wrong
> place to learn it. `wait4(2)` is here because stage 2 is PID 1 of its
> namespace and must reap the orphans a targeted `Child::wait` cannot
> see — td-init's argument, one applet narrower.
>
> Deliberately NOT in that surface: `fork`/`execve`/`pre_exec` (safe
> `Command` plus the two-stage re-exec cover all three); `mknod(2)` —
> device nodes are BIND-MOUNTED from the host `/dev`, which a user
> namespace permits where `mknod` it refuses, and which cannot mint a
> node the host does not already have; `chroot(2)` (the old root is
> removed with `pivot_root` and `MNT_DETACH`, which chroot cannot do);
> `setuid`/`setgid`/`setgroups` (the map is identity and written through
> `/proc` as ordinary files — there is no setuid helper ANYWHERE in this
> design, a jail more privileged than its caller being the thing user
> namespaces exist to not need); `setns(2)` (the constructor never joins
> a namespace a caller supplied); `sethostname(2)` (the UTS namespace is
> unshared and the name inherited); `TIOCSCTTY` — **admitted for one case,
> after two corrections**: the first draft excluded it because an app
> supposedly got no controlling terminal, which was false before the
> application bootstrap established containment; the second because no
> terminal policy existed. The policy now exists: under `devices=tty` stage
> 1 issues exactly one non-stealing `TIOCSCTTY` on its own stdin, a fresh
> pseudo-terminal slave, from the session the bootstrap proved, and reads
> the result back — the documented ioctl-request amendment `UNSAFE.md` §9
> records. Without the grant nothing changed: the jail removes `/dev/tty`
> and inherited terminal descriptors, and both bootstrap paths still prove
> `tty_nr=0`; `statfs(2)`
> (nothing in this design issues it — with packages in the image,
> nothing writes gigabytes at launch); `mmap(2)` (nothing here maps anything —
> but see §M, which anticipates that the GPU path WILL need a
> mapping-shaped amendment, of a different class from this
> syscall-instruction layer); and any `ioctl` request beyond the two
> `ifreq` ones — in particular no terminal or device control, the
> jail's other relationship to `ioctl` being that its FILTER denies two
> of them. A FIFTEENTH syscall, a third ioctl
> request, a ninth prctl
> operation, a fourth `PR_CAP_AMBIENT` sub-operation, a second seccomp
> flag, an arch
> beyond x86-64, or a caller-supplied BPF program is an amendment here;
> `td-jail/src/main.rs`'s confinement tests assert the roster and its
> FOURTEEN value-pinned numbers, the eight prctl and one seccomp operation
> values, the namespace and mount flag rosters, the whole `asm!` block
> including which register each argument lands in and that
> `options(nomem)` stays absent (the kernel reads the filter program and
> the mount strings through pointers and writes the capability and wait
> buffers back through others), that the crate names the unsafe lint
> exactly twice, that `jail.rs` is the wrappers' only caller, that no
> module aliases or imports out of `sys`, and that every fixed buffer
> length is pinned in the SHIPPED build. `sys.rs`'s own tests then issue
> what can be issued, because every assertion above is about source TEXT
> and a wrapper that returned `Ok(())` without issuing anything would
> satisfy all of them.

---

## D. `td-busd` — the D-Bus broker

One **session** bus at `/run/td-bus/1000/bus`, owned by the reserved
broker UID/GID 992 (`tdb1000`). Firstboot creates `/run/td-bus` as
root-owned 0755 and its `1000` child as broker-owned 0755 after durable
identity enrollment. The socket is 0666; the listener admits only kernel
UID 0 (portal supervision), UID 991 (dedicated portal), UID 1000
(current human and jail clients), and application UIDs in the immutable
deployment policy before connection quota reservation or authentication.
Other reserved service UIDs and applications absent from that deployment
remain refused. Refusals allocate no connection worker and share the
existing first-and-every-64 log sampling. The public socket does not
promise availability against local connection floods. `run-session`
requires UID 992 and checks every directory's owner and type; it cannot
create a missing runtime. The `td-bus` directories require exact mode
0755. Root and `/run` must be traversable, without special mode bits or
group/other writers; a read-only 0555 root remains valid. Firstboot
repairs only a root-owned creation interrupted before ownership
publication; a broker-owned child with altered permissions is refused.
This profile is fixed to the stock human owner 1000. Generic `run
--socket PATH` retains its private 0600 host/test endpoint and never
widens a caller's parent. The stock jail binds the protected host
endpoint at its own `/run/user/1000/bus`; clients inside keep their
existing bus address. There is no system bus: nothing on td speaks one,
and the first thing that wants one is a design review rather than a
config file.

**Deployment application identity.** `run-session` loads
`/etc/td-bus-applications.tsv` and the workload account ledger,
`/var/lib/td/accounts.tsv` (td-authd/DESIGN.md, "Workload account
ledger"), before binding. The image generates the declarations, a regular
root-owned 0444 file, from the shipped applications, with exact `own`
grants from each package's permission declaration; it carries no uid.
The broker pins `/etc`, refuses links, other writers, non-regular or
multiply-linked files, and reads at most 64 KiB plus one overflow byte.
The canonical ASCII format is a `td-bus-applications-v2<TAB>1000` header
followed by name-sorted rows of `application<TAB>class<TAB>comma-separated
sorted owned names`, class `service` (the application runs as its own
account, the ledger's application row of its name). `personal` is refused. Rows have unique application names; limits
are 256 applications and 32 owned names each. A service application whose
name the ledger does not hold is declared but inactive. The broker reads
the ledger again when a peer's uid in the application range, or a
declared application, has no row and the file changed since its last read,
and keeps the fresh ledger only when it extends the one it holds; a
ledger it cannot read at start admits no application until it changes
(td-authd/DESIGN.md, "Workload account ledger"). Stock names use the intersection of the principal
and launcher grammars defined in §B. Reserved broker/portal names are
never grants. Multiple reviewed applications may receive the same
owned-name grant; ownership arbitration remains the broker's ordinary
queue, and the grant includes permission to address the current holder.

The stock registry accepts only installed names with exactly those
grants in sorted order and an empty service-activation list. td-jail
emits the sorted names from its parsed permission policy. An application UID may
register only its own name. Before it enters a jail, a positively proved
unconfined application process becomes `Launcher`: it may register but
cannot own names, address peers or portals, activate portal services,
learn host PIDs, or obtain a jailed `td.AppId`. Proven jailed lineage must
agree with its kernel UID's name and grants; disagreement fails closed. `Unknown`
lineage stays denied. UID mapping for EXTERNAL claims never selects this
role. Generic host/test brokers retain their caller-supplied registry.

Application identities and private state are active. The stock registry
requires the ledger UID assigned to the name, including mail and news. Root's trusted portal connection cannot register an app
either. The declarations are rebuilt for the selected deployment; the
workload account ledger and the persistent UID reservations also retain
removed applications' rows and do not grant them access to a deployment
that does not declare them.

`td-busd` also **absorbs `xdg-dbus-proxy`**. Upstream starts a filtering
proxy per sandbox and bind-mounts the proxied socket; td bind-mounts the
real broker socket into every jail and the broker enforces per-connection
policy itself. One process, one socket, no per-app proxy to supervise,
and the policy input is the same file upstream's proxy reads.

### Auth

```
C: \0AUTH EXTERNAL 31303030      ("1000" hex-encoded)
S: OK <32-hex-guid>
C: NEGOTIATE_UNIX_FD
S: AGREE_UNIX_FD
C: BEGIN
```

Only `EXTERNAL`. A stated UID must resolve to `SO_PEERCRED.uid` through the
connecting process's kernel UID map. The transport holds its peer pidfd and
requires it to name the same positive PID before and after reading
`/proc/<pid>/uid_map`. This is the namespace at the map's open, not a promise
that a peer cannot subsequently change namespaces. The result selects only
which UID an EXTERNAL claim may spell: application identity still comes from
the independent lineage check, and accounting and connection credentials keep
the external kernel UID. The map grants no application or service role.

The supported map is one nonempty extent, either the full identity map or the
single-entry map td-jail creates. Reads are bounded to 128 bytes plus one
oversize sentinel; malformed records, multiple extents, overflow, missing UID
coverage and unreadable or reaped peers all withhold identity. Linux renders a
same-namespace map relative to that namespace's parent. With a full identity
map of its own, the broker can interpret that column directly; this is the
stock image path and needs no cross-UID namespace-link access. A remapped
broker instead compares the device/inode identities of its own and the peer's
`/proc/<pid>/ns/user` targets, inside the same pidfd bracket. It holds both
namespace files open to prevent inode reuse, and rechecks the peer's current
namespace after either decision. A changed or unreadable namespace withholds
identity. Equal namespaces use the unchanged kernel UID. Different namespaces
use the peer's map as expressed in the broker's namespace. This is a sampled
admission state, with no permission bypass or promise that the peer cannot
change namespaces after the final observation. This supports the target
recipe sandbox and host test brokers without requiring a privileged service.
The remapped-broker path requires ptrace-read access to the peer's user
namespace link. A remapped host broker without that access refuses the
peer's identity; this path is not a general cross-UID container fallback.
The initial-namespace stock broker uses the map-file path above instead.

A remapped broker supports its own namespace and count-one peer maps; a peer
in an ancestor namespace whose map cannot express its UID remains unsupported.
An unsupported map yields `Unknown` and the existing denied-identity policy.
Such a peer may still complete the ordinary unmapped EXTERNAL handshake and
receive an explicit method refusal; empty EXTERNAL remains allowed and never
establishes a role.

A jailed app seeing UID 1000 can therefore authenticate while the broker
records its different external UID. This does not activate reserved per-app
UIDs, relax registration policy, or provide a host upstream-bus proxy.

Two related notes on what `EXTERNAL` does *not* require. It does not
require the broker's own uid to match the client's — the mechanism
verifies a claimed identity against the peer credential, and the server's
identity is not part of that check — so a broker running as a dedicated
uid can authenticate a uid-1000 client (§L revisits what that buys).
Empty
`AUTH EXTERNAL` may enter the `DATA` exchange (sd-bus's spelling). A
client that skips `NEGOTIATE_UNIX_FD` is refused any message carrying a
descriptor, per spec. `REJECTED`: `ANONYMOUS`, `DBUS_COOKIE_SHA1`, and an
identity that decodes and is not this peer's — non-numeric, signed, or
another uid. The connection ends on: a second `BEGIN`, a `BEGIN` before
the handshake completes or carrying an argument, lines over 4 KiB, more
than 16 auth commands. Unknown commands get `ERROR` without changing
state, and so does a command whose ARGUMENT cannot be read — an
unreadable hex identity claims nobody, so nothing is refused, and the
specification reserves `ERROR` for a peer that "did not understand the
arguments to the command" and requires the sender to "continue as if the
command causing the `ERROR` had never been received". `REJECTED` there
would end an attempt no one made.

The jail's first registration connection claims its outside UID before
unsharing. Its completion connection is made after installing the user
namespace map and claims its inside UID. Both authenticate to the same
external kernel UID; phase-two ownership checks retain that external UID.

### Messages

16-byte fixed header (endianness `l` or `B`, type, flags, version 1, body
length, nonzero serial, header-field array length), then `a(yv)` fields —
PATH, INTERFACE, MEMBER, ERROR_NAME, REPLY_SERIAL, DESTINATION, SENDER,
SIGNATURE, UNIX_FDS — then the body at 8-byte alignment. **A
client-supplied `SENDER` is rejected**; the broker inserts the
authenticated unique name.

The signature grammar covers `y b n q i u x t d s o g h a( ) a{ } v`.
Alignment: 1 for `y`/`g`/**`v`**; 2 for `n`/`q`; 4 for `b i u h s o` and
**`a` (the array's own u32 length prefix)**; 8 for `x t d`, structs and
dict entries. Arrays and variants were missing from an earlier draft of
that list, which is the kind of omission that does not fail loudly — a
parser that guesses an array's alignment reads a plausible length from
the wrong offset — so the roster is one table with a test per entry
rather than prose. Strings carry a u32 length and a NUL; signatures a u8
length and a NUL; arrays a u32 payload length then padding to element
alignment, **and the padding is counted outside the declared length**,
which is the second thing that list has to say and the first thing a
fresh implementation gets wrong.

**D-Bus marshalling is the only wire format this design implements.** An
earlier draft had to argue that it must not share code with a GVariant
reader — the two look alike and differ in every load-bearing detail,
alignment-with-padding versus framing offsets, `g` versus `s`, a message
endianness flag versus fixed byte order — and §B.6 removed the GVariant
reader entirely, so the argument is settled by there being nothing to
share with.

Bounds, each a named constant with a refusal test: 64 KiB header fields,
16 MiB body, nesting 32, signature 255, 64 descriptors per message, 64
queued descriptor attachments per recipient, 256 match rules and 64 KiB
of rule text per connection, 128 pending replies, 64 connections — the last **per
instance as well as globally**, since every other bound in that list is
per-connection and a single global one is a denial of service any jailed
app can perform by opening 64: the portal, the compositor's own clients
and every other application are then locked off the bus by an
application that did nothing but connect.

**An array is bounded by BYTES, and a flat element cap was a bug in a
draft of that list.** "1,000,000 array elements" reads as a sensible
anti-exhaustion bound and breaks ordinary desktop traffic: `ay` is how
D-Bus carries a blob, so a notification icon or a clipboard payload is a
byte array of millions of elements, well inside the 16 MiB body the same
line permits. The specification bounds arrays in bytes for exactly this
reason and says nothing about counts. So the byte limit is the bound —
already implied by the body cap and checked against the array's own
declared length — and a COUNT limit applies only where elements are
containers, which is where per-element work is unbounded and where
nesting depth alone does not bound it.
Malformed padding, non-normal booleans, invalid UTF-8, invalid paths or
names, integer overflow, missing mandatory fields, zero serials,
signature/body mismatch, and descriptor-count mismatch all disconnect the
sender.

**Queue limits are in BYTES, not messages, and an earlier draft's
"4,096 queued messages" was a denial-of-service written as a bound.**
Multiplied by the 16 MiB body limit beside it, that permits 64 GiB queued
per connection — and the memory is charged to `td-busd`, not to the app's
cgroup, so §P's caps do not touch it and the machine dies rather than the
attacker. A message count cannot bound memory when message size is
separately bounded; only bytes can. So: **a per-connection outgoing-queue
byte ceiling and a global one**, both named constants, with a message
count kept only as a secondary guard against many tiny messages. Reaching
the per-connection ceiling **refuses the SENDER with
`LimitsExceeded` and leaves the recipient alone** — amended from
"disconnects that connection", for the reason the landed section below
gives: the ceiling is one maximum message, so two of them back to back
exceed it whatever the recipient does, and the sender picks the moment.
Reaching the global one is a broker-level condition that disconnects the
largest consumer rather than refusing service to everyone, and is logged
as a distinct diagnostic because it means a policy elsewhere is wrong.
The test is a client that subscribes broadly and never reads.

### `org.freedesktop.DBus`

`Hello` (assigns `:1.N`; anything before it disconnects), `RequestName`/
`ReleaseName` with `ALLOW_REPLACEMENT`/`REPLACE_EXISTING`/`DO_NOT_QUEUE`
and a bounded owner queue, `ListNames`, `ListActivatableNames`,
`StartServiceByName` as the no-activation compatibility query described
below, `NameHasOwner`, `GetNameOwner`, `GetConnectionUnixUser`,
`GetConnectionUnixProcessID`, `GetConnectionCredentials` (carrying the td
extension `td.AppId` for sandboxed connections), `AddMatch`/`RemoveMatch`,
`GetId`, `Peer.Ping`, `Peer.GetMachineId`, minimal
`Introspectable.Introspect`, and the `NameOwnerChanged`/`NameAcquired`/
`NameLost` signals.

**Those methods are FILTERED PER CALLER, not answered globally**, which
is the difference between a policy and a decoration. `ListNames`,
`ListActivatableNames`, `StartServiceByName`, `NameHasOwner` and
`GetNameOwner` answer only about names the caller may `see`; a name it may
not is reported as
absent, in the one consistent story rather than as an error that
confirms it exists. `NameOwnerChanged` is filtered the same way, since a
signal is a subscription-shaped version of the same question. And
`GetConnectionUnixProcessID`/`GetConnectionUnixUser`/`GetConnectionCredentials`
answer only about peers the caller may see — a sandbox has no business
learning another instance's host pid, which is both an identifier for
`/proc` spelunking outside the jail and the input to the lineage walk
this broker's whole identity story rests on. A draft listed the methods
as permitted and said nothing about their answers, which would have made
the `see` policy a filter on calls the caller never needed to make. And
the two peers a jailed caller may ask about, itself and the broker, are
answered with **no pid**: `GetConnectionUnixProcessID` reports it unknown
and `GetConnectionCredentials` carries the uid without a `ProcessID`
entry, the same shape as a pid the kernel could not report. The number
is one in the broker's PID namespace, which the caller's own closes, and
its own host pid is the one a jail has least business learning. Only a
caller the lineage walk proved unconfined is told a pid; an unproved one
is treated as jailed, because a disclosure that fails open is privilege
up.

Match rules parse `type`, `sender`, `interface`, `member`, `path`,
`path_namespace`, `destination`, `arg0`…`arg63`, `arg0path`…`arg63path`, and
`arg0namespace`, with exact D-Bus escaping. `eavesdrop=true` and
`BecomeMonitor` are refused. A signal is delivered at most once per
connection however many rules match.

### Sandbox policy

At accept: `SO_PEERPIDFD` → `fdinfo` → pid → the registered jail
instance, bracketed by a second read of the same pidfd (see the
peer-identity subsection below for why the number alone will not do). The
default sandboxed policy may own no name; may call the
`org.freedesktop.DBus` subset above; may call any
`org.freedesktop.portal.*` member and receive its replies and **directed**
signals (a `Request.Response` arrives as a directed signal, which is what
makes portals work with no other grant); receives broadcasts only from
portal-owned names; and gets `AccessDenied` for everything else, with
broadcasts silently undelivered rather than errored — answering a message
that was not addressed to you is worse than dropping it.
`[Session Bus Policy]` `see`/`talk`/`own` entries from authenticated
metadata widen that. Of the three, `own` is implemented: it reaches the
broker through `td.Jail1`'s registration and is what a sandboxed application
holds a well-known name by. `see` and `talk` are parsed and refused, because
which imported services a sandbox may address is a decision this section owes
rather than a mechanism it is waiting on.

That grant is one-directional and the implementation reads it so. A
sandbox may CALL a portal member and RECEIVE its replies and directed
signals; it may not ORIGINATE a directed signal at anything, which is the
reverse channel and is not among the grants above. Such a signal is
dropped in silence rather than errored, for the reason the sentence above
gives about broadcasts: a signal has no reply, so a refusal would be a
message its sender has no serial for. What the implementation refuses
with `AccessDenied` is narrower than "everything else" reads — a name a
caller may not SEE is reported absent instead, since an error confirming
the name exists is the disclosure the filter is there to prevent. See the
per-caller filter subsection later in this section.

**Portal names are RESERVED, not merely conventional.** "Broadcasts from
portal-owned names" is a trust statement, and nothing above made it one:
`org.freedesktop.portal.*` was a name like any other, so an *unsandboxed*
uid-1000 process — which this design deliberately leaves unrestricted —
could claim it after a restart and start receiving sandboxed apps'
portal traffic, including their FileChooser paths and whatever a Request
carries. That is not an escape from the jail; it is a same-uid process
doing what same-uid processes may do, which is exactly why the *broker*
has to be the one to refuse it. So the portal name set is a **compiled-in
reservation** owned only by the connection the supervisor registered as
the portal at startup, `RequestName` for a reserved name returns
`AccessDenied` to every other connection sandboxed or not, and the
reservation survives the portal's death — a restarted portal re-registers
through the same supervised path rather than racing for the name.
The same argument covers `org.freedesktop.DBus` itself, which is the
broker's own and was never claimable, and it is why the two are one
table.

**The ambiguous case fails closed.** A pid whose `/proc` is unreadable or
gone at accept refuses the connection, because failing that direction is
privilege up.

**Identity is lineage, not just `/proc/<pid>/root/.flatpak-info`.** This
is a correction to the obvious design and it matters for exactly the app
this project exists for: a nested Firefox child can change its mount
namespace and so change what `/proc/<pid>/root/.flatpak-info` resolves to.
So the broker holds `{instance, app-id, stage-2 pid, start time, permitted
service names, owned bus names}`, and a connection is authenticated by
**descent from that registered PID 1**. The pid the broker starts from is
expressed in the *broker's* pid namespace, so it stays meaningful even
though the app sees itself in a nested one — true of `SO_PEERCRED.pid`, and
true of the `Pid:` line a pidfd's `fdinfo` carries, which is what the accept
path actually reads and which reports in the namespace of the process doing
the reading. `NSpid:` is the per-namespace chain and is deliberately not
consulted: its innermost entry is 1 for every jail. A process whose lineage
cannot be proven is denied. Unsandboxed same-uid connections are
unrestricted — td's existing trust model, stated explicitly in §E — but
**"unsandboxed" is a proved answer here and not a fallback**, because the
two sentences you just read would otherwise resolve the same ambiguous peer
in opposite directions. The broker's three-valued reply, and why the middle
answer is provable, are in §E.

**Every EDGE of that walk is validated, not just its endpoint.** An
earlier draft checked the connecting pid's start time before and after
and called pid reuse closed; it is not. The walk reads
`/proc/<pid>/stat`'s ppid at each hop, and an *intermediate* ancestor can
exit and have its pid reused between two hops — after which the walk
continues up a lineage that is not the one it started in, and lands on
the registered stage-2 pid by a path that never existed. The endpoint
check cannot see this, because both endpoints are exactly what they claim
to be.

So each hop records `(pid, starttime, ppid)` and the whole chain is
re-verified after the walk completes, with **two invariants that make a
substituted ancestor detectable**: every recorded start time must be
unchanged on the second read, and a parent's start time must be **less
than or equal to** its child's, which a reused pid violates because the
reusing process necessarily started later than the child that named it as
parent. The second is the cheap one and it is what catches the race the
first can miss. A chain that fails either is `Unknown` — denied, per the
three-valued rule above — rather than retried, since a retry under an
active attacker is a loop rather than a resolution.

This is a walk over `/proc` and it is inherently a sampled view. The
durable fix is a kernel-maintained boundary — a delegated cgroup whose
membership the kernel maintains, or pidfds held from the moment each
process is created. A pidfd is a handle on a process rather than on a
number, so a boundary expressed in pidfds is not subject to pid reuse;
note that this is a claim about the HANDLE, and that the pid NUMBER a
pidfd reports does return to the allocator once the process is reaped,
which is why the peer-identity use below re-reads rather than assuming.
§P already
delegates a cgroup per instance for resource caps; **using
`cgroup.procs` membership as the identity oracle instead of a `/proc`
walk is the better design and costs nothing new**, since the cgroup must
exist anyway. Take it if the delegation lands before the broker does;
the `/proc` walk with validated edges is the fallback for the ordering
where it does not, and it is what this section specifies because the
design cannot yet assume that ordering.

**Registration is two-phase, because the pid does not exist when the
instance does.** Registering the whole record "at launch" is
chronologically impossible: stage 1 unshares and spawns stage 2, and only
then is there a stage-2 pid to name. So:

1. **Before unsharing**, stage 0 registers `{instance, app-id, permitted
   service names, owned bus names}` and receives an opaque one-shot
   token. The instance exists; it has no pid and accepts no connections
   yet.
2. **Stage 1 completes the registration** with `{stage-2 pid, start
   time}` under that token, on its own broker connection — the pid is
   what `Command::spawn` returned, already in the broker's namespace for
   §A's reason. (§A's parent-death pipe is not this channel: it runs
   stage 1 → stage 2, and the broker is on neither end.)
3. **Only then does stage 1 release stage 2**, and this is a requirement
   on the JAIL rather than a description of the broker. A draft of this
   list said "only then does the broker accept connections for the
   instance", which is not something the broker does or could do: it
   accepts every connection and answers the identity question about it.
   `Command::spawn` returns with stage 2 already runnable, so between
   phase two and the release there is a window in which stage 2 — or the
   application it execs — can connect. §E refuses a strict descendant of
   a pending registrant, correctly, and §D fixes identity AT ACCEPT, so
   that connection is denied for its whole life even though the
   registration completes a millisecond later. §A already has the gate:
   stage 2 blocks on the proof pipe, and the write that releases it must
   come after `Complete` succeeds. On any failure stage 1 kills and
   reaps stage 2 instead of releasing it — the same requirement as
   "stage 1 refuses to proceed without the token", stated at the point
   where it is actually enforceable.

That token is also what makes §A.0's completeness invariant checkable:
**stage 1 refuses to proceed without it**, so entering the jail without
having registered is a refusal rather than an unregistered instance.

**Application identity follows the assigned external UID.** The stock
broker constrains registration to the installed name and exact grants
assigned to the external application UID. Human UID 1000 cannot register
applications. A compromised application launcher can label its own child
as an instance of its assigned application, which is the authority it
already holds; it cannot select another installed application identity.

A connection arriving between the two phases is refused rather than
queued — the ambiguous case fails closed, as above — and the token is
consumed on completion, so a second attempt to bind a pid to an instance
is an error rather than a takeover. Reading the pid out of stage 1 rather
than letting stage 2 announce itself is deliberate: stage 2 is inside the
jail by then, and a record the confined process supplies is a record the
confined process chooses.

### Activation

There is no host-service activation: there are no `.service` files on td
and the portal is a supervised unit whose `ready=` proves it is up.
`StartServiceByName(su)` is accepted only as a compatibility QUERY for an
already-running service. Zero flags and a well-known name are mandatory; a
visible live service returns `DBUS_START_REPLY_ALREADY_RUNNING`, and an
absent or hidden one returns `ServiceUnknown`. It never starts a process.
This narrow answer is load-bearing for GDBus, which probes the method while
constructing a proxy for an existing service and treats `UnknownMethod` as
fatal before asking `GetNameOwner`.

But **app-local services (dconf, and whatever an app
ships) must activate inside the app's namespaces**, so: the spec
compiler parses the authenticated app/runtime `.service` files at build
time, stage 2 opens a
private activation listener not mounted into the sandbox, the permitted
names are predeclared at registration, and a matching
`StartServiceByName` is forwarded to that instance, where PID 1 validates
the name against the predeclared set and spawns literal argv. Only
`Name=` and a bounded literal `Exec=` grammar are accepted — no shell, no
environment expansion, no `PATH` lookup. The broker queues at most 64
calls for five seconds while the service claims its name. An app cannot
activate another instance's services.

Because those listeners are per-instance and private, the collision that
one bus would otherwise have — two sandboxes each wanting to own
`ca.desrt.dconf` — does not arise: neither of them claims it on the
shared bus, each claims it on its own listener, and the broker's
predeclared set is per instance. That is name virtualization arrived at
by construction rather than as a feature, and it is worth naming as the
reason a global broker can serve app-local services at all.

**Auto-activation, not only the explicit call.** D-Bus activates on an
ordinary method call addressed to an unowned but activatable name — that
is the mechanism almost everything actually uses, since a client calls
`org.gtk.vfs.Daemon` rather than calling `StartServiceByName` first. A
broker that activated only on the explicit request would leave every
such call failing with `NameHasNoOwner`, and the failure would look like
a policy denial rather than a missing feature. So a call to a predeclared
activatable name that no connection owns enters the **same** queue-and-
activate path described above, with the same five-second bound and the
same per-instance validation; the difference is only what triggers it.
The reply is delivered when the service answers, or the pending call is
errored on timeout — never dropped, because a caller waiting on a serial
that will never be answered hangs rather than fails.

### `UNSAFE.md` surface #10 (landed)

The surface is landed and normative in `UNSAFE.md` §10. It is THREE
syscalls, not the four this section drafted:

```
| 10 | `td-busd` | `recvmsg(2)`, `sendmsg(2)`, `getsockopt(2)` |
```

`close(2)` came off between draft and landing. The draft carried it from
the hand-rolled descriptor owner the very next paragraph rejects; once the
`OwnedFd` adoption is taken, `std` performs every close and the crate has
no close of its own to make. Keeping the row as drafted would have
rostered a syscall no line of code issues, which is the failure this file
exists to prevent, pointed the other way.

`getsockopt` accepts only `SOL_SOCKET` with `SO_PEERCRED` or
`SO_PEERPIDFD`, each pinned at its own call site. `SO_PEERCRED` uses a
fixed `[i32; 3]` buffer whose length is pinned in the shipped build, since
the kernel writes exactly `sizeof(struct ucred)` through the pointer — and
the landed wrapper compares the length the kernel writes BACK against that
size before believing the words, because a short write leaves a zeroed uid
that reads exactly like `root`. `recvmsg` pins `MSG_CMSG_CLOEXEC` and a
control buffer sized for exactly 64 descriptors; `sendmsg` pins
`MSG_NOSIGNAL`. The body is `syscall5`, since `getsockopt` takes five
arguments.

The sole caller is `transport.rs`. The draft named `auth.rs` too, and that
turned out to be wrong: the handshake needs no syscall of its own, because
the transport reads the bytes and hands them to a `settle()` that is pure.
A confinement test pins the narrower list.

**How a forwarded descriptor is owned.** The compositor preserves exact
SCM_RIGHTS ownership for SHM pools, keymaps and clipboard endpoints. Procfs
reopening checks inode permissions again, so even regular files can fail
across UIDs. A broker also carries sockets, whose procfs reopen fails with
`ENXIO`, and `anon_inode` descriptors such as eventfd, which fail with
`EACCES`. Reopening creates a new open-file description where it succeeds,
so it does not preserve the shared description SCM_RIGHTS defines.
A forwarded descriptor here is freight: it is recounted
against the message's `UNIX_FDS` field (mismatch disconnects the sender),
forwarded by number, and closed.

The first draft held it as a bare integer in a hand-rolled owner whose
`Drop` called the rostered `close(2)`, specifically so the crate could
assert it never names `from_raw_fd`. **That is reinventing RAII to keep
an `unsafe` count down, which is the exact trade the maintainer's premise
refuses** — a hand-rolled owner is a fresh chance at a double-close or a
leak, in a type `std` already ships correct. So td-busd instead takes
**one scoped `OwnedFd::from_raw_fd` adoption**, in one named function,
recorded as a second scoped allow of a *different shape* from the syscall
layer — a descriptor adoption — with its own confinement test asserting
that the adoption appears exactly once and nowhere else. A partial
`sendmsg` attaches SCM_RIGHTS only on the first write.

**The adoption happens BEFORE any validation, and the ordering is the
whole point.** An earlier draft adopted "immediately after the
`SCM_RIGHTS` count is validated", which leaks every descriptor on exactly
the messages that matter: the kernel has already installed them in the
process by the time `recvmsg` returns, so a message whose `UNIX_FDS`
disagrees with its ancillary data — the malformed case, the attacker's
case — disconnects the sender while the descriptors stay open forever. A
few thousand such messages exhausts the broker's descriptor table, and
the resulting failure is `EMFILE` on an unrelated later connection.
Validation cannot precede ownership because ownership is what makes the
cleanup path work at all: **every descriptor `recvmsg` returns enters an
`OwnedFd` first, in the same function, before `UNIX_FDS` is compared,
before the body is parsed, and before any policy runs.** Then a refusal
is an early return and the `Drop`s do the rest.

`MSG_CTRUNC` is checked and rejected explicitly for the same reason, and
it is rejected AFTER the adoption above rather than before — which is the
whole reason the ordering is stated as a rule rather than left to the
obvious reading. The flag means the kernel had more ancillary data than
the control buffer could hold, and the delivery is PARTIAL rather than
absent: the descriptors that fit are installed in this process exactly
like any others, and only the excess is closed by the kernel. A draft
said "closed by the kernel, so nothing leaks", which is true of the
excess and false of the rest — and a reader who believed it would write
the one bail-out that leaks, since the malformed case is precisely where
the flag appears. What the flag actually costs is that the message is now
a lie about what accompanies it, so treating a truncated control buffer
as a successful receive is how a `h`-typed body value ends up indexing a
descriptor that was never delivered.

Which is the last rule here: **a body value of type `h` is an INDEX, and
every one is bounds-checked against the descriptors actually received**,
not merely against the `UNIX_FDS` count. The count says how many arrived;
it says nothing about whether index 7 exists when three arrived, and a
parser that checks only the count will happily hand a caller the wrong
descriptor from an adjacent message.

**What enforces the 64-connection bound.** The global half is exact and cheap:
the listener reserves one place using `SO_PEERCRED` before it starts a lineage
walk. That reservation bounds the identification workers as well as live
connections, so a deep ancestry cannot serialize the listener or create an
unbounded thread queue. The worker then resolves the same once-at-accept
lineage identity that connection policy will use and atomically converts its
place to the final authority key. Every process proved to descend from one
registered jail is charged to that instance string, so forking does not mint
new shares. A proved unconfined process uses its process as a fallback key.
All peers whose lineage is unknown and therefore receive no instance
authority share one fail-closed key: rotating an already-reaped connecting pid
cannot mint shares for sockets it left behind. On a kernel that cannot answer
`SO_PEERPIDFD` at all, those peers collectively stop at one 16-connection
share; policy already makes every one unusable there. The per-key number is a
quarter of the global ceiling.

**A second bound the list above does not state, and needs.** "64
descriptors per message" is per message; a broker also has to bound what
is queued and unclaimed. Per connection that is 64, since one legal
message may carry that many — but 64 connections at 64 descriptors is
4096, past a 1024 `RLIMIT_NOFILE`, so a per-connection cap alone produces
exactly the `EMFILE` it was added to prevent. The queue is therefore
charged against a BUS-wide budget of four messages' worth, which leaves
the connection sockets, the listener and stdio their room.

**Four bounds this landing does NOT have, named so they are not
rediscovered.** A served connection has no idle or authentication timeout,
so a peer that connects and never writes holds its slot until it leaves.
That is bounded rather than open-ended — the per-instance share above means one
app can hold only its own quarter, not the bus — but the slot is held
indefinitely, and the bound that should replace "indefinitely" is a
deadline on completing the handshake. Second, `inbox` and `frame` retain
their high-water capacity per connection, so peers each sending one
near-maximum message pin their size in memory charged to `td-busd` rather
than to the app cgroup; the descriptor budget above is the pattern a byte
budget would follow. Third, the generic host/test socket is umask-wide
between `bind` and the `chmod` that makes it 0600. A private 0700 parent
covers that window. The stock session socket deliberately permits every
UID to connect and applies its kernel-UID guard before reading protocol
bytes; it does not depend on a private socket mode.
Fourth, the descriptor budget charges a receive after `recvmsg` has
installed its descriptors, so one message's worth per connection sits
outside every count for the length of one pump; across every connection
receiving at once that is the per-message cap times the connection ceiling,
and reserving before the receive is the bound that would close it, not a
wider budget.

**The stale-socket check is narrowed, not atomic.** `bind` refuses a path
whose socket still has a listener, which is what stops a second broker
silently displacing a running one and stranding its peers. Two starts
racing inside the window between that `connect` and the `unlink` can still
both conclude "stale". Closing that needs arbitration this design has not
specified — a lock file with stale recovery, or a syscall not on surface
#10's roster — and `td-svc` supervises exactly one instance, so the
remaining race is a misconfiguration rather than an expected path. Stated
here rather than left for a reader to rediscover.

Deliberately absent: `socket`/`bind`/`listen`/`accept` and byte I/O (all
`std`), arbitrary socket options, `SCM_CREDENTIALS`, and any syscall a
D-Bus *service* would need. Also absent, and worth naming because a
broker looks like it needs one: `poll(2)`/`epoll_*`. Stable `std` exposes
no readiness API, so multiplexing would buy a FOURTH rostered syscall for
a concurrency the session bus does not have; `td-busd` serves one
connection per thread and blocks in `recvmsg`.

What is landed of the above is the complete bounded broker path.
Descriptors are adopted first, queued as freight, and claimed by the
message whose `UNIX_FDS` says so, with a bound on how many may sit
unclaimed. The `h`-index bounds check is in the codec: `wire.rs` refuses
an index at or past the count `decode` was given, so a body value naming a
descriptor that did not arrive is a decode failure rather than a lookup.
The broker preserves the `UNIX_FDS` header, transfers descriptor ownership
and its global quota charge with the frame, bounds queued attachments per
recipient, and attaches them on that recipient's writer thread. Directed
calls and matched broadcasts carry descriptors only to recipients that
also completed `NEGOTIATE_UNIX_FD`; a directed call that expects an answer
gets `NotSupported` when its recipient did not negotiate. If a reply would
carry descriptors to a caller that did not negotiate, the broker consumes
the authenticated pending-reply record and answers the original call with
`NotSupported` rather than silently losing both the reply and its record.

**Which layer counts the descriptors, and how pipelining is framed.**
"Mismatch disconnects the sender" is enforced in `message.rs`, which takes
the number that arrived and refuses any message whose `UNIX_FDS` is not
EQUAL to it. On a Linux stream, ancillary data is a barrier: one `recvmsg`
may return bytes sent before the control-bearing write together with that
write and its descriptors. The transport therefore never lets a receive
cross the end of the D-Bus frame it is assembling. It reads the fixed header,
then at most that frame's declared remainder, and only then decodes against
the freight accumulated inside those reads. Missing and surplus descriptors
both disconnect; neither can drift into an adjacent message. Two legal
descriptor-bearing `sendmsg` calls pipelined without waiting are an end-to-end
regression, beside cases that put the descriptor only in the following frame
or add an undeclared descriptor to this one.

The broker-wide 256-descriptor budget includes outbound queues now that
ownership follows a forwarded frame. If stalled recipient writers fill it,
the receive path disconnects the connection holding the most queued
descriptor attachments and retries, up to `MAX_CONNECTIONS` times, mirroring
the broker-wide byte remedy. It does not make the next unrelated sender the
victim of pressure it merely observed. Each attachment is also charged to
the admission key of the connection HOLDING it, in two counts per key with a
quarter of the ceiling each: the sender's key's FREIGHT count while the
descriptors are unclaimed or in dispatch across that key's connections, and
each recipient's key's QUEUED count once a frame carrying them is queued to
it, with no empty-queue exception, since every connection of a key holds
nothing at some moment. The two are counted apart because different hands
fill them: what is queued to a key is what its peers send while one of its
connections is not reading, and one count would make a sibling connection's
next descriptor, its own sending, the price of that stall. A recipient key
at its queued share refuses the attachment with `LimitsExceeded` to the
sender, as one recipient's own ceiling does, and nobody is disconnected for
it; a sender key at its freight share is refused at the receive path, as one
connection's unclaimed bound is, since nothing but that key's own sending
fills the count. The sender's freight charge is held until every recipient's
key has been charged for its copy or the message is dropped, so a batch in
dispatch is never in nobody's count. One key's two full counts reach half
the ceiling and cannot fill it, so relief of the largest holder needs
several keys holding at once — several KEYS, and the bullet under "Every one
of those was a problem between PEERS" says why one application can be more
than one. The holder it removes is the connection holding the most queued
attachments, a backlog that is its own to read: the shares bound what one
key can bring to the ceiling, not which connection the remedy picks, and a
connection below its key's share can be the largest. An unidentified peer is
bucketed under the one unknown key for descriptors as for connections, so
unidentified peers share one pair of counts and one of them at the freight
share is refused for all of them; what makes a peer more than unknown is the
lineage walk, not the broker. Two drafts are worth recording. One charged
the SENDER's key for what recipients held, and a recipient that stopped
reading then cost an honest sender its connection at sixty-four attachments,
where the ceiling's remedy had cost the recipient its own; the charge
follows the holder because the holder is what keeps the broker's descriptor
open. The other kept one count per key for both kinds and gave the freight
share back at dispatch, before the recipients were charged: a stall on one
of a key's connections then refused its siblings' sending, and several
connections of one key could each hold a batch in dispatch that no count
saw. A share refusal met partway through relief, because another connection
of the same key filled the freight share between one relief and the retry,
ends relief there with that refusal: no relief can clear it, and a loop that
went on would evict holder after holder for pressure that is the sender's
own.

### What is landed of the bus interface

Names, directed routing, the per-caller filter, authenticated
pending-reply ownership, well-known name ownership, the permission file's
`own` grant that widens it, and bounded match rules are landed. Of the
`org.freedesktop.DBus` roster above: `Hello` (assigning
`:1.N`, with anything before it disconnecting and a second one ending the
connection, and announcing the assigned name like any other name gained),
`RequestName` and `ReleaseName` with the owner queue, `ListNames`,
`ListActivatableNames`, the no-activation `StartServiceByName`
compatibility query, `NameHasOwner`,
`GetNameOwner`, `GetConnectionUnixUser`, `GetConnectionUnixProcessID`,
`GetConnectionCredentials`, `AddMatch`, `RemoveMatch`, `GetId` and
`Peer.Ping`, plus `NameAcquired`, `NameLost`, and filtered
`NameOwnerChanged` signals. The private two-phase `td.Portal1.Prepare` and
`td.Portal1.Activate` supervisor capability is landed at `/td/Portal1`; its
exact process-and-name rules are recorded in the reservation subsection
below. A `Hello` that omits
its `DESTINATION` is accepted, because there is nothing else a connection
with no name could be addressing — the broker is the only peer it can
reach — and requiring the field made the no-destination case unreachable
in the routing match while turning a lenient one into a disconnect whose
stated reason was "Hello before Hello". Absent:
`Introspectable.Introspect` and `Peer.GetMachineId`.

**Absent means `UnknownMethod`, not silence.** A client told its match
rule was installed and then never signalled is worse off than one told
there is no such method: the first waits, the second fails. So the bus
answers every call it cannot serve rather than dropping it, and
`ListActivatableNames` answers with an EMPTY array rather than an error
because that is the true answer — td has no service activation, and
nothing on this bus starts because it was called. `StartServiceByName`
similarly says only that a caller-visible service is already running; it
returns `ServiceUnknown` otherwise and never changes the bus.

A method called with the wrong arguments is `InvalidArgs` and the
connection continues. That is the same rule read the other way: a bad
CALL is not a bad peer, and a draft disconnected for a name lookup with
no name in it — which its own comment said it did not do. The check is
on the SIGNATURE, not on the first argument's type: a draft read
`args()[0]` and ignored the rest, so a lookup with a spare argument, or
a no-argument method called with a body, ran as though it had been
called correctly. A lookup's argument is also validated as a bus name,
because a string that cannot be owned by anyone is a malformed question
rather than a name with no owner. `Hello` is the one method whose
arguments are not checked, and cannot be: an error reply has to be
addressed, and a connection that has not said `Hello` has no name to
address one to.

**The broker's own methods are at the broker's own object.**
`org.freedesktop.DBus`'s methods are answered only at
`/org/freedesktop/DBus`; `org.freedesktop.DBus.Peer` is answered wherever
it is addressed, because the specification puts `Peer` on every object a
connection exposes. Without the distinction a call to an application's
own path, addressed to the bus name, would be answered by the broker as
though it were that application's object. `Hello` is held to the same
rule on all three counts — the bus's name, the bus's interface and the
bus's object — which is also what keeps the no-`DESTINATION` case above a
live branch rather than a dead one. A draft checked the name and the
object and left the interface out, so `org.example.Thing.Hello` earned a
unique name.

**The per-caller filter is landed.** It was the gap that mattered most
in this section, and the shape of it was: everything answered globally,
so `ListNames` reported every unique name on the bus to every caller and
`GetConnectionCredentials` reported any peer's uid and pid to any peer.
The broker was correct for a single-user session of mutually trusting
peers and was not the confinement boundary §D describes. It now is, for
the surface it has.

`policy` decides, from the three-valued identity and nothing else.
`Unconfined` is unrestricted, which is the positive grant §E specifies
rather than a fallback. `Unknown` is denied every other peer,
which is the ambiguous case failing closed: a peer whose lineage the
broker could not prove must not collect the grant it was unable to
demonstrate. It keeps the broker and its own unique name, and that is a
consistency requirement rather than a softening — the connection has
already been told both, and a first draft that hid them had the bus deny a
peer the name `Hello` had just handed it while still answering its
`GetId`. `Jailed` is the same plus the reserved
`org.freedesktop.portal.*` namespace, so an unplaceable peer is strictly
below a sandboxed one rather than differently placed.

Below Linux 6.5 no peer can be identified at all, so every connection is
`Unknown` and the bus routes nothing between peers. That is fail-closed
behaving as specified rather than a degradation to be worked around, and
it is one more reason the image pins 7.x. Nothing else — §D's default sandboxed policy grants the
portal and the `org.freedesktop.DBus` subset, and the portal is how a
sandbox asks for anything outside itself.

Three consequences worth stating rather than discovering. First, the shipped
`td-portal` now makes the activation and routing substrate observable through
one uniform read-only Settings service and an intentionally denied Background
Request. No consent or compositor-mediated interface and no Session-producing
interface is exported, so these services do not imply the rest of §E. Second,
an instance's
connections cannot see EACH OTHER: §D's default grants the portal and the
broker, and same-instance peer-to-peer traffic is not among them. If a real
application turns out to
need it, that is a reviewed widening with its own argument, not something to
assume. Third, this filter decides WHO may be addressed and not WHAT may
be sent; message type is a separate rule, and it now exists — a confined
peer may CALL and may not originate a directed SIGNAL. See the pending-reply
paragraphs later in this section.

What this filter does NOT make private is everything a peer shares with
every other peer rather than learns by asking. Unique names are handed out
from one sequential counter and never reused, so a peer that reconnects can
count the arrivals it did not see. Admission takes a cheap global and
provisional per-process reservation before the lineage walk, then atomically
converts it to the registered instance's bounded share; unprovable peers share
one fail-closed key. The outgoing budget is bus-wide, and §D's remedy for
exhausting it disconnects the LARGEST CONSUMER — which is a receiver, so a
peer permitted to talk to the portal can pressure the portal off the bus by
talking to it. These are shared-resource observation and denial of service,
not the directed-message boundary this section is about, and per-caller
quotas are where they get addressed.

**Which methods a confined peer may call is settled the other way, and
this is the part a draft got backwards.** The whole
`org.freedesktop.DBus` roster stays callable; it is the ANSWERS that are
filtered. A `see` policy expressed as refused calls is a filter on
questions nobody needed to ask, and it would also tell the caller that
the thing it asked about is the kind of thing that exists.

**A name the caller may not see is ABSENT on every path that ANSWERS A
QUESTION about it, the send path included.** What a peer can infer from
what it shares with every other peer is a separate matter, and the last
paragraph of this subsection is where that is accounted for. `ListNames` omits it, `NameHasOwner` answers false,
`GetNameOwner` and the three credential lookups answer `NameHasNoOwner`,
and a directed message to it that WANTS A REPLY is refused with
`NameHasNoOwner` — not `AccessDenied`. One that wants no reply is dropped
in silence, which is the rule the broker already followed for a name with
no owner and is the same story told to a caller who is not listening.

**A REPLY is exempt from this FILTER, because the filter is about who may
be ADDRESSED and not about what may be sent.** A method return or an error
is addressed by `reply_serial` to a caller that already reached this
connection, so filtering it by the sender's talk set drops the answer to a
call the broker itself delivered — the caller waits until it times out and
the callee is told nothing. §D grants a sandbox the portal's replies, so the
symmetric direction cannot be a denial.

Exempt from the filter is not exempt from every test. A reply is governed by
OWNERSHIP instead, which is the stricter one: it is carried only when the
broker's pending-reply table says this connection is the one that call was
routed to. That table is landed — see the pending-reply paragraphs later in
this section — and it closes what this passage used to record as a residual,
that a confined peer could address a forged reply anywhere.

A peer's own credentials are exempt with its own name, and its host pid is
the one entry that exemption does not carry (the no-pid rule above): a
confined peer asking about itself is told its uid and its app-id, and
`GetConnectionUnixProcessID` on its own name is `UnixProcessIdUnknown`. An
earlier draft of this passage argued the other way, that a peer's own
number buys it no ancestry it does not have and that hiding it would have
two lookups disagree about one name. The first is true and beside the
point: the number is an INIT-namespace identifier that the caller's own
namespace closes, useful for spelunking outside the jail whoever it
names, and its own is the one a jail has least business learning. The
second is met by withholding it from both lookups, since the rule is the
caller's rather than the name's.

§D asks for `AccessDenied` for what the default policy does not permit and
separately that an unseeable name be reported absent "rather than as an
error that confirms it exists". On a directed send the two rules meet, and
the second governs — but not for the reason a draft of this gave. The
reason is NOT that `AccessDenied` is inherently a disclosure: the policy is
consulted before the directory is, so a refusal is issued without the
broker having looked, and its timing does not depend on whether the name is
there. The reason is that `AccessDenied` would DISAGREE with the four
lookups. A caller told "no owner" by `GetNameOwner` and `AccessDenied` by a
send has learnt from the contradiction exactly what both answers were
shaped to withhold. Every one of these answers goes through one `may_see`
for that reason: a filter whose paths disagree is a hint.

**`td.Jail1` is the one live `AccessDenied`.** A confined caller is
refused the registration interface outright rather than told it is not
there. It is not a secret — the difference from a name is that a peer
which may not use an interface is better told so than left calling a
method that appears not to exist — and it is the interface that CREATES
confinement records. A jailed peer may not rewrite its own instance.
Unconfined human callers cannot register applications. Application UIDs remain bound to
their immutable name and grants.

What the filter depended on had already landed, which is what made this
increment reviewable on its own: the registration protocol and the
lineage walk were built and `GetConnectionCredentials` already carried
`td.AppId`, with nothing consulting any of it to decide an answer. An
identity that is wrong is worse than one that is missing, so the oracle
landed first and the first denial landed second.

What IS the broker's word rather than the caller's, already: the uid and
pid a credential lookup reports are `SO_PEERCRED` taken once at accept
and held in the directory, so a peer cannot describe itself into a
different answer. `td.AppId` joins them on the same terms — decided at
accept from the kernel's pid, stored, and never recomputed, because a
lineage is a statement about a process tree at an instant and re-walking
it later would answer about a tree that has moved on.

### What is landed of jail identity

**Registration is `td.Jail1` at `/td/Jail1`.** §D specifies the two
phases and their contents and does not name a wire interface, so this
landing chose one: `Register(s instance, s app_id, as services, as owned)
-> s token` and `Complete(s token, u pid)`, on td's own interface at td's own
object rather than as additions to `org.freedesktop.DBus`. That
interface belongs to the specification, and private methods hung off it
would be indistinguishable from standard surface to anything that
introspects the bus. The name carries a version from the start for the
same reason `org.freedesktop.systemd1` does: this is a private protocol
between two td programs, and one digit now is cheaper than a flag day
later.

The start time is NOT an argument to `Complete`. §D describes the record
as `{stage-2 pid, start time}` and the broker reads the second field out
of `/proc` for itself, because it is the field every later reuse check
rests on and a registrant-supplied value would be the one part of the
record the registrant chooses. A pid that is already gone completes
nothing.

**The pid is not taken on trust either, and a draft did take it.** Under
that version any session peer could open a registration and complete it
with any pid it could read; completing with pid 1 makes every later
connection in the session walk into the attacker's instance and be handed
its app id. Two checks close it, and both are things the broker sees for
itself rather than assertions about the caller: the connection that
completes must be the connection that opened, and the pid must be a CHILD
of that connection's process.

That is a requirement on td-jail rather than an observation about it,
and it is recorded here as one: stage 1 must be the same PROCESS that
performed phase one, and stage 2 must be its direct child, which is what
`Command::spawn` produces. A launcher that registered on behalf of a
sibling would be refused.

The same process, and deliberately not the same CONNECTION. A draft
claimed the connection, which is the stronger rule and would break the
only launcher there is: §A step 0 closes every descriptor above stderr
between the `unshare` and the spawn, so the connection stage 0
registered on is gone before stage 1 has a pid to report. Stage 1
reconnects. What holds across both phases is the pid — and, since the
landing below, the pid together with the start time the broker read at
phase one — because `unshare(CLONE_NEWPID)` does not move the caller. This also rules out a
tempting cleanup: dropping a pending registration when the connection
that opened it closes would discard every legitimate registration at
exactly the moment §A sweeps descriptors.

The parentage proof alone does not authenticate an app name. The stock
application-UID policy supplies that binding and refuses human-UID
registration. Generic development brokers retain the caller-supplied name.

**The app id is graded as a td identity, not as a bus name.** A draft
used the bus-name grammar, which is wrong in both directions: §B's
identity section defines an application's identity as a short flat name
— `firefox`, `darktable` — and a bus name requires an interior `.`, so
every real td identity would have been refused while `:1.7`, a unique
name the broker hands out and nobody may claim, would have been
accepted. The broker now applies the same 1–32-byte language td-jail's
`validate_application_name` applies. Predeclared service names are held
to the WELL-KNOWN name grammar for the matching reason: a service is a
name the instance intends to own, and a unique name is not ownable.

**The token is 16 bytes of `/dev/urandom`, not a serial.** A draft
reasoned that it need not resist guessing, because anything able to guess
it could call `Register` itself. That covers creating a new instance and
misses the move that matters: CONSUMING somebody else's in-flight
registration. The real stage 1's `Complete` then fails — and by then
stage 2 has been spawned, because its pid is what that call was going to
carry — so a live jail exists with no registration on record, which is
exactly the `Unconfined` answer §E exists to prevent. An unreadable
`/dev/urandom` refuses the registration, because every fallback is a
predictable token.

`NO_REPLY_EXPECTED` withdraws the reply, not the work. Both registration
methods are dispatched ABOVE the broker's no-reply guard: a `Complete`
dropped for want of a reply would leave a running stage 2 with no record,
which is the same `Unconfined` again. A draft had them below it, on the
strength of a comment stating that no bus method changed state — true
when it was written, false once these landed.

Moving them there cost a guard that had been holding by accident. Only
a METHOD_CALL may be dispatched as a method, and `wants_reply` is false
for every other type, so nothing below the no-reply guard could ever
run for a signal. Above it, a SIGNAL named `Register` at `/td/Jail1`
registered an instance. Both arms now test the message type the way
`Hello`'s caller always has.

**The walk validates edges, and one of §D's two invariants does the
work.** Both are implemented and both are red-checked separately —
recorded start times must be unchanged on a second read, and a parent's
must not exceed its child's — and the second is what catches the
substitution the first can miss, exactly as this section predicted. The
separately part was a review finding: one fixture killed both checks at
once, so weakening the re-read alone passed the suite, and staging a hop
that changes BETWEEN the two reads is what distinguishes them. A third check did not survive: a draft also
required each hop's recorded ppid to equal the parent the walk moved to,
which cannot fail, because the walk builds the chain by following that
ppid. Removing a check that cannot fire is worth recording, because a
reader counting defences would otherwise count three.

`/proc/<pid>/stat` is parsed by splitting at the LAST `)`. The second
field is `comm`, it may contain spaces and parentheses, and it is
attacker-controlled through `prctl(PR_SET_NAME)` — so a process named
`") 1 999999"` forges its own ppid against any parser that tokenizes the
line. This is the sort of thing that is obvious once written down and
absent from most implementations.

**Two lifecycle rules §D does not state, both availability first and
both with a security edge §D does not name.** An instance whose stage-2
process is gone is REAPED rather than refused for ever: the accounting
pass cannot distinguish "this instance ended" from "this instance's pid
may have been reused underneath the walk I just did", so without reaping
one ordinary application exit would make `Unconfined` unsayable for every
later connection until the broker restarted. Reaping is safe on this
section's own terms — stage 2 is PID 1 of the instance's pid namespace,
so killing it kills the namespace, and a dead instance has no live
descendants to misattribute.

But a dropped record travels with the walk. A draft pruned the registry
and then answered off the pruned copy, which quietly converted §E's own
`Unknown` case into `Unconfined`: "a registered stage-2 pid is no longer
where the registry says" is the observation §E denies on, because that
pid may already have been taken by something in the chain about to be
walked. A second draft refused every connection that observed any reap,
which is sound and too broad — a rogue can schedule it, by registering
its own child, completing, killing it, and letting the next connection
trip over the stale record, and because identity is fixed at accept that
connection is denied for its whole life.

What makes an answer unsound is narrower and checkable: the dropped pid
standing in THIS connection's lineage. That is the only way its reuse
could have bent the chain, and it is checked against the walked chain
rather than assumed. Peers elsewhere in the process tree are answered
normally, and the record is gone either way, which is what keeps a jail
that simply exited from denying the session for ever.

An instance the broker could not READ is a third case and is treated as
neither. `fs::read` fails for reasons that say nothing about the
process — `EMFILE`, `ENOMEM`, a line that does not parse — and a draft
read every failure as death: the connection that observed it was
refused, which
looks safe, but the record was dropped, and the NEXT connection from
inside that live jail resolved `Unconfined`. Only `ENOENT` licenses
dropping a record. Anything else refuses without reaping.

And a registration that stands between its phases for longer than
`PENDING_LIFETIME` is dropped, loudly. §E's rule is that a registration
in flight makes `Unconfined` unsayable, and what §E does not say is that
the party who could clean up a half-finished one is exactly the party
that is no longer there — so a stage 0 that died between the phases
would deny the session until the broker restarted.

Which peers it denies is narrowed to the registrant's strict
DESCENDANTS, and the narrowing matters in both directions. A first
version refused `Unconfined` to every peer while any registration was
open: safe, and wide enough that any uid-1000 process could deny the
whole session by opening a registration it never finished. It can be
narrowed exactly, because stage 2 is a CHILD of the registrant —
`unshare(CLONE_NEWPID)` moves the caller's children into the new
namespace rather than the caller — so every peer that could belong to a
pending instance descends from the pid that opened it. The registrant
itself is excluded, or the broker would deny the connection whose next
message is `Complete`.

The deadline is swept by `Register` and by `Complete` as well as by
`resolve`. Without that a token older than the deadline completes
whenever no `resolve` happened to sweep it first, which makes the
deadline a property of traffic rather than of time.

`Register` sweeps BOTH sides of the ceiling, pending and live. Otherwise
it is a one-way ratchet: 64 abandoned registrations, or 64 instances
whose jails exited without any connection ever arriving, refuse every
later launch until some connection happens along. A first fix swept only
the pending side and left the identical defect in the neighbouring
collection.

An expiry is fail-CLOSED only because of an invariant that lives in
another component: `Complete` then finds no token, and §D requires stage
1 to refuse to proceed without one. A stage 1 that ignored a failed
`Complete` and launched anyway would produce an application the broker
has no record of, which resolves `Unconfined` — full portal access for
the process that is certainly confined. That is the single most
important thing for the increment that wires td-jail to get right, and
it is why the expiry logs rather than passing quietly.

**The peer's own pid is proved by a pidfd, and this is how.** The walk
validates every ancestor edge and says nothing about its own starting
point. `SO_PEERCRED` cannot supply one. The kernel samples peer
credentials at `connect(2)` and holds a `struct pid` reference — which
keeps the struct alive without reserving the number, so `free_pid`
returns the number to the allocator when the connecting process is
reaped and `pid_vnr` still reports it. A peer that connects, passes its
socket to a sibling and exits can therefore have its pid recycled before
the broker reads it, with the delay under the peer's control through the
listen backlog. The walk would then describe whichever process now holds
that number, and the dangerous direction is a confined peer resolving
`Unconfined`.

So the broker takes the pid from `SO_PEERPIDFD` instead — a second
value-pinned `getsockopt` option on surface #10, recorded in `UNSAFE.md`
§10. **The argument is liveness, not reservation, and an earlier draft of
this section had it wrong.** That draft said a pidfd "cannot be recycled
by definition"; the claim is true of the HANDLE and false of the NUMBER.
Holding a pidfd across a reap does not stop the pid being handed out
again, which is measured rather than reasoned about. What the descriptor
buys is the ability to ask: `/proc/self/fdinfo/<pidfd>` reports the pid
while the process is alive AND while it is a zombie, and `-1` once it has
been reaped — and a reap is exactly what has to happen before a number
can be reused.

Hence the rule, and **both halves are load-bearing**: read the pidfd
before the walk, to learn which pid to start from and to refuse a peer
that has already been reaped; read it again after every `/proc` read that
an ANSWER rests on, and require the same pid. The qualifier is exact: a
lookup that refuses part-way — an instance the sweep could not read, a
broken chain — returns before the second read, and is refused on the
strength of having read something it could not vouch for rather than on
any conclusion drawn from it. The second read is the one the
soundness rests on — if the pidfd names the peer at the end, the peer was
never reaped in between, so its number was never free, so every `/proc`
read taken while the lookup ran was a read of this peer. One read alone
does not get there: the peer can be reaped and its number reused between
that read and the walk, and the walk's own re-read of hop zero would then
find the impostor's start time unchanged and pass. The check applies to a
`Jailed` answer as much as to an `Unconfined` one, since a recycled pid
that lands on a registered instance misattributes one application's
connection to another.

A kernel without `SO_PEERPIDFD` (below 6.5; td pins 7.x) answers
`ENOPROTOOPT`, which is `Unknown` — denied — rather than an accept
failure. Refusing the CONNECTION would take the session bus down
entirely, and would do it to the compositor and the terminal as readily
as to a jail.

**The two registration calls are told who is calling the same way, and
the pending record is a pid AND a start time.** The paragraphs above
fixed the identity walk and left the registry sampling: `Register` and
`Complete` were handed `SO_PEERCRED.pid`, so the recycled number that
would have misdescribed a connection could equally open a registration
in somebody else's name — and `Complete`'s "the same process that opened
it" rule compared two numbers across a gap the registrant need not
survive. The gap is not removable: §A closes every descriptor above
stderr between the phases, so the two calls necessarily arrive on
different connections. That is what makes a number the wrong instrument
for the comparison rather than merely an imprecise one.

Two changes, and neither is sufficient alone. First, the broker takes
the caller's pid from a fresh `SO_PEERPIDFD` at each of the two calls
and refuses a caller it cannot identify; that covers a registrant which
has already been REAPED, whose stale number the socket still reports.
Second, the record stores the registrant's start time and phase two
compares it; that covers a registrant whose number has already been
handed to a live process, which the liveness oracle by itself would
identify quite correctly as somebody — just not as the process that
opened.

**What the pidfd buys at a registry call is liveness and not a different
number**, and a review corrected a draft of this section that implied
otherwise. `SO_PEERCRED` and `SO_PEERPIDFD` render the same
`sk->sk_peer_pid`, so whenever the descriptor names a pid at all it is
the pid the socket already reported. The difference is what each can be
asked: the socket keeps reporting its number after the process behind it
has been reaped and the allocator has handed the number on; the
descriptor says whether that has happened. "Reaped" and not "exited" is
exact — a zombie's `fdinfo` still reports its pid, which is right,
because an unreaped pid is an unavailable pid and availability is the
only property at issue.

**The start time is read inside the same two-read bracket the walk
uses**, and a review found the version without it. The broker reads the
pidfd, reads `/proc/<pid>/stat`, and reads the pidfd again requiring the
same pid; only then is the pair a caller. One read is not enough for the
reason it was not enough for the walk: the peer can be reaped and its
number reused between the pidfd read and the `stat`, and phase one would
record the impostor's start time — while the peer that transferred its
socket away before dying still has a controller on the other end to take
delivery of the token. Both later checks would then agree with each
other about a process that was never this connection's peer. The
registry therefore reads no `/proc` entry for its own caller at all; it
is handed a pair, because a read outside the bracket cannot say whose
entry it read.

**The pending-registration rule matches that pair too.** A registration
in flight denies `Unconfined` to the registrant's strict descendants,
and matching the registrant by number alone handed that lever to chance:
a registrant that ended with its registration open would deny every
descendant of whichever process next received its number, for the rest
of `PENDING_LIFETIME` and without that process having registered
anything.

A kernel without `SO_PEERPIDFD` now refuses LAUNCHES and not merely
identity. `Register` and `Complete` are refused along with everything
else the descriptor is needed for, and §D requires stage 1 to refuse to
proceed without its token, so on such a host no jailed application
starts. That is the fail-closed direction and it is stated rather than
discovered: td pins 7.x, and a broker that cannot tell one process from
another should not be recording which application a process belongs to.

The pid `Complete` NAMES — stage 2's — stays a bare number, and soundly.
A registrant may only name a process whose parent it currently is, so a
stage-2 number that was reaped and reused can only be reused by another
of the registrant's own children. The worst available is mislabelling a
process it already owns, which is the v1 app-id exposure recorded above,
rather than a reach into somebody else's.

**td-jail performs this protocol, and every application the image starts
at boot does it.** Every jailed application is a registered instance and
reports `td.AppId`. A deployment application UID outside a jail is a
registration-only `Launcher`; ordinary human-UID processes with proved
unconfined lineage remain `Unconfined`. The stock policy fixes installed
names and grants for each assigned execution UID. A launcher may register
only its own name; the human owner cannot register an application. Confined callers cannot register another instance.

**What the launcher sends is fixed by its own grammar, not by anything
the application controls.** The **app id is the application's td name** —
already the launcher key, the store path shape and the state directory —
so the bus credential names the same thing the rest of §B does instead of
introducing a second identity. The two crates could not share a constant
when this was written, each being a standalone one-package lock (the gate
now admits a sibling roster crate by path; folding the copy is its own
reviewed change), so td-jail's
`validate_application_name` and td-busd's `valid_application_id` are the
same language written twice; a td-jail test reads BOTH of td-busd's
ceilings out of that crate's source rather than restating them, because
a name this side accepts and that side refuses is a launch that fails at
boot and nowhere earlier.

The **instance name** is that app id, a dash, and sixteen hex characters
of fresh randomness. It names a LAUNCH rather than a program: two windows
of one application are two instances, and the broker refuses a name a
live instance already holds. Hence random rather than the pid — a pid is
unique only among live processes, which is the property this section
spends its length not relying on. It is deliberately not the stage-2
proof token: that token is a one-shot secret, an instance name is an
identifier the broker compares and quotes back in its refusals, and a
secret spent as a name stops being one.

The **service list is empty**, and that is the honest statement rather
than a placeholder. Predeclared names are for app-local activation, which
remains absent and is separate from both well-known-name ownership and
supervised portal startup. `RequestName` and the permission file's exact
`own` entries are landed; the empty service list says only that td-jail
starts no app-local D-Bus service.

**Both orderings in the list above are pinned by a source-level test**,
in `td-jail/src/main.rs`'s confinement module, because no type expresses
either. What phase one must precede is the SPAWN: the pending
registration has to exist before anything inside the jail can connect.
Putting it before the `unshare` as well is the cheap half — a refused
registration then costs no namespaces, no mounts and no child to reap.

An earlier version of this paragraph gave a different and false reason:
that a registration opened after the `unshare` would name a pid the
broker could not see. It would not. `unshare(CLONE_NEWPID)` does not move
the caller, the identity map keeps the launcher at uid 1000, a pathname
AF_UNIX socket is indifferent to a new network namespace, and stage 1
keeps the old root — which is the same set of facts that lets phase two
open a fresh connection at all. Two reviewers caught it; it is corrected
here rather than quietly dropped, because the false version made an
ordering look load-bearing for a reason it is not.

**Phase two could not run at all between bf868804 and the commit that
fixes it.** The facts above -- that stage 1 keeps its pid, its uid and
its old root across the `unshare`, so it may open a fresh connection for
phase two -- are all true, and one more fact makes them insufficient:
after `unshare(CLONE_NEWPID)` the kernel refuses `CLONE_THREAD`
outright, because `copy_process` requires `pid_ns_for_children` to equal
the caller's active pid namespace and the `unshare` has just made them
differ. td-jail's connect deadline is a helper thread,
`std::thread::spawn` PANICS rather than returning an error when the
kernel refuses, and so every real launch aborted at `Complete` with
`failed to spawn thread`.

Measured rather than inferred, in both directions:
`unshare(NEWUSER|NEWNS)` leaves threads working and adding `NEWPID`
gives `EINVAL`; and a single-threaded binary that registers, unshares
for real, spawns a stage 2 and completes against a live broker aborts
before the fix and answers `OK` after it.

Why the host tests missed it is worth recording, because it applies to
anything else guarded this way: libtest runs each test on a spawned
thread even at `--test-threads=1`, so a cargo test process is already
multithreaded and `unshare(CLONE_NEWUSER)` refuses it with `EINVAL`. The
whole namespace transition is therefore unreachable from an in-process
test; only the real launcher, or a purpose-built single-threaded binary,
gets there. The confinement tests assert the ORDER of the calls in
`launch_application`, which was correct throughout, and the bus interop
test talks to a real broker without ever unsharing. The QEMU boot gate
would have caught it and is not reachable in this environment, so it has
not been rerun; the fix's evidence is the standalone reproduction rather
than a boot.

The deadline is what gives way. `within` attempts the helper with
`Builder::spawn`, which returns an error where `thread::spawn` panics,
and runs the work inline when the kernel refuses -- with the work parked
in a slot so a refusal hands it back rather than dropping it. A draft
PREDICTED the refusal with a throwaway probe thread instead; three
reviewers took that apart, and the version that discovers it has no
window between the question and the act.

**Nothing bounds a phase-two connect, and this document said otherwise
for one commit.** A draft claimed the jail unit's readiness deadline as
a backstop. It is not one: td-svc marks a unit whose `ready=` never
succeeds as failed, which settles ordering so dependents proceed, and
neither signals the process nor schedules a retry -- so `restart=always`
has nothing to restart -- while a compositor launch has no readiness
deadline at all. A stage 1 blocked in `connect` therefore stays, with
its stage 2 alive and blocked reading the proof pipe.

It is a cost of the fix rather than a regression: phase two's deadline
has never once worked, because the helper it needs cannot exist after
the unshare, so every phase-two connect that has ever run either aborted
the launcher or now runs inline. Closing it needs `socket(2)` and
`connect(2)` -- or `fcntl(2)` -- on `UNSAFE.md` §9's twelve, or a
connection opened before the unshare and held across the spawn, which §H
forbids for the reason §H gives: the channel that completes
registrations must be absent before stage 2 exists, not merely
close-on-exec. A liveness residual does not buy a weakening of that.
Phase two after the proof write is the one that is genuinely a race, and
one that passes every test on an unloaded machine. The test asserts the
positions of `bus::register`, `sys::unshare_namespaces`,
`close_inherited_descriptors`, `command.spawn` and
`proof_writer.write_all` within `launch_application`, over a copy with
comments stripped, and that the refused-completion branch kills, reaps
and returns.

**The application's supervision edge does not change, and its reason does.**
`[firefox]` is `after=busd,wayland` and `requires=wayland`; it is a unit
that genuinely needs a WORKING broker rather than merely a bound socket,
and `requires=busd` is still wrong for the reason recorded in the recipe:
td-svc cannot distinguish a `restart=always` daemon inside its backoff
from a permanently failed one, so one busd crash in the boot window would
permanently kill the application tier of a machine whose broker recovers
a second later. Firefox's own `restart=on-failure` is what recovers, and
it now covers the larger failure it always nominally covered. The gain is
that the boot gate became an end-to-end test of this protocol: the image's
one application cannot reach the screen without having registered.

**Routing is directed or matched broadcast.** A message naming a
`DESTINATION` that is a unique name on this bus is delivered to it; one
naming a name nobody owns is refused with `NameHasNoOwner`; one with no
`DESTINATION` splits by TYPE. A signal without one is offered once to each
permitted connection whose bounded match-rule set selects it; a method CALL
without one gets the opposite treatment. A draft of this section had both
dropped, which is exactly the failure the paragraph above argues against:
the caller is waiting on a serial that no route can answer, so it is told
`NotSupported` rather than left to time out.

**`SENDER` is rebuilt, not relayed, and the body is copied.** The broker
re-encodes the header with the sending connection's unique name in
`SENDER` — a client-supplied one still disconnects, per the rule above —
and copies the body byte for byte rather than re-marshalling it. A broker
has no business re-encoding a payload it does not read: re-marshalling
would round-trip correctly for everything this codec writes and would
silently change any encoding the specification permits but this writer
does not choose, and it would cost the whole body twice. The sender's
`serial` is preserved, because it is what the sender will match a reply
against.

**A message carrying descriptors is delivered only with them.** The
broker forwards the ordered descriptor array together with the restamped
bytes and preserves its `UNIX_FDS` header. Both sender and recipient must
have negotiated descriptor passing. If the recipient did not, a directed
method call gets `NotSupported` and a signal is omitted for that recipient;
the broker never delivers a body whose `h` values index a stripped array.
The pipelined-count regression and its frame-bounded receive fix are recorded
in the syscall subsection above.

**One writer per socket.** Each connection has an outgoing queue and a
thread that drains it, which is what makes the byte ceilings above a
queue rather than a blocking write: a sender appends and moves on, and a
peer that will not read fills its own queue instead of stalling whoever
wrote to it. The handshake's `OK` line goes through that same queue.
Writing it from the reading thread and routed messages from the writer
would be two writers on one socket, kept apart only by the order things
happen to occur in — a bug that would appear the first time a peer was
busy and never before.

The ceilings themselves are landed as this section specifies: a
per-connection byte ceiling of one whole maximum message, a bus-wide
ceiling of four of those, and a message COUNT kept as the secondary
guard against many tiny frames. Reaching the per-connection ceiling
tells the SENDER `LimitsExceeded`; reaching the bus ceiling disconnects
the largest consumer and logs it as the distinct broker-level
diagnostic.

**Reaching the per-connection ceiling does NOT disconnect the recipient,
and this section is amended to say so.** The rule as written above
attributed the fault to the recipient, and the sender chooses when it
fires: the ceiling is one whole maximum message, so two maximum messages
back to back exceed it BY CONSTRUCTION — the first is still in the
writer's hands when the second arrives, however promptly the recipient
reads. Under the old rule any peer could evict any other with two
frames, and `ListNames` hands every unique name to every caller, so one
application could walk the bus and evict every other application at no
cost to itself. That is a worse denial of service than the one the rule
existed to prevent, and it is the same argument the bus ceiling is
written from — *a ceiling an attacker aims at everyone else is not a
bound* — applied to the case that is aimed at someone else by
definition. The recipient's memory is still bounded by its own ceiling,
and a peer that genuinely never reads is removed when it becomes the
BUS's largest consumer, which is the right test because it compares
peers rather than trusting whoever wrote last.

Four things about those ceilings were wrong in drafts, and the first
three are the same mistake in different places: **a bound on a queue is
not a bound on memory.**

First, the empty-queue exception applies to the per-connection ceiling
ONLY. Applied to the bus ceiling too it stops being an exception and
becomes a multiplier — every queue is empty at some moment — and eight
connections took 134 MiB against a 67 MiB bound.

Second, **the charge lasts until the bytes are ON THE WIRE AND FREED,
not until the frame leaves the deque, and not until the socket is shut
down.** A draft uncharged a frame when the writer took
it, so a writer blocked in `sendmsg` against a peer that had stopped
reading held a whole maximum message that no counter knew about — and the
queue it came from now looked empty, so the exception admitted another.
That is the same multiplier rebuilt one frame lower down, and no test
could see it, because the tests that measured the ceilings never started
a writer. What a connection is holding, what the remedy weighs when it
picks the largest consumer, and the message COUNT backstop all count the
in-flight frame. A second draft then had `close` reclaim those bytes
itself, which is earlier still: `close` releases the SOCKET, and the
blocked `sendmsg` has to return before the allocation is freed. Budget
released in that window is real budget against memory that is still
live, so only the writer gives it back — and the bus's remedy waits,
briefly and boundedly, for the writer of the connection it just closed,
because otherwise it reports success having freed nothing yet.

Third, **the remedy runs wherever the condition is seen, and it names a
real consumer.** A draft ran it
only on the routing path and turned a bus overflow into a failure of
whoever was calling — so four peers that stop reading fill the budget and
the next INNOCENT peer to call a bus method, or the next connection to
reach its `Hello` reply or even its `OK` line, is the one disconnected
while the four sit there. A ceiling that an attacker aims at everyone
else is not a bound. Every append now applies the remedy and retries
once, and the frame is handed back rather than cloned, because cloning a
16 MiB message to retry it doubles the memory at the moment there is
least of it. The largest consumer is also re-read before it is acted on:
sampling each queue under its own lock cannot be one consistent snapshot
without holding every queue lock at once, which is a far worse
lock-ordering problem than the unfairness it would fix — but the one
outcome worth ruling out is disconnecting a peer that is holding
nothing, and a re-read rules it out. The victim is chosen under the
directory lock and dealt with without it, so the bounded wait above does
not stall every other route on the bus.

What the ceilings do NOT bound is the relay's transient cost: `restamp`
copies the body and `encode` allocates the whole outgoing frame, so a
16 MiB relay transiently costs about twice that in the sending
connection's own thread before any of it is charged. `encode` also
re-validates the body it was handed with a full walk, which is redundant
for one just decoded against the same signature and byte order. Both are
recorded rather than fixed: skipping the second walk needs a
trusted-body path through the codec, which is a footgun to add in a
review cycle.

**What a connection costs is two descriptors and two threads**, not one
of each: the writer needs its own handle on the socket, and the reader
blocks in `recvmsg` while the writer blocks in `sendmsg`. The
connection-ceiling arithmetic elsewhere in this section still describes
one apiece.

**The pending-reply table is landed.** The integrity half it was asked
for is closed. The availability half is closed for the case that motivated
it — a callee that DISCONNECTS — and open for the case of a callee that
stays connected and never answers; the residual paragraph below says so.

The availability half: a caller whose callee disconnects mid-call used to
wait for ever, because nothing noticed that the connection a call was
routed to had gone. A departing connection now leaves the directory and
sweeps its outstanding calls as ONE act under the one lock, and every
caller waiting on it is sent `org.freedesktop.DBus.Error.NoReply`
carrying the serial it was waiting on. That is best effort, because it
happens in `Drop` and there is nowhere left to report a failure to; a
caller that cannot be reached is one that was already leaving.

The integrity half, which is the more serious one. With nothing tracking
which call is outstanding to whom, any peer could send a `METHOD_RETURN`
or an `ERROR` carrying an arbitrary `REPLY_SERIAL` to any other peer —
and libdbus and GDBus both match a pending call by serial without
checking who the reply came from, so peer B could answer a call A made to
C and A's client library would hand the answer to A's caller. The
broker's stamped `SENDER` made that detectable and nothing detected it.
A reply is now carried only when the table says this connection is the
one that call was routed to. A serial is answered ONCE, since a second
reply bearing it is as forged as a first from the wrong peer.

A forged reply is DROPPED, not refused: there is no reply to a reply, so
there is nothing to carry an error on, and the sending connection stays
open because a forged message is a bad message rather than a bad peer.

A caller may not have two calls outstanding on one serial. The
specification asks for that anyway — a serial is unique among a
connection's undelivered messages — and the table needs it, because with a
duplicate allowed `(caller, serial)` stops naming ONE call: two answers
carry the same `reply_serial` to a client that cannot tell them apart, and
un-recording an undelivered call could remove the wrong entry and leave a
live one untracked. A caller that reuses an outstanding serial gets
`InvalidArgs`.

The bound is §D's `128 pending replies`, charged to the CALLER and
REFUSED rather than trimmed. Charged to the caller because a callee
cannot decline to be called, so charging the callee would let one peer
exhaust another's share by calling it. Refused rather than trimmed
because dropping an old entry to make room would un-track a call that is
still outstanding, sending its caller back to waiting for ever — the
exact failure the table exists to remove, reintroduced by the mechanism
meant to bound it. A caller at its bound gets `LimitsExceeded`.

**Well-known names are landed**, with the specification's three flags and
its four answers, the reservation, and a bound on both how many names one
connection may hold and how many connections may want one name.

`RequestName` answers `PRIMARY_OWNER`, `IN_QUEUE`, `EXISTS` or
`ALREADY_OWNER`. `ALLOW_REPLACEMENT` and `REPLACE_EXISTING` have to agree
before a name changes hands, and a displaced holder goes back to the FRONT
of the queue unless it asked not to be queued — so a name handed over and
handed back returns to whoever had it rather than to whoever asked longest
ago, and a holder that said it would not wait does not start waiting because
somebody took its name. A caller that cannot be given a place — because it
declined one, or because there is no room left — is told `EXISTS`, which is
the truthful answer in both cases: the name is taken and this caller does not
have it. Inventing a fifth code would tell a client library something it has
no branch for.

A REPLACEMENT is not refused for want of room, because a queue full of
bystanders must not be able to freeze a handover two peers have agreed on. It
does not grow the queue either: the displaced holder keeps its place only if
there is a place to keep, and is otherwise dropped from the queue while still
being told it lost the name. The bound holds; what gives way is the courtesy
of being re-queued.

Both bounds are charged on every path that ADDS this connection to a name,
including taking it from its holder. A draft charged them only on the
queueing path, so a peer at its limit could go on collecting names by
displacing consenting owners — reviewers demonstrated 52 names against a
limit of 32, and a queue of 24 against a limit of 16.

`ReleaseName` answers `RELEASED`, `NON_EXISTENT` or `NOT_OWNER`. Leaving a
QUEUE is a release and answers `RELEASED`: the specification's distinction is
between "not yours" and "nobody's", not between owning and waiting.

A well-known name ROUTES, which is the whole use of holding one, and every
lookup resolves through it: `GetNameOwner` answers the HOLDER's unique name,
`NameHasOwner` and `ListNames` account for held names, and
`GetConnectionUnixUser`/`GetConnectionUnixProcessID`/`GetConnectionCredentials`
answer about whoever is behind the name. The destination a caller wrote is
not rewritten on the way — a name is how the caller addressed it and the
`SENDER` is the broker's word about who answered.

This is also what makes the previous landing's forward guard observable at
last. A call is recorded against the connection the broker RESOLVED rather
than the name the caller wrote, so a reply from the holder still claims its
record and a holder's departure still sweeps the calls made to its name.
Until a name could be held, no test could tell the two apart.

`NameAcquired` and `NameLost` are DIRECTED signals, each to the one
connection it is about, so they need no subscription and land with the
machinery this broker already has. They are best effort, and the cost of
that is worth stating: they are state-machine signals rather than news, so a
peer that misses `NameLost` goes on believing it holds a name that now routes
elsewhere. Nothing better is available — the sweep runs from `Drop`, where
there is nowhere to report to, and disconnecting a recipient for being
behind is what the budget remedy above exists to avoid, since it did not
choose when this fired. A failure is therefore LOGGED as a broker-level
condition: reaching it means a peer's view of the bus and the bus's view of
it have parted. `NameOwnerChanged` is the subscribed broadcast form of the
same news. It is landed and filtered per recipient by the subject name,
which is the subscription-shaped version of the `see` question.

**A grant of a NAME is a grant of everything its holder serves**, and that
is worth stating because it is the shape of every destination-based bus
policy including `dbus-daemon`'s. The filter asks whether the caller may
address the name it wrote; the broker then routes to whoever holds it, and
the recipient dispatches on object path and interface without consulting the
destination. So a sandbox permitted to address `org.freedesktop.portal.*`
can reach ANY interface the portal's connection serves, not only the portal
ones §D enumerates. Three things bound it today. The holder of a portal name
will be the connection a supervisor registers as the portal, which is a
td-owned program rather than an arbitrary peer. Nobody can hold a portal
name without that capability. And a holder's UNIQUE name is an alias only
while it holds a well-known name the sandbox may address; losing the name
atomically loses that alias. Narrowing the grant to an interface set is a
real option and a separate decision: it has to keep `Peer.Ping` and
`Introspectable.Introspect` working, which every toolkit calls, so it
belongs with the portal landing rather than with the machinery that makes
names holdable.

**Seeing a name includes learning who holds it.** `GetNameOwner` answers
with the holder's unique name to any caller that may `see` the name asked
about. The same current-holder alias is visible and addressable when the
caller may see and talk to at least one well-known name that connection
currently holds. That is deliberate: a client must resolve a name to match
the `SENDER` of replies and signals, and portal Request and Session traffic
may be directed to the unique sender it learned. The authorization, ownership
check and route share the directory lock, so a connection that loses the
well-known name loses the alias before another message can route through it.

**The alias does not carry credentials.**
`GetConnectionUnixUser`, `GetConnectionUnixProcessID` and
`GetConnectionCredentials` do not follow a visible well-known name to its
holder and do not admit the holder's unique alias. A peer may ask about its
own unique name, and a holder asking about its own well-known name is answered
about itself; another application or the portal remains absent to those
queries. The host pid this design's identity story rests on therefore stays
withheld even though the routing identity is usable.

**A sandboxed application owns the names its permission file grants it, and
nobody at all may own a reserved one.** §D's default sandboxed policy owns no
name; the widening is the `[Session Bus Policy]` `own` entries, and those now
reach the broker. `td.Jail1`'s `Register` carries them as a fourth argument —
`Register(s instance, s app_id, as services, as owned) -> s token` — beside
the predeclared service list they are deliberately NOT merged with: `services`
names what an instance may activate on its own listener and `owned` names what
it may take on the session bus, and a registration that confused the two would
grant ownership of names an application only meant to answer for. They are
graded on arrival as well-known names or §B.2 suffix grants, bounded at 32,
and recorded on the instance.

The grant travels with the IDENTITY rather than being looked up when a name is
asked for. Identity is resolved once at accept and never recomputed, and the
instance record behind it is swept as soon as its process ends — so a second
lookup at `RequestName` time could find the instance gone and silently drop a
grant the connection still holds, or find a different instance that registered
the same name in between. One walk answers about one instance and the grant is
part of that answer.

They are exact names or the one suffix form §B.2's key rule admits. A grant
of `org.mozilla.firefox` is not a grant of `org.mozilla.firefox.Anything`; a
grant of `org.mozilla.firefox.*` is, and is not a grant of the bare base. One
shared predicate, `app_policy::grant_covers`, decides both owning and
addressing, and `app_policy::owned_grant` grades a suffix grant wherever one
is recorded: the deployment table, `Register`'s owned list and the engine's
permission parser. `may_own` still refuses a reserved name before it consults
any grant. The form exists for names an application derives at run time.
Firefox's remote-control name appends an encoding of its profile, and the
portal's `OpenURI` (§E) hands links to the instance that holds it, so the
Firefox package grants `org.mozilla.firefox.*`; td-web's link intake
takes `org.td.web.p<pid>`, else a name made from its unique name, for the
same portal, so the `web` package grants `org.td.web.*` (td-web/DESIGN.md
§7). MPRIS's
`org.mpris.MediaPlayer2.firefox.instance<N>` is expressible the same way but
is not granted: media keys and player integration remain unbuilt.

A suffix grant reaches a namespace, and that reach is stated rather than
implied. Because `own` implies `talk`, the jailed holder may address every
name under its base, including one an unconfined same-uid process holds,
and an unconfined process may itself take a name under that base, as it may
take any unreserved name. Neither is an escape from the jail, but it means a
name under a suffix grant is not evidence of who holds it: a consumer such as
the portal's `OpenURI` must resolve the holder and require the broker to place
it in the granted application before calling it. The reach runs the other
way too: an unconfined same-uid process may call the holder, so td-web's
intake takes a link only from the present owner of the portal's reserved
name.

**An `own` entry carries the `see` and `talk` it implies.** `BusAccess` is an
ORDERED capability — `own` allows `talk` allows `see` — so a file that grants
a name has already granted the right to look that name up and to address
whoever holds it. A first version of this landing read `own` as ownership
alone, and the result was a broker that sent a peer `NameAcquired` for a name
and then answered `NameHasNoOwner` when that same peer asked about it, with
`ListNames` omitting it: the broker contradicting a fact it had just stated,
which is the failure the per-caller filter's own rules exist to avoid. The
grant does not depend on currently HOLDING the name, because it is the
permission file that confers it and a caller queued behind a holder has to be
able to reach it.

Standalone `see` and `talk` entries — for names the file does not also grant
`own` — parse and are refused by `td-jail` with a named reason. Widening what
a sandbox may address BEYOND its own names is a decision about the imported
services §B.3.2 lists rather than a mechanism this file is waiting on, and
admitting those entries before that decision would let a permission file claim
a grant nothing applies.

The count of `own` entries is charged where the file is graded, not only at
the wire. A permission file may carry 128 session-bus rows and a broker
records at most 32 names per instance; without a rule at the grader, a
33-entry file launched and failed with the broker's wire reader saying a list
"cannot be read", which names neither the file nor the ceiling.

The reservation covers `org.freedesktop.DBus`, `org.freedesktop.portal.*`,
`org.freedesktop.impl.portal.*` AND the two bare namespace roots
`org.freedesktop.portal` and `org.freedesktop.impl.portal`. The roots are
legal well-known names — a comment in the broker once claimed otherwise, and
that false premise was the whole argument for leaving them takeable — and the
permission parser has always refused an application that asks to own one, so
a broker that allowed them made the two graders state different rules with
the broker the weaker. Nothing is reachable through a bare root, since D-Bus
has no hierarchical routing; what was reachable was a namespace root held by
an arbitrary peer.

It holds against EVERYONE, including the
unconfined callers this design otherwise leaves unrestricted and including a
permission file that names one — which is the point, since an unsandboxed
same-uid process claiming `org.freedesktop.portal.Desktop` after a restart is
precisely the caller the reservation exists to refuse. It is refused twice
independently: once where a registration would record it, so a file that
claims it fails at launch rather than at first use, and once where the name
would be taken, which is the refusal that holds if the first is ever bypassed.
The crossing is explicit and narrow. A root, unconfined supervisor calls
`td.Portal1.Prepare(as names) -> s token` at `/td/Portal1`; the list is
bounded to the same 32-name ownership ceiling and contains distinct exact
members of the public or implementation portal namespaces. The broker proves
the supervisor from its socket and retains that process's pidfd with the
token. The intended portal child then calls
`td.Portal1.Activate(s token) -> ()` from its own connection. That connection
is pidfd-bracketed, and activation succeeds only while the retained
supervisor is still the same live process and the caller is its direct child.
No peer-supplied pid selects the portal process.

Successful activation atomically replaces the active process-and-name grant
and removes every owned or queued reserved-name claim the replacement no
longer authorizes. A hung predecessor therefore cannot keep the service, and
a queued predecessor cannot be promoted later. Only an unconfined connection
proved to be the activated `{pid, starttime}` may claim an exact granted name
through `RequestName`; that capability check and ownership change are one
directory operation. Pid reuse and an ordinary same-uid peer inherit neither
the capability nor a queued claim. The bare namespace roots never cross the
reservation. The landed root `td-portal supervise` process calls `Prepare`,
retains that connection, and starts the direct uid-991 child which calls
`Activate` before `RequestName`. The exact Settings name is therefore the
first system-image consumer of this broker substrate; later portal interfaces
reuse it.

**A callee that never answers is still not bounded in TIME.** An entry
leaves the table when the call is answered, when the call could not be
sent, when the callee departs, or when the caller does. Nothing expires
it. A callee that stays connected and simply never replies therefore
leaves its caller waiting for ever — the failure this table was built to
remove, in the one shape the table does not see — and holds the caller's
128 places for the life of the connection, after which that caller can
call nobody. `dbus-daemon` has `reply_timeout` for exactly this. A clock
is a larger change than this landing: it needs a timer source the broker
does not have, a decision about whose clock, and an answer for a callee
that is slow rather than silent. It is recorded here rather than implied
by the paragraph above, which used to claim both halves were closed.

**An entry lives exactly as long as the call does**, and getting that
wrong reintroduces the failures the table exists to remove — reviewers
found two ways in and both are closed.

Resolving the destination and recording the call are ONE act under the
lock a departure also takes. Two acts leave a window: between a lookup
that found the callee and a record written after it, the callee can go,
its sweep runs over a table that does not mention this call yet, the
record lands behind the sweep, and the caller waits for ever on a
connection that has gone — with the entry holding its share of the bound
until the caller itself departs.

The record is written BEFORE the message is queued, because the callee's
reader is a different thread and may answer the moment the frame lands in
its outbox; so every path that fails AFTER the record has to undo it. A
relay can fail because the message cannot be re-encoded, because the
recipient is behind, because the bus is at its ceiling, or because the
recipient has gone. Each of those un-records the call. Left in place the
entry would be a call nobody will ever answer, and since a relay can fail
for reasons a THIRD peer caused, one peer could otherwise spend another's
whole allowance and leave it unable to call anyone.

The callee is recorded as the unique name the broker RESOLVED, never as
the name the caller wrote. Today the two are the same string, because
only a unique name routed; since `RequestName` landed they are not, and
recording the written name would test a reply from the owner against a
name the owner does not answer to — every genuine reply dropped, and
every one of those calls invisible to the departure sweep, which looks
for the departing peer's unique name. This was written as a forward guard
with no test, because nothing could observe it while only unique names
routed. It has one now, both halves: a call by name is answered by its
holder, and a caller waiting on a name is told when its holder departs.

**What may be SENT, beside who may be addressed.** The `see`/`talk`
filter decides who a peer may address; message type decides what it may
send them. A confined peer may CALL the portal, per §D's default. It may
not originate a directed SIGNAL: §D grants a sandbox the right to call
portal members and to RECEIVE the portal's replies and directed signals,
and a signal aimed at the portal is the reverse channel, which nothing
asked for and no toolkit uses. A directed signal from a confined peer is
dropped in silence, the same answer a broadcast gets. A reply is neither
— it is governed by the table above rather than by either rule.

Together these are what make the talk set safe to widen when
`RequestName` lands: the widening then admits calls to a name's owner
rather than arbitrary traffic aimed at it.

**A message can be legal to send and impossible to relay.** The broker
inserts a `SENDER`, and the cap on an incoming header-field array is the
same number as the cap on an outgoing one — object paths have no length
bound of their own — so a message whose fields sit within a couple of
dozen bytes of the ceiling cannot be re-encoded for delivery. It is
refused with `LimitsExceeded` and the sender stays connected; a draft
propagated it as a broker fault, which tore the sender down with no
reply at all for a message this broker had itself accepted. Giving the
incoming array explicit headroom for the field the broker will add would
close it properly, and is a change to what td-busd accepts rather than
to how it relays.

**A pid the kernel cannot report is not a name that has no owner.**
`SO_PEERCRED` answers 0 for a pid that does not exist in the reader's
namespace. That is what a jailed peer reading the BROKER's credentials
sees; the broker, in the init namespace, is told every peer's number, so
on its side the case is defended rather than expected.
`GetConnectionUnixProcessID` answers `UnixProcessIdUnknown` for it and
`GetConnectionCredentials` returns the entries it can fill — `UnixUserID`
without `ProcessID` — because an absent entry says "not known" where a
zero says "pid zero". Two drafts got this wrong in opposite directions:
the first reported `ProcessID: 0`, the second refused the whole call and
discarded a uid the kernel had reported.

**Foreign interop is checked against three independent implementations**,
because a broker that only talks to its own tests is a codec with extra
steps: sd-bus (`busctl list`, `status`, `call`), libdbus 1.12.16
(`dbus-send --print-reply`), and GDBus 2.86.0 (`gdbus call`) each
complete the handshake, say `Hello` and use the bus's own interface. The
one that exercises ROUTING is a `busctl` call to a parked `gdbus`
connection: sd-bus to GDBus, through td-busd, both `Peer.Ping` and an
`Introspect` that returns a real body — a full round trip in which the
broker is the only td code involved.

### What is landed of the bus on the image

**The broker is a boot job, and the boot proves it.** `[busd]` runs
`/bin/td-busd run-session` through `td-login
exec-service-as tdb1000`, and its `ready=` is a real `td-busd probe`: a
client that connects, completes `AUTH EXTERNAL` under the uid the kernel
reports for it, and reads back a well-formed `OK <guid>`. A broker that
bound the path and cannot serve it therefore never reaches ready, and
td-svc marks the unit failed rather than reporting it up.

It does not restart it, and the difference is worth knowing before
relying on `restart=always`: a readiness probe that never succeeds
changes the unit's PHASE and leaves the process running, while
`restart=` is evaluated when a process EXITS. So `restart=always` covers
a broker that dies, which is the common case, and not one that is up and
not serving. Nothing re-probes a unit once it has failed that way.

It `requires=seat,td-firstboot`: seat setup and durable identity
enrollment must both succeed. Firstboot prepares the protected broker
runtime before its marker; a missing runtime is a broker startup
refusal. The service stays in its root-owned system cgroup. Its
readiness probe runs as the human, so it tests cross-UID access to the
actual listener.

`/etc/bootsuccess` then probes the RUNNING broker in its health farm and
prints `TD-BUSD-RUN-OK`, which the image oracle requires. What that adds
over `ready=` is a failed BOOT, not a diagnostic: td-svc already logs
`readiness probe did not succeed in time` to the console, and the
broker — which declares no `log=` and so inherits td-svc's stdio — already
puts its own `cannot listen on …` there. Both land inside the tail the
oracle prints. What was missing is that a bus which never came up left
the boot GREEN, and a deployment marked successful is the thing that is
hard to walk back.

So the bus now stands beside uutils, ripgrep+fd, sshd, td-util, td-txt,
td-init and td-login in that farm — but its leg REPORTS and does not
VOTE. It prints the marker when the probe answers and never sets
`healthy=0` when it does not, and the difference is the whole argument of
this paragraph.

The first landing gave it the vote, on the `sshd` precedent: both are
shipped system services whose absence means the deployment is not what it
claims to be, and rolling back to a deployment that HAS them is the
fail-safe direction. Landing the jail's side of the bus on top of that
showed why this leg is not sshd's. `healthy` gates `td-boot success`,
which is what clears the attempt budget, so a leg with a vote is a lever
that rolls the machine back to `previous` — and unlike sshd's, an
application can pull this one. The broker admits 64 connections and 16
per peer PID, a jail is a PID namespace with no pids cap, and the farm's
probe is one more client asking for a slot. Sixteen connections from each
of four forks inside a single jailed application fill the table; the
broker then accepts the probe's connection and closes it, the leg fails,
and with a vote it would spend the attempt budget and roll the system
back. An unprivileged confined process reaching the deployment's rollback
decision is a worse outcome than a bus that is down.

What is kept is the half with no such lever. The image oracle still
REQUIRES `TD-BUSD-RUN-OK` on the console, so a build whose bus does not
come up fails at the gate — where there is no attacker, and where the
failure is a broken image rather than a running machine someone else can
push over. What brings the vote back is a per-INSTANCE admission key, not
the per-caller policy filter: filling the table is an admission problem,
and a filter on what a peer may SEND does not stop one opening
sixty-four sockets and saying nothing. Until then the marker is evidence
and not a verdict.

That the disclosure half of this landing is not live yet and the
starvation half is, is not an inconsistency — it is the reason the two
halves are treated differently. Filling the connection table takes
`connect(2)` sixty-four times and nothing else: no D-Bus library, no
message, not even a handshake, so any jailed process can do it the day
this lands. Every disclosure above needs a second peer, which does not
exist yet.

The residual is named rather than left implied: a broker that passes in
QEMU and fails only on a particular machine now leaves that deployment
marked SUCCESSFUL. Nothing recovers it either, because the failure mode
is a readiness probe that never succeeds, which sets the phase and leaves
the process running where `restart=` cannot see it. Applications on such
a machine do not start either, since `plan_launch` resolves the bus
socket before it unshares — but they retry rather than being skipped, so
a broker that comes back brings them with it. The console carries both
td-svc's `readiness probe did not succeed in time` and the broker's own
`cannot listen on …`. That is a diagnosable machine
and not a self-healing one, which is the trade accepted here: nothing on
the image needs the bus yet, and the alternative was leaving an
application able to roll the system back. Two things would change it — a
per-instance admission key restoring the vote safely, and a td-svc that
treats a never-ready daemon as a restartable failure. The second is a
td-svc change and belongs to `td-svc/DESIGN.md`, not here.

The marker itself keeps a bounded retry that does not depend on the vote.
`healthy=0` was what kept `/etc/bootsuccess`'s loop sweeping, so removing
it from this leg would have left the marker one attempt and reddened the
image on a broker `restart=always` happened to be restarting. The leg
counts its failures instead, and the loop's success gate waits for the
marker while that count is under `BUS_MARKER_GRACE_SWEEPS` — a delay of a
fixed few seconds, never a withheld `td-boot success`, which is exactly
the difference between a retry and a veto.

The probe is also the eighth unprivileged block in that farm and the
only one with a bounded wait of its own, which is why the guest's
per-iteration budget and the host's boot ceiling both moved with it.

**What the marker does NOT say.** It is the handshake and nothing more,
because `probe` is the handshake and nothing more. Read a green marker as
*the bus is reachable*, not as *the bus works*.

Since the jail registers, the image is no longer silent on the bus: each
launch says `Hello` twice, owns two unique names in turn, and has the
broker's replies routed to it. What that exercises is the handshake,
`Hello`, and the two `td.Jail1` calls. It does NOT exercise a message
routed between two peers, a signal, a match rule, a well-known name, or a
descriptor. Firefox receives the bus address and permission to own its name,
but the first-window oracle does not require it to open a bus connection.
Therefore a boot still does not prove lineage association, `td.AppId`, or
browser message routing. Those remain held up host-side and against sd-bus,
libdbus and GDBus, and the portal is what will hold them up here.

It also checks a PATH and not a pid. The probe has no association with
the unit's process or generation, so what it establishes is that
something at `/run/td-bus/1000/bus` completed the handshake as the login
user — not that the process td-svc supervises is the one that answered.
Only root and the broker UID can replace that path. The probe remains
endpoint evidence, without a supervised-generation assertion.

**It shipped before anything consumed it, and now the jail does.** The
argument for booting a broker with no clients was that the parts most
likely to be wrong are exactly the parts only a boot can exercise — which
user the unit runs as, which directory exists at the moment it binds, and
whether the socket the unit names is the socket a client finds — and that
landing those before the portal rests on them is cheaper than diagnosing
them underneath it. That argument is now spent in the way it was meant to
be: the jail is the first consumer, and it found the socket the unit
named.

### What is landed of the bus inside the jail

**The socket is bound in, always.** §C's mount plan, step 12, has said
`bus <- bind, ALWAYS (the broker is the policy, not the mount)` since it
was written; the jail now does it. `/run/td-bus/1000/bus` is bound
read-only at the jail's own `/run/user/1000/bus` exactly the way
`wayland-0` is: a socket inode made by binding a listener and dropping
it, a private bind over that inode, then a `require_bind_source` at
preparation time and a `require_mount` the confined process checks
against its own `/proc/self/mountinfo` after `pivot_root`. The runtime
directory's name roster becomes exactly `td-app`, `bus` and `wayland-0`,
plus `td-fetch` under `sockets=fetch` (§W.8), so any other entry there is a
refusal rather than a surprise.

Read-only costs the app nothing, and it is worth writing down exactly
what it buys, because a draft of this paragraph named the wrong thing.
`connect(2)` is unaffected: read-only here is a vfsmount flag enforced
by `mnt_want_write()` on the write paths, not by `inode_permission`, and
`SCM_RIGHTS` is socket-layer and sees no mount flags at all. It does NOT
stop the app replacing the socket — unlink is governed by the parent
directory, which is the jail's own writable tmpfs; what refuses it is
that the path is a mountpoint (`EBUSY`) and the app has no
`CAP_SYS_ADMIN` to unmount it. What `MS_RDONLY` actually buys is `chmod`
and `chown`, which do take a write reference. The broker owns that inode
at UID 992, outside the application's mapping. Applications cannot
change its mode or owner; the read-only bind remains defence in depth.

**`DBUS_SESSION_BUS_ADDRESS` was already compiled and never checked.**
The engine has put `unix:path=/run/user/1000/bus` into every application
spec since the tier existed, and td-jail's environment contract — which
already held `HOME`, `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR` to exact
values — did not mention it. A spec could therefore name a bus the jail
does not mount, and nothing would say so until an application failed to
reach one. It is now the fourth entry in that contract and it is checked
by VALUE, not by presence: an address that is well formed and points
somewhere else is refused, because the address is not advice about where
a bus might be. It is the name of the one socket this jail binds.

Both halves are now held to one value by something that can notice them
drifting apart. The engine REFUSES a manifest that sets any variable the
jail pins, so a package cannot compile a spec whose only symptom is a
launch failure reported by the sandbox at the far end from the manifest
that caused it. And the td-jail recipe runs `validate_environment_list` —
the contract a real launch runs — over the text the engine compiles, with
a negative case that moves the bus one path over. A draft searched the
emitted text for a literal built from an ENGINE constant, which pins the
engine against itself and would say nothing if td-jail started expecting
a different path.

**There is no `sockets=` permission for the bus**, and step 12 gives the
reason in five words: the broker is the policy. A per-app switch would be
a second place to say no, in the component with no policy language, about
a question belonging to the component that will have one. What an app may
DO on the bus is the broker's business; that it HAS one is not a question
the mount namespace should answer differently per app.

**The broker draws that boundary now; the remaining work is substrate
exposure and service integration.** A draft of this section wrote that a per-app switch would
duplicate "a boundary td-busd already draws per connection", and when it
was written that was false: no well-known names, no match rules, no
per-caller filter, every peer able to list every unique name, read any
peer's uid and pid out of `GetConnectionCredentials`, and send a directed
call to any of them, with no call/reply pairing to stop a forged
`METHOD_RETURN`. Rungs 15a–15c and the match-rule landing closed those
broker-policy gaps. A confined peer now resolves to a jail identity taken from
`SO_PEERPIDFD` at accept; it sees and addresses the portal, its own name, the
names its permission file grants, and the current unique-name holders of
those well-known names. It may be told credentials only for the broker and
itself; well-known names and a bounded owner queue exist;
and a reply is delivered only against a call the broker actually routed;
matched broadcasts are delivered once and filtered by the same visibility
policy. Admission now resolves that identity before taking a place and keys
the share on the registered instance, so one application's children do not
each receive another quarter of the table.

That last surface is closed too. Descriptors cross between negotiated peers,
and each queued attachment is now charged to the admission key HOLDING it
beside the bus's ceiling, in two counts a quarter of the ceiling each: the
sender's FREIGHT count while an attachment is unclaimed or in dispatch, each
recipient's QUEUED count once a frame carrying it is queued there. A
recipient key at its queued share costs the sender a `LimitsExceeded` and
nobody a connection; a sender key at its freight share is refused, since
nothing but its own sending fills that count. Only the bus's ceiling, which
one key's two counts cannot reach, relieves the connection holding the most
queued attachments — bounded by the shares and reachable only with several
keys holding at once. The read-only bind never reached this because
`SCM_RIGHTS` is socket-layer; the charge does. The pid disclosure that used
to stand beside it is closed the same way: `SO_PEERCRED` gives the broker a
pid in the INIT namespace, and a jailed or unproved caller is now told none,
its own included, by either credentials method (rung 32).

Every one of those was a problem between PEERS, and each now has a test that
drives it through the broker. Firefox and `web` are the selected
applications that hold a bus name: web's link intake holds one under
`org.td.web.*` (td-web/DESIGN.md §7). The first-window oracle drives one
peer; `web-link-evidence` drives the portal's call to the second holder
beside Firefox's, a link the human's own unconfined process asked td-web
for (`app=-`), shown in td-web's window and logged as opened for td-web. A
jailed caller's link to td-web, and any message one application's peer
routes to another's without the portal, remain undriven. `mail` and `news`
ship beside them with NO bus policy: they are static td-owned programs
whose one D-Bus client is td-open's and td-secret's portal call, drawing in
td-ui windows of their own and started direct, as Firefox is (§W.8,
"Reworked"). No shipped application holds the
`devices=tty` grant. Step 12 still binds the socket into their jails,
so a compromised one could
connect, and the broker would admit it as a peer that sees and addresses only
the portal and itself — but the two surfaces it could once reach, the shared
descriptor budget and its own init-namespace pid, are the closed gaps above.
What can be machine-checked today is narrower: the system recipe asserts that
exactly Firefox's and web's permission files carry a `[Session Bus Policy]`
entry, web's being `org.td.web.*` alone, and that every shipped application
has an evidence unit; a third bus-holding entry, or another application
without its oracle, breaks the build. The first message routed between two
applications' peers without the portal between them is an oracle still to
write.

Be exact about what that tripwire does NOT cover, because a gate believed
to cover more than it does is worse than no gate. It counts
APPLICATIONS; the exposures are about PEERS.

- **`td-portal` does not trip it.** It now speaks D-Bus and is not a
  `ShippedApplication`. The broker reserves and
  activates its exact names, hides its credentials, authenticates replies,
  and routes directed handles; it is the portal web's oracle drives
  beside Firefox (§E row 4). The service's own
  methods, handle lifecycle and compositor authority are the new surface the
  tripwire cannot grade.
- **One application can already be several peers.** Nothing takes a
  single-instance lock. The compositor entry now activates the supervised
  instance instead of launching, and the image has no `/bin/firefox`
  (§A.0), but a second launch under Firefox's own account can still start
  another jail with the same policy and persistent profile.

The per-caller filter and per-instance admission key are now landed, so the
connection-table condition this paragraph used to defer is discharged, and
the descriptor budget is charged to the same key. The Settings service and
its independent live Settings/Request client now make routed replies and a
directed signal observable; further applications now ship, and web is the
second bus-holding application, reached only through the portal; traffic
routed between two applications' peers without it remains a separate
multi-peer expansion.

---

## E. `td-portal` — the portals

All interfaces on `org.freedesktop.portal.Desktop`, object
`/org/freedesktop/portal/desktop`, with `RequestName(…, DO_NOT_QUEUE)`
and exit unless `PRIMARY_OWNER`. Every interface serves a `version`
property through `Properties.Get`, because toolkits read it before
calling — Properties is part of the first portal landing, not an add-on.

### Settings — landed first slice

The dependency-free static `/bin/td-portal` advertises
`org.freedesktop.portal.Settings` version 1. It serves synchronous `ReadAll`
and the historic double-variant `Read`, plus `Properties.Get`/`GetAll`,
`Introspect`, and `Peer.Ping`; it does not advertise the version-2 `ReadOne`.
`ReadAll` accepts at most 32 exact or trailing-`.*` namespace filters and
returns `a{sa{sv}}` directly. No Request object, signal, mutable setting, host
desktop service, or environment lookup participates.
Properties calls name the concrete portal interface; the empty-interface
shortcut is refused now that both Settings and Background publish a `version`
property and the answer would be ambiguous. `Peer.Ping` remains
path-independent as required by the standard interface.

The values come from the exact regular immutable
`/etc/td-portal-settings`. Its closed, 4-KiB-bounded LF keyfile has two
namespaces and eleven typed values: appearance color scheme, accent and
contrast, and the GNOME-compatible theme, icon, cursor, cursor-size, font,
document-font, monospace-font, and text-scaling-factor keys. Missing,
duplicate, unknown, mistyped, out-of-range, non-UTF-8, or CR-containing input
stops the service rather than inventing a desktop preference.

`text-scaling-factor` is not decoration. GDK's portal-mode Xft path derives
its DPI from that key alone: the Xft DPI value that path publishes is
`96 * text-scaling-factor * 1024` (Xft carries dots per inch in 1/1024
units, so 98304 at 1.0), the screen resolution it sets from that is
`96 * text-scaling-factor` (96 at 1.0), and when the portal never sends the
key the computed value is zero, the resolution is never set, and it stays
at GDK's default of -1 rather than 96 (`gdk/wayland/gdkscreen-wayland.c`,
`update_xft_settings`).
Firefox reads that raw resolution as its system-font scale factor, so an
application launched with `GTK_USE_PORTAL=1` against a portal without the key
sizes every chrome font at or below zero: no tab titles, no URL bar text,
while page content, which never consults it, renders normally. The default
is `1.0`, served as a plain D-Bus `d`, and the bounds are the GNOME schema's
own 0.5 to 3.0.

The service compiles td-busd's canonical bounded message, name, and wire
modules directly rather than growing a second D-Bus codec, and its
`bus_client` module for the bounded connect and the `AUTH EXTERNAL` line,
which td-open, td-secret and td-busd's own probe share. One decoded frame
is capped at 256 KiB. A larger broker-valid frame retains at most its bounded
header, drains its body without allocating, and keeps the service available. A
reply-expected method call receives `LimitsExceeded`; a call carrying
`NO_REPLY_EXPECTED` and other message types receive no answer. A frame beyond
the broker's own bound, a truncated frame, or a corrupt broker stream
terminates the service and lets supervision restart it. Setup calls and the
connect attempt share finite 20-second bounds. The service's idle read is
deliberately unbounded because a daemon with no calls is healthy. Calls and
signals arriving during setup are retained in receive order and dispatched
before later service events: public-name acquisition can expose the service
before its setup reply arrives. This queue has a shared 32-frame ceiling,
each within the 256-KiB frame bound; exhaustion stops startup. Setup still
refuses oversized or descriptor-bearing frames. Malformed
calls below the portal cap receive bounded D-Bus errors where their decoded
shape permits it.

The system-image oracle does not trust startup or a selftest. A separate
uid-1000 client completes `Hello`, calls live `Properties.Get(version)` and
synchronous `Settings.ReadAll` through td-busd, and byte-compares both replies
to the compiled file. It then pre-subscribes to its exact caller-derived
Request path, calls the Background interface described below, checks that the
method reply carries that path, and byte-compares the directed `Response`.
Only then does it emit `TD-PORTAL-READY namespaces=2 settings=11 version=1`
and `TD-PORTAL-REQUEST-READY response=2`.

The same client proves five capability-bearing interfaces unavailable:
`ScreenCast`, `RemoteDesktop`, `Camera`, `Secret`, and `Print`. It first
byte-compares the live root introspection reply to the compiled document and
requires all five names to be absent. For each interface it then calls both
`Properties.Get(<interface>, "version")` and `GetAll(<interface>)`; each must
return `org.freedesktop.DBus.Error.UnknownInterface` with the exact single
string `that portal interface is not published`. Finally it calls a real
entry-member name on the interface and requires the dispatcher's exact
`org.freedesktop.DBus.Error.UnknownMethod` single-string refusal. The direct
call deliberately carries no interface-specific arguments: discovery and
live introspection prove that the interface is not published, while this
third check proves that its entry path refuses rather than fabricating a
successful result.

Every reply must come from the same unique portal sender as the preceding
exact Settings reply. A method return, extra error argument, different error
name or text, wrong sender, malformed body, missing reply, or transport
failure stops the probe. Only after these checks and the Background Request
exchange all succeed does it emit the three readiness lines, including
`TD-PORTAL-UNAVAILABLE-READY interfaces=5 error=UnknownInterface`.

QEMU requires all three markers as exact td-svc-prefixed
`portal-evidence:` lines on every validated boot. The evidence unit is not a
dependency of `bootsuccess`, so absence makes application evidence red
without granting mutable user service state authority over deployment
acknowledgement.

### Request — landed core; Session — staged core

A portal method returns a handle and the answer arrives as
`Request.Response(u response, a{sv} results)` on that object. The path is
**caller-derived** so a client can subscribe before calling: sender
`:1.42` plus `handle_token="t7"` gives
`/org/freedesktop/portal/desktop/request/1_42/t7`. The request is
exported *before* the method reply, closing the subscription race. `Close` is
owner-only and completes a Request without a `Response`. Responses are 0
success, 1 cancelled, and 2 other.

This Request core is now landed. One service-wide table admits at most 64
combined handles and at most 16 per caller; tokens are 1–64 ASCII
alphanumeric/underscore bytes, td-busd's exact `:1.N` sender shape maps
injectively, active paths cannot collide, and a filtered `NameOwnerChanged`
removes every object owned by a departing caller when that best-effort broker
signal is delivered. Missing and foreign handles are indistinguishable to
`Close`, property and introspection calls; standard `Peer.Ping` is
path-independent and reveals neither. The
`org.freedesktop.portal.Background`
version 1 is its first honest consumer: because td has no persistent
background-service design, `RequestBackground` exports the caller's Request,
replies with that handle, then directs response 2 with exact false
`background` and `autostart` results and retires the object. `SetStatus` is a
version-2 method and is not advertised.

Sessions use `…/session/1_42/<token>` with owner-only `Close` and
portal-directed `Closed`. A caller's own `Close` receives only its method
reply; the portal emits `Closed` when it ends a session. The same bounded
table, dispatch, version property, introspection, departure cleanup and
unit/selftest coverage are landed, but no public portal creates a Session yet.
It is therefore staged machinery rather than a claimed live interface. The
next Session-producing interface must add a live export-before-reply,
portal-close, client-close and disconnect oracle before claiming it works.
Because td-busd may drop an ownership signal to a stalled peer, that landing
must also add a reliable owner-liveness reconciliation path; delivered
`NameOwnerChanged` is sufficient for today's same-dispatch Background denial,
not for a persistent Session lifecycle.

### Order

| # | interface | needs | decision |
|---|---|---|---|
| 1 | `.Settings` | nothing | **LANDED** as the version-1 synchronous service above: `org.freedesktop.appearance` `color-scheme`/`accent-color`/`contrast` plus the `org.gnome.desktop.interface` font/theme/cursor keys and the `text-scaling-factor` GDK needs to compute a DPI at all, from one immutable td session config file — never inferred from absent GNOME services. Removes GTK's startup portal probe as an unknown. |
| 1a | `.Background` | nothing | **LANDED as an explicit denial**: version 1 `RequestBackground` exercises the real bounded Request lifecycle and returns response 2 with false `background`/`autostart`. Persistent background execution and version-2 `SetStatus` remain unsupported. |
| 2 | `.Account` | a consent dialog | uid 1000's passwd entry, empty image URI. |
| 3 | `.FileChooser` | a surface | **`OpenFile` v3 LANDED for the authenticated Firefox Downloads grant** with modal keyboard-driven open-file, multiple-file, and directory modes. Standard `SaveFile` and `SaveFiles` are advertised but explicitly `NotSupported`; `choices`, selecting a non-all-files filter, and selection outside an existing grant are likewise refused. A bounded accept label and Firefox's selected all-files filter are rendered; `current_folder` remains a bounded hint rather than an access control. |
| 4 | `.OpenURI` | nothing | **Version 1 `OpenURI` LANDED for `http`/`https`.** The handler is the image's browser, found rather than started: the portal exports the caller's Request, replies with it, lists the bus names under Firefox's §B.2 `org.mozilla.firefox.*` grant, resolves the owners of the first eight in sorted order and calls the first owner the broker's credentials place at Firefox's assigned UID with `td.AppId="firefox"`, through its remote-control `OpenURL(ay)` on `/org/mozilla/firefox/Remote` with Firefox's own command-line layout. A same-uid process holding such a name is passed over and never called. **A caller may name td-web instead**, link by link, with the td option `td.handler` (`s`, once: `firefox`, the default, or `web`; anything else is InvalidArgs, and another portal ignores the unknown key): the same exchange then lists the names under the `web` package's `org.td.web.*` grant, requires `td.AppId="web"` at td-web's assigned UID, and calls `OpenURL(s)` on `/org/td/web` with the link, which td-web takes only from this portal (td-web/DESIGN.md §7). There is no fallback: a link for td-web that finds none fails, rather than opening in a browser the caller did not ask for. The oracle's boot drives it: `web-link-evidence` runs news's td-open as the login user with `--with web` on a loopback link td-fetchd refuses, then requires td-web's window to be titled by that link and this log to record `handler=web response=0 outcome=opened`, printing `TD-WEB-LINK-OPENED`, which the system boot requires. Response 0 means the handler accepted the link; no browser, only unauthenticated holders, a refusal (including the broker's own error for a browser that left mid-call) or the 20-second deadline, enforced on the 10-second owner audit, is response 2. A caller's `Close` or departure ends its request at once, before any later stage is sent. A browser call that expired, or whose caller closed or left, stays counted until Firefox answers or leaves, because the broker holds it in its pending-reply table, and at eight such calls, Firefox's and td-web's together, a request fails as `browser-unresponsive` rather than exhaust that table. The `activation_token` option is accepted and not yet forwarded, so on Wayland Firefox may open the tab without raising its window. Starting a stopped browser is td-svc's, on the launcher's request (§W.9), not the portal's, so a Firefox that is closed, or not yet opened since boot now that it starts on demand, fails the request rather than widening the uid-991 portal into an application launcher; the calling application sees response 2. Each outcome is logged as `TD-PORTAL-OPEN-URI app=<caller|-> scheme=<http|https> handler=<firefox|web> response=<n> outcome=<word>`, never the link. Requests are bounded at 16, 4 per caller, and leave with their caller. **The fd-taking `OpenFile` LANDED as a copy**: the caller passes one descriptor; the portal requires a readable regular file of at most 64 MiB, copies it from its first byte into a fresh mode-0700 subdirectory of its writable view of Firefox's private `Opened` directory (td-authd/DESIGN.md, "Portal handoff"), under the descriptor's own last path element reduced to `[A-Za-z0-9._+-]`, and hands Firefox `file:///home/td/Opened/DIR/NAME` through the same authenticated exchange, logged with `scheme=file`. Every create is exclusive and resolved from a held directory descriptor without following links, because Firefox owns that directory on disk. The portal's bus reader adopts received descriptors at receipt to give this one an owner (UNSAFE.md §12). The newest 16 copies are kept, so the view holds at most about 1 GiB, and the directory is emptied when the portal starts, each removal bounded at 4096 entries four levels deep. `writable=true` is refused with NotSupported, since the handler gets a read-only copy, and so is `td.handler=web`: td-web opens no file. The Request handle is reserved before any byte is copied, so a refused token costs no copy; an unavailable view, a non-regular or oversized file then retires it and refuses with NotSupported, logged as `scheme=file handler=firefox response=- outcome=not-copied`. The copy is synchronous on the portal's loop, which a slow filesystem would stall; no jail mounts one today. **`file` URIs passed to `OpenURI` remain REFUSED, not merely restricted to "a path visible to the caller"** — which an earlier draft said and which does not follow: the handler runs in a *different* sandbox, so a path the caller can see is one the handler generally cannot, and launching it would open a file that is not there. Honouring `file:` needs the path to reach the handler's namespace, which is a Documents-portal job (deferred, no FUSE) or an explicit grant to the handler at launch. Refusing is the honest answer until one of those exists; "opened" and then blank is worse. |
| 5 | `.Inhibit` | compositor idle state | **idle flag only.** Suspend/logout/user-switch are refused, because td has no session manager and returning success without an observable inhibitor violates the readback principle. **The mechanism is the private `create_idle_inhibitor` and NOT public `zwp_idle_inhibit_v1`** — a review found both specified, and they cannot both hold: advertising the public global to every sandbox lets an app inhibit idle *directly*, with no portal record of who did it and no way for the user to see or revoke it, which is exactly the attribution the private call exists to provide. §F's `zwp_idle_inhibit_v1` row is therefore **not** required for `.Inhibit` to be honest, which is what it used to say; if it is ever implemented it is for unconfined clients, and it must not be advertised on a jailed connection. |
| 6 | `.Notification` | private protocol | bounded toasts with title/body/priority/actions and a bounded icon; markup, sound and arbitrary icon paths refused. |
| 7 | `.Screenshot` | private protocol | full output and, with `interactive=true`, a compositor-selected window — **not** a window named by a bearer `parent_token`, see below. PNG encoded std-only, CRC-32 and Adler-32, with a **fixed-Huffman** DEFLATE encoder (~1–2k lines, no roster change). Not *stored* blocks: 1920×1080 stored is ~8.3 MiB per screenshot, and the portal returns a file the user keeps. |
| — | `.Background` | — | `RequestBackground` returns denied; persistent background execution needs a td-svc user-service design. |
| — | `.Documents` | FUSE | **absent** (§0: no `CONFIG_FUSE_FS`). See below. |
| — | `.Print`, `.Camera`, `.ScreenCast`, `.RemoteDesktop` | spooler / PipeWire | **not exported.** A fake PipeWire descriptor would make successful setup indistinguishable from a broken stream. |
| — | `.Secret` | a keyring | Upstream keyring-key protocol remains unexported. td-owned terminal applications use `td.Secret1` credential delivery (§W.4); unenrolled stores retain the file-master offline gap but cannot serve applications. Enrolled stores require a secure-attention FIDO2 assertion before session release. |

**The Documents consequence, stated honestly rather than buried.**
Without it, a file chooser can only grant what the sandbox can already
see — the app's own home and its declared `--filesystem` grants.
Selecting anything else returns response 2 with a named diagnostic.
Firefox with its seeded Downloads grant downloads and uploads
fine; darktable needs an explicit `xdg-pictures` grant; several GNOME
workflows will look like they work until the user picks a file outside a
granted root. Landing it later needs `/dev/fuse`, the FUSE wire protocol,
host-to-app mount propagation, persistent document ids and revocation —
a separate normative design.

**Two things about that deferral, since it is easy to state wrongly.**
First, "no FUSE" is the reason it is absent *today*
and not the reason it is hard: serving `/dev/fuse` is ordinary read and
write, no new syscall, so the kernel pin is a prerequisite rather than
the obstacle. What makes it a separate design is its *size* — 15–25 kloc
of protocol plus a document-grant model. Second, this section used to
say it must not grow "a retained privileged process" — but propagating a
mount into a running sandbox's namespace is not something an
unprivileged process can do for itself, so a **narrow root mount broker**
is exactly what it would need. The resolution is narrower than the
refusal: what is refused is a *general* privileged helper and any
setuid `fusermount` substitute; what may be designed, on its own merits
and with its own review, is a broker whose entire vocabulary is "mount
this already-open `/dev/fuse` connection at this path in this registered
instance". Whether even that is worth it is the open question, and it is
open — this document should not pre-refuse it with a sentence that
contradicts its own audit section.

**ScreenCast's cost, for the record**: a minimal PipeWire-compatible
server — object registry, SPA pod codec, buffer negotiation, shm
transport, timing, nodes, portal sessions — is plausibly 30,000–60,000
lines. Firefox screen-sharing does not work on td, and that is a
deliberate refusal rather than a gap to be filled opportunistically.

### Who draws the dialog

**`td-portal` draws it as an ordinary Wayland client**: a keyboard-first
list navigator, td-ui's shared directory finder (td-ui/DESIGN.md, "Shared
directory finder", which carries the launcher's filter model) over the
portal's own directory model, the multicall's PSF2 font, and the software
renderer, titled `<authenticated app> — <caller title>`
(or `<authenticated app> — Open file` for the standard empty title). Keeping
the authenticated identity first prevents a long caller-controlled title from
clipping it out of the ordinary viewport. Once that
toplevel is admitted through the private portal manager, the compositor
presents it in the centred modal dialog layer described below rather than as
an ordinary tile. The portal still owns every dialog pixel.

Not a compositor overlay — a file browser inside the compositor process
couples session survival to directory-listing code, which DESIGN.md's
whole trust-boundary argument runs the other way. Not a `td-term` picker
— summoning a terminal and a shell per portal request would make GUI
authorization depend on a shell. Being "just a client" is also what makes
it testable with the existing socket-pair harness.

**The chooser model, `OpenFile` method, and private Wayland surface have
LANDED.** `td-portal` owns one bounded directory navigator for open-file and
open-directory modes: 512 directory entries, 64 KiB of names, a 64-byte ASCII
query, 32 multiple selections, 64 directory descriptors, 4 KiB paths, and
512 KiB of aggregate result URIs. It pins the root and every entered directory
with no-follow descriptors, truncates oversized listings visibly, preserves
and visibly counts cross-directory selections, escapes raw filename bytes,
gives rows distinct ordinals, and excludes symlink entries. It refuses
`/` as either grant root: choosing through the complete host or guest namespace
is not a supported FileChooser authority. The navigator is td-ui's shared
finder over a listing the model builds per directory (each row's display name,
a folder's with its slash, the ordinal as its meta, a file disabled where a
directory is asked for, and the multiple-file mode's selections as the
finder's marks), so the filter, the shown rows, the selection and the scroll
window are the widget's: the moves clamp at the ends, Backspace on an empty
filter ascends as Parent does, a name filters on as much of its escaped
display as a row holds (1020 bytes, then an ellipsis), and a descent the
model refuses (a child changed since it was listed) fails the request as it
always has, the widget untouched. The physical key bindings, the
multiple-file toggle and its accept, and every result stay the portal's. It
renders the compositor-configured viewport into one XRGB
`wl_shm` buffer at a time, bounded to 32 MiB so the supported 3840x2160
output's 2880x1582 modal viewport fits, with the cached pinned PSF2 face. A
nonempty viewport smaller than the finder's minimum (176 by 168) is rendered
on a surface padded to it and clipped back, so the request keeps a one-row
list instead of failing.

The public surface is FileChooser version 3. Its introspection carries the
standard `OpenFile`, `SaveFile`, and `SaveFiles` method shapes; the two save
methods return typed `NotSupported` because no save model exists. `OpenFile`
parses the standard `ssa{sv}` request, exports the caller-derived Request
before replying, and directs response 0 with `uris`, response 1 on
cancellation, or response 2 on a worker or presentation failure. `multiple`
and `directory` select the three implemented model modes;
multiple-directory selection is refused. Requests must be modal.
`handle_token`, `accept_label`, filters, `current_filter`, and
`current_folder` are structurally and numerically bounded. The caller title is
at most 256 bytes; the internal authenticated title is at most 320 bytes and
puts the authenticated application id first, with `Open file` substituted
only for an empty caller title. The bounded caller `accept_label` is rendered
in a quoted `APP ACTION` field after the fixed td-owned control legend, so it
cannot relabel the actual cancel or navigation actions. The exact Firefox
compatibility subset validates at most 32 filters, 32 rules per filter, and
the existing bounded label and pattern fields. It admits Firefox's native
Open File list only when `current_filter` exactly selects a member carrying
one `*` or `*.*` glob. That selected all-files filter is shown in a quoted
`APP FILTER` field after fixed status and returned with a successful response.
Other list members are validated compatibility metadata: the v1 chooser
neither offers them nor lets them constrain selection. A missing or mismatched
current filter for a multi-filter list, or a selected richer glob or MIME
filter, remains explicitly `NotSupported` rather than being silently
substituted.
`current_folder` is the one bounded ignored hint; it never changes access
authority. Unknown options are ignored for version compatibility. `choices`
is explicitly `NotSupported`.

One service admits at most 16 pending broker identity replies in total across
new calls and active-owner audits, four per caller across the same shared
ledger. New OpenFile calls may occupy only 15 globally and three per caller;
the remaining global and per-owner lane is permanently reserved for the live
dialog's audit, even before a dialog exists. One active or
cancelled-but-unwinding dialog worker and 32 queued bus, audit, or dialog events
complete the service bounds; the bounded reader queue backpressures td-busd
instead of accumulating frames while a worker reports. A ten-second cadence
queues active caller revalidation through `GetConnectionCredentials`, so
sustained new-call saturation cannot starve it and a best-effort
`NameOwnerChanged` loss cannot preserve a connected dialog indefinitely. A
failed audit, a delivered owner departure, or an owner-authorized Request
`Close` shuts down a connected worker and suppresses its late completion.
Cancellation before connection keeps the worker in the admitted slot until it
reports and emits a specific service diagnostic while that sole slot remains
occupied. A blocking local AF_UNIX connect therefore cannot be turned into
detached-thread growth. Worker failures before presentation retain their exact
diagnostic rather than being overwritten by the generic missing-frame error.
No response 0 or 1 is emitted unless the compositor has acknowledged the
portal manager's initial standalone/parented state, delivered keyboard focus,
sized the dialog, and released the buffer drawn at that size and retired its
frame callback. The connect retry schedule shares one 20-second deadline; the
registry, configure, first-buffer transfer and first-presentation work after
connection is bounded by a second 20-second deadline, so a peer that admits
the connection but never makes the dialog interactive cannot hang the worker.
An initial `0x0` xdg-toplevel configure selects the client's bounded 640x432
default; later nonzero compositor sizes replace it exactly. The compositor
sizes the dialog only once its first frame maps, usually before that frame's
callback but not by any guarantee, so the presentation report waits until
the compositor has sized the dialog and no acknowledged configure is left
undrawn: it names the frame at the configured size, never the default one
it replaces. Rust's blocking AF_UNIX
connect cannot itself be interrupted. A dedicated connector worker is waited
through the connect deadline, and its one service-wide lane stays occupied
until the underlying connect returns; later requests cannot accumulate
connector threads while it is stalled. The shared client owns the
connection; the portal keeps it alive by pulsing one outstanding
`wl_display.sync` at a time, about every ten seconds. The compositor's
finite private-peer timeout therefore does not bound user think-time, and the
worker does not rely on that timeout for its own liveness: a pulse resets the
compositor's receive timer, so a peer that answers nothing yet holds the
socket would not be caught by it; instead, if a pulse goes a full interval
unanswered the dialog fails closed itself. Dismissal starts a new 20-second
deadline for the manager acknowledgement.

The dialog runs as an `App` over the shared `td_ui::client`, which binds the
compositor, shm, xdg-shell and seat globals, creates the one xdg-toplevel, and
owns the frame and keymap descriptor passing (its SCM_RIGHTS use is recorded
under td-ui in `UNSAFE.md`). The portal asserts the private registry advertises
exactly the eleven globals as a set at fixed versions — a twelfth, a missing,
or a version-shifted one is refused — then binds only `td_portal_manager_v1`
and associates the toplevel through it. It maps every chooser action and filter
character from the raw evdev keycode, never from the compositor's keymap
symbols, so no keymap the compositor installs can REDIRECT an action onto an
unexpected physical key; a keymap that will not compile is still fatal, and a
matching keyboard enter is required before each pressed key. `Escape`, all four
arrows, Backspace, letters, Space, Enter, keypad Enter, and Control+either
Enter form the closed interaction vocabulary. The earlier transport
byte-compared the compositor's keymap against td's pinned one; that comparison
is not re-added, because the shared client compiles and discards the keymap and
raw-keycode mapping already denies redirection. The residual is narrower but
real: because the shared client delivers only a key that translates to a
symbol, a substituted keymap can SUPPRESS a physical key (map it to NoSymbol)
or relabel which key is Control — so it can deny Escape, deny Return, or, by
suppressing a navigation key, leave the selection on an item the user did not
mean to land on, which a later Accept then takes. These are availability and
integrity effects within the compositor's already-trusted input role
(Principle 7): a compositor can forge arbitrary key and modifier events
regardless of any keymap, so the byte pin never guarded against a hostile
compositor. Peer authenticity rests on the private socket the compositor alone
serves (`require_portal_peer` gates it by uid); the exact-registry check is a
protocol-compatibility assertion that refuses a foreign or misconfigured
surface, not an authentication. The private descriptor discipline that remains
in td-portal is the secret store's.

Host tests retain the pure model coverage and add an actual Unix-socket peer
that advertises the exact shared registry, sends the real keymap and keyboard
enter, exercises the initial client-sized and later compositor-sized
configure sequence, reads and hashes both shared-memory frames, injects a
`wl_keyboard` Enter event, and observes dismissal plus the exact guest URI.
Separate dispatch tests pin the asynchronous broker identity query and denial
before any grant for a missing, foreign, wrong-uid, or malformed identity, plus
the directed response body. Recipe source contracts cross-check the portal's
host/guest Downloads pair with the image source and Firefox guest preference.
The target recipe stages all of those production modules and still runs
`td-portal selftest`.
The system-image oracle now focuses Firefox with physical pointer input, sends
its native `Control+O` Open File command, requires the broker-authenticated
request's first modal frame, captures and validates its centred pixels through
QMP, selects the already authenticated download, and makes Firefox validate
the resulting exact `file:` document. No person inspects the screen.

### Caller authentication

The portal asks the broker who the caller is and **believes the answer** — it
performs no `/proc` check of its own. A draft had it re-verify
`/proc/<outer-pid>/root/.flatpak-info` beside the broker's reply, and that was
wrong twice over. It contradicts §D, which abandons that file as an identity
oracle for a specific reason: a nested Firefox child can change its mount
namespace and so change what the path resolves to, which would make the portal
deny the exact application this project exists to run. Even when the standard
`ProcessID` credential is present, the portal deliberately does not repeat the
broker's lineage walk through it. **The file is what an application reads to
learn its OWN id**, which is why mount step 13 generates it and why host tooling
expects it there; it is not evidence about anybody else.

The broker's `GetConnectionCredentials` reply always carries the uid and adds
`td.AppId` only when its accepted-connection lineage resolves to a registered
jail instance. It does not yet distinguish a positively unconfined peer from
an identity that could not be resolved. A grant-bearing interface therefore
cannot treat absence as authority.

The landed FileChooser rule is deliberately narrower than a general portal
identity design: it requires the assigned Firefox external UID and exact
`td.AppId="firefox"`, checked against the immutable application table.
Missing, duplicate, mistyped, or any other app identity is `NotAllowed` before
a Request is exported or the `/var/td-portal-files/1000/Downloads` root is
opened. The host and guest roots are compiled as that one application's
authenticated grant pair. This fails closed for the unresolved/unconfined
ambiguity and prevents another jailed app from receiving Firefox's paths.
The pair stays compiled, but the host root exists only while the workload
grant table holds Firefox's `Downloads` row: boot and each Firefox launch
release the portal's view when the row is revoked or its source is gone
(td-authd/DESIGN.md, "Portal file preparation"), and FileChooser then
answers that its Downloads grant is unavailable rather than serving a
directory Firefox no longer reaches.

The human can read the original Downloads directory but cannot enter the
portal's private compositor protocol or credential-store runtime. Human-UID
application registration is refused. Absence of broker
lineage evidence never increases FileChooser authority.

### The private portal ↔ compositor protocol

It is not a public Wayland global. The first draft justified that by
saying there is **no per-client credential** to key a privileged global
on, and that is false: a Wayland server accepts each client on its own
`AF_UNIX` socket, so it can read `SO_PEERCRED` per connection exactly as
`td-busd` does, and it may advertise a different registry to each one —
per-connection globals are ordinary Wayland practice, not a stretch.
The peers also differ by their external UID (§L).

So the reason is a **policy choice, and a better one**, rather than a protocol
necessity. Keying on `SO_PEERCRED` would mean the privileged global exists on
the same socket every sandboxed app is already connected to, one predicate
away from being served to the wrong peer; a bug in that predicate is a
screen-capture global handed to Firefox. Keying on **path visibility** means
the compositor listens on a second socket,
`/run/td-compositor/1000/td-portal-wayland-0`, that no jail ever mounts — so
the privileged interface is not reachable to be mis-served. That is td-seatd's
argument in the same words: the boundary is what a process can *name*, and an
absent socket fails safe in a way a conditional does not. Both mechanisms are
now used together — the private socket also checks exact uid-991
`SO_PEERCRED` — but the socket is the boundary and the credential is the belt.

**The private transport and first privileged manager slice have
LANDED.** `td-compositor` resolves the public, private, and
application-evidence endpoints once, refuses aliases, binds both Wayland
listeners before its ordinary readiness marker, and admits at most 30
public clients plus two independently reserved private clients. That
preserves the former 32-client total without letting public load starve
the portal. The private endpoint is bound before the public readiness
endpoint, so a successful ordinary readiness connection implies both
names exist. Its accept loop reads one exact 12-byte `SO_PEERCRED`
result before consuming a private slot and accepts only portal uid 991.
The accepted socket receives finite 30-second read and write inactivity
timeouts, so two idle or backpressured peers release both reserved
slots. The private peer check survives a filesystem escape that retains
the human UID. Only the dedicated portal identity can drive this
protocol. An active process under that trusted service identity can
still occupy both slots; the quotas and timeouts provide bounded
resource use, not protection from the service.

The private listener advertises the same exact ten globals as
`/run/td-compositor/1000/wayland-0`, followed by private-only
`td_portal_manager_v1` v1. Its current request surface is deliberately small:
`get_dialog(wl_surface, parent_handle, flags)` accepts only an existing
xdg-toplevel, a handle of at most 128 bytes, and zero flags; it returns a
`dialog_state` of `parented` for a live mapped xdg-foreign handle or
`standalone` for an empty, unknown, or unmapped one. Parent cycles are typed
errors. `dismiss_dialog(wl_surface)` removes only a relationship still sourced
from this manager and returns `dismissed`, so a later local or ordinary
xdg-foreign replacement survives. Export destruction, including
exporting-client departure, revokes relationships created through that exact
handle and asynchronously reports `standalone` to the exact live manager
generation. Per-dialog revisions suppress a queued revocation after a newer
association or dismissal, object-id reuse cannot
receive an old event, and manager destruction removes its relationships.
Bookkeeping retains at most one revision per client-owned surface object and
retires it with that object, beneath the client's 512-object ceiling. The
bounded per-client delivery path performs no socket I/O under the shared
runtime lock. If unmapping discards a portal relationship rather than
reparenting it to a mapped ancestor, the same exact revision receives a
`standalone` notice.

Association also admits the toplevel to the portal dialog layer, including for
a standalone handle. A mapped dialog leaves the tiling tree while retaining
its parent's workspace, or its prior workspace when standalone. The home
transfer reads the parent's retained workspace even when that parent is
itself floating; it never transiently inserts the dialog into tiling, so an
unrelated fullscreen leaf, focus, and lone-window presentation remain intact.
The workspace strip still counts a home whose only mapped window is a floating
dialog and never offers that home as its empty drag destination. An ordinary
toplevel parented to a floating dialog inherits the same retained home rather
than falling back to the active workspace.
The newest mapped dialog on the active workspace is centred below the bar in
a fixed three-quarter-width by three-quarter-usable-height frame, has no
tiling buttons, and is the only activated dialog; older mapped dialogs remain
configured but hidden and are revealed newest-first as the layer unwinds. The
dialog is painted above application toplevels and their popups, while its own
popup tree remains above it. It owns keyboard focus and pointer input within
that tree; input outside is withdrawn. An application implicit grab that
predates the dialog receives its already-owed motion and releases, but no new
press or wheel gesture. Dismissal, manager destruction, surface destruction,
or client departure removes that manager's modal ownership and returns a live
toplevel to the tiling tree. A later local or ordinary xdg-foreign parent still
survives that cleanup. The compositor mechanics are pinned by host scene and
runtime regressions. The normal portal daemon now turns an authenticated
FileChooser `OpenFile` Request into this association, renders its own bounded
pixels through `wl_shm`, accepts the exact shared keyboard profile, and waits
for the manager's dismissal acknowledgement before completing the Request.
Screenshots, notifications, and inhibitors remain outside this manager
version.

The normal portal's separate dialog client retains
one private connection per active FileChooser and uses only the confined
descriptor transport in `UNSAFE.md` §12 for keymap and shared-memory messages.

A filesystem escape does not authorize this private protocol: UID 1000 is
refused before a slot or dialog is created. The portal is a separate trusted
service at UID 991. Its compromise can still create modal UI and read the
credential store, while root and the compositor remain outside this boundary.
The separate application UIDs prevent human-account access to private
application state and human-UID broker registration impersonation. This
private dialog protocol is not
the secure-attention screen and grants no token consent or elevation.

```
td_portal_manager_v1
  # v1 currently served
  get_dialog(wl_surface, parent_token, flags)   associate or standalone
  dismiss_dialog(wl_surface)

  # future requests, not in v1's current wire surface
  capture_output(request, output, flags)        bounded screenshot bytes
  capture_toplevel(request, app_id, parent_token)
  create_idle_inhibitor(id, app_id, reason)
  create_notification(id, app_id, title, body, actions)
  close_notification(id)
  get_parent(token)                             resolve an xdg-foreign handle
```

The future capture frame crosses as a descriptor into a plain unlinked temp
file the portal creates under `/run/td-portal/1000` — no memfd syscall, no new
surface, since td-portal rides `conn.rs`.

**"No new surface" is right about SYSCALLS and wrong about the roster**,
which is a distinction `UNSAFE.md` §6 draws deliberately and this
document owed a row for. That section pins the transport's USERS in code
— `TRANSPORT_USERS = ["client.rs", "conn.rs"]` in
`td-compositor/src/main.rs` — precisely so a module can reach `sendmsg`
and `recvmsg` through a `Connection` without ever spelling `sys::`, which
is all the caller scan looks for. A portal personality holding one is a
THIRD user, and `UNSAFE.md` says in terms that a module joining that
roster is an amendment. The confinement test will red the landing, which
is the mechanism working; what was missing is that §V.2's sequencing of
the existing unsafe-surface amendments has no row for this one, and it belongs
beside them.

**Two corrections to that, both from review, and both about the gap
between "the bytes arrive" and "the portal is honest".**

*A capture needs a URI the caller can open, and an unlinked file has no
name.* `Screenshot` answers with a `uri` in its `Response`, and the
caller then opens that path from inside its own jail — where the portal's
private runtime directory is not mounted, and where an unlinked file has
no path at all. So the descriptor is the *transport*, not the answer:
the portal writes the PNG into the requesting app's own granted output
location (its state directory by default, or a directory the user picked
in the same interaction), and returns THAT path. The unlinked temp file
survives only as the portal's own scratch buffer. Relatedly, the private
protocol signature above is incomplete for what it has to carry — a
capture needs a **completion event, a byte length, an error arm and the
descriptor itself**, none of which a one-way `capture_output(request,
output, flags)` expresses. Treat those four as part of the request rather
than as detail to be discovered during implementation.

*An xdg-foreign handle is a BEARER token, not an identity.* Using
`parent_token` to authorize `capture_toplevel` conflates two unrelated
things: the handle exists so a dialog can be *parented* to a window, it
is deliberately passable between clients, and any app that comes by
another's handle — which the protocol is designed to permit — would gain
the right to photograph that window's contents. Parent anchoring and
capture authority must therefore be **separate**: anchoring keeps the
handle, and capture requires either that the compositor confirm the
target toplevel belongs to the *requesting* instance, or an explicit user
selection in the compositor's own interactive picker (`interactive=true`,
which already exists above). No path may turn possession of a handle into
pixels.

**Which is why `capture_toplevel` carries an `app_id`** — the signature
above omitted it and the requirement was therefore unimplementable, since
every portal request reaches the compositor over the PORTAL's own Wayland
connection and the compositor sees only that one client. There is nothing
to compare the toplevel's owner against unless the portal says who asked.
`create_idle_inhibitor` and `create_notification` already pass it for the
same reason; capture is the request where omitting it costs the most. The
`app_id` is the broker's answer rather than anything the caller supplied
(§D), so passing it here forwards an authenticated fact rather than
introducing a claim.

These cannot be public globals because unrestricted screenshots are a
confidentiality failure, a portal dialog cannot be an `xdg_popup` child
of another client's surface, modal input capture across clients is
compositor policy, and an inhibitor must be attributed to the requesting
sandbox rather than to the portal process. **Parent-window handles come
from `zxdg_exporter_v2`/`importer_v2`** (§F) and only the compositor
resolves them; the compositor authenticates no token an app supplied.

---

## F. The Wayland protocol gap

Verified against the tree rather than assumed. Today the compositor
advertises exactly ten globals: `wl_compositor` v4,
`wl_subcompositor` v1, `wl_shm` v1, `wl_output` v4, `xdg_wm_base` **v1**,
`zxdg_decoration_manager_v1` v1, `wl_data_device_manager` v3,
`zxdg_exporter_v2` v1, `zxdg_importer_v2` v1,
`wl_seat` v7.

That set is no longer only a claim here. The decoration landing added the
sixth and introduced
`the_registry_advertises_exactly_the_globals_td_serves`; the subsurface
landing adds the seventh and updates the same test. It pins the name, order
and version of each against `advertise_globals`; the data-device landing adds
the eighth through that gate, and xdg-foreign adds the ninth and tenth, so the
next change to the list reds a test in
the crate rather than silently falsifying this paragraph.

Three corrections to the obvious assumptions, all checked in
`td-compositor/src/server.rs`:

- **`wl_shm` already advertises ARGB8888 *and* XRGB8888**, and
  premultiplied alpha is software-blended into the XRGB framebuffer — so
  GTK's client-side decoration shadows and rounded corners have a path.
  This is the single largest piece of good news in the gap analysis.
- **Pointer axes are implemented and the gate is CORRECT**: `axis`,
  `axis_source`, and `axis_discrete`, with the deprecation at v8
  reasoned about in a comment. An earlier draft of this bullet claimed
  the gate got one of the three wrong — that all three were gated at ≥5
  together, so a client binding `wl_pointer` at v1–v4 would get no
  scroll at all. **That claim was false and is withdrawn.** The gate is
  already per event: in `pointer_messages` the `version >=
  WL_POINTER_AXIS_EVENTS_SINCE` block wraps only `axis_source` and
  `axis_discrete`, and the bare `axis` is pushed outside it, so every
  version receives it; the caller gates only `wl_pointer.frame` at ≥5,
  which is right because `frame` did arrive in v5. It is covered:
  `pointer_worker_encodes_frames_versions_and_shared_serials` asserts a
  version-4 pointer receives the bare axis event while a v7 one gets the
  full triple plus `frame`. Do not "fix" this — the change the old
  bullet asked for is a no-op at best and a regression at worst. The
  correction came from the compositor workstream verifying the bullet
  against `server.rs` exactly as §V.4 asks, which is the process
  working rather than a defect in it.
- **Client cursors are DONE.** This row said they were not, measured
  against `origin/main`: `set_cursor` validated serial authority and
  assigned `SurfaceRole::Cursor`, then read and **discarded** both
  hotspot values and never rendered the surface. `ui: a client draws its
  own cursor, where its hotspot says` (`1c4b7f88`) has since landed on
  main — rendering at the hotspot, per-surface contents, a per-client
  1 MiB bound, focus-scoped — so the ~400-line estimate below is spent
  and the row is closed. That was not an erratum in the table; it is the
  ordinary consequence of writing a state snapshot against a repository
  several agents are moving, and it is why §V.3 requires B to re-read
  `server.rs` rather than trusting this section. Expect the same of any
  other row here that `ui-rolling` reaches first.

Those two hard errors are gone. `create_positioner` and `get_popup` returned
`"xdg_positioner is not supported"` and `"xdg_popup is not supported"`, so **a
GTK app opening its first menu was disconnected outright.** `ui: a menu is
placed where its client asked and floated over its window` implements both: the
positioner's rules are recorded and copied at `get_popup`, the popup is placed
by anchor, gravity and offset — by its window GEOMETRY's corner, so a toolkit's
shadow margin does not displace the menu — and it floats over its parent rather
than joining the layout: drawn above every window, hit-tested before the tiles
but not over td's own bar, held to the protocol's requirement that it abut its
parent, stacked by td's own order rather than by an object id libwayland
recycles, and dying with its parent along with any submenus hanging off it.
Hovering a menu counts as hovering the window that opened it, since
focus-follows-mouse deactivating that window is how a toolkit is told to close
the menu.

Constraint adjustment now flips, slides, and resizes a popup in protocol order
against the visible parent's usable output. The grab takes the KEYBOARD, and a
press outside the chain now closes it. What td DOES
signal now is its own dismissal: every popup a take-down cascades over is sent
`xdg_popup.popup_done`, deepest first, so a menu whose window went is no
longer open as far as its client knows — and is unmapped at the same time, as
the protocol makes those one act, so a client that misses the event and
repaints is refused rather than handed its menu back. A menu that can never be
placed is told sooner and by the same event: a popup whose parent is already
gone when it makes its initial commit is dismissed AT that commit rather than
configured, so td stops inviting a buffer it has already decided to decline,
taking the submenus the scene is holding down first, as any cascade does.
Answering an initial commit with a dismissal rather than a configure is a
deliberate divergence from xdg_surface's unconditional wording, recorded with
its reasoning in `td-compositor/DESIGN.md` §3. Where the parent is still
there, a re-map gets its serial back but not a second placement, which
`xdg_wm_base` version 1 has no event to revise. The grab itself is no longer
only a record: the topmost grabbing popup has keyboard focus, which is what
the protocol requires of one, bounded two ways that are td's own and recorded
as divergences: the menu must have a pixel on screen, and it must hang off the
FOCUSED window. The second is what makes a grab safe to honour — without it a
background client could take every key typed with no way for the operator to
get the keyboard back, which review demonstrated — and it leaves the two
gestures that move focus as the way to take the seat back. A menu can now be
driven with the arrow keys and closed with the Escape its own client sees.
Focus-follows-mouse is suspended
for the length of a grab, so the window under the menu is the one that has the
keyboard back when it closes. The pointer half is landed with it: a press with
none of the grabbing menus under it closes them, deepest first, and the press
is consumed rather than also delivered — except for the grab-owning client,
which the protocol gives its own pointer events as normal. What remains of
THIS row is a chain on a workspace SWITCH, which the dismissal path now exists
for and is held for its own landing; constraint solving has a row of its own
further down.
`td-compositor/DESIGN.md` §3 lists what is still open across all of them —
constraint adjustment and reposition, with the unenforced "parent must be
mapped first" rule and the dismissal cascade's placement-versus-object-graph
gap recorded beside them.
Several conformance gaps beside them are closed: `xdg_wm_base`'s error codes
are raised on the shell object rather than on the xdg_surface the request
arrived at, that shell object may not be destroyed before the surfaces it
made, a second role object on one xdg_surface is `already_constructed`, a
surface's role kind outlives the role object that carried it, and a menu may
not be destroyed while a submenu hangs off it. A popup's parent edge is also
broken rather than left holding a number when the surface it names is
destroyed, so a reissued id cannot re-parent a menu onto a window that never
opened it. The renderer's depth bound stays regardless: it is termination,
where the rules above are only a reason to expect no cycle.
`set_window_geometry` WAS the other of the two, parsed and discarded — a true
no-op, so CSD margins tiled as dead borders and clicks landed offset, though
the client survived. That row is closed: `ui: a window geometry is the part of
a surface td tiles` honours it as a crop on both the paint and the hit test,
with the two divergences it takes recorded in `td-compositor/DESIGN.md` §3.
`wl_surface.attach`'s x and y were a second no-op of the same kind, parsed and
dropped; `ui: an attach's offset is the cursor's to move` gives them the one
role that has a use for them, the cursor whose hotspot the protocol decrements
by them, and records why a tile ignores them and what an offset cannot reach.

| interface | td state | class | cost |
|---|---|---|---|
| `xdg_surface.set_window_geometry` honoured | **landed** | — | ~250 across scene and hit-test — spent. The geometry is the crop: a tile draws the client's own rectangle from its own origin and a pointer arrives in the client's coordinates. Two deliberate divergences, both in DESIGN.md §3 — the surface intersection is taken where it is used rather than frozen at the applying commit, and a geometry naming no part of the surface leaves the whole surface standing rather than cropping to nothing |
| `wl_shm` ARGB blending | **present** | — | verify with a golden |
| `wl_subcompositor` | **landed** | — | spent. Version 1 implements nested compound windows, parent-commit application of association/position/z-order, synchronized and desynchronized commits with recursive inherited synchronization through clean intermediate nodes, exact sibling validation, permanent role-kind and inert-object lifecycle, recursive rendering and child-local hit testing. A compound is clipped to its root's owned client rectangle, so signed children cannot cover compositor chrome or another tile. Parent plus synchronized descendants, and a parent-destruction cascade, mutate and settle under one runtime lock; their wire events wait until that lock is released. Cached callbacks are retired on teardown and cached input regions remain inside the aggregate quota |
| `wl_data_device_manager` v3, selection | **landed** | — | spent. Versions 1–3 bind one seat clipboard. Selection offers follow client keyboard focus, precede `wl_keyboard.enter`, survive focus changes between one client's surfaces, and become stale on cross-client leave or replacement. Server-created ids, MIME strings, retained offers, incoming descriptors and the cross-client seat queue all have explicit ceilings. `receive` preserves the supplied open-file description and rechecks current source identity and destination focus before forwarding exactly one descriptor to `wl_data_source.send`; a lost race or stalled source closes it as EOF. Source generations close id reuse. Replaced sources receive `cancelled`, source destruction/departure clears the selection, and version-3 DnD sources are immediately cancelled while older and NULL-source requests remain explicit no-op divergences because drag-and-drop is deferred |
| `xdg_positioner` + `get_popup` | **landed** | — | ~900 — spent. Rules recorded and copied at `get_popup`; anchor, gravity and offset resolved on independent axes; the popup floats over its parent, above the tiles and below td's own bar, hit-tested first (though never over the bar), placed by its window geometry, required to abut its parent, stacked by td's own order, and relative to the parent so a submenu hangs off the menu that opened it. A null parent is refused (td implements no protocol that could supply one later) and a zero-area anchor rectangle is accepted as a point |
| popup grabs + dismissal | **part** | **U** | 1,200–2,000, ~1,300 spent — `popup_done` is now sent for every popup a take-down cascades over, deepest first, which is the order the protocol makes a client destroy nested popups in; a menu whose window went is no longer left open to its client. The surface is UNMAPPED with it, which the protocol makes the same act: the configure tracker is reset, so a client that ignores the event and repaints gets `unconfigured_buffer` instead of its menu back, and the runtime refuses to place a menu it has recorded as over, so a commit already in flight when the press landed is dropped rather than painting the menu back over a grab that has gone — the dismissal is enforced rather than advised. A popup whose parent went before its own initial commit is dismissed AT that commit rather than configured and then refunded, taking the placed submenus down with it, deepest first, and one that maps again under a live parent gets the xdg_surface serial alone, since version 1 has no event that may revise a placement. `grab` is now recorded and checked. The chain is walked to a toplevel rather than read one level deep, since a menu whose window went keeps both its grab and its role object and would otherwise go on lending grabs to submenus opened under it. Only an ungrabbed popup parent is an error, `invalid_popup_parent` on the shell object; a chain that is dismissed, orphaned or gone gets the dismissal the protocol asks for instead of a closed connection. `invalid_grab` refuses a grab after the popup has ever been mapped, and the seat must name a `wl_seat`. The grab now takes the KEYBOARD: the topmost grabbing popup has focus, read off the same stacking order the paint uses, and bounded two ways td records as divergences from the protocol's "always" — the menu must have a pixel on screen, and it must hang off the focused window. The second is the operator's way back: without it a background client's popup was an inescapable keystroke sink, since the override outranks click-to-focus and `Super+arrow` and a grab suspends focus-follows-mouse. The seat's record is dropped when a mapping ends, and separately when the popup object or its surface is destroyed, so neither a menu painted back nor a reused id holds a grab it never asked for. Focus-follows-mouse is suspended for the grab's length, so the window under the menu is what focus falls back to. What is NOT enforced is that the parent is the topmost grabbing popup — the protocol names no error for it, so a branching client gets the keyboard on whichever branch it mapped last. A PRESS is routed through a grab too — motion and the wheel are not, and still go to whatever the pointer is over: a press with none of the grabbing menus under it closes them, deepest first, taking the pixels down and sending `popup_done`. "Outside" is a question about the chain — a grabbing menu survives a press on itself or on anything hanging off it, so a submenu's own press does not close the menu it hangs off — and the set asked is the seat's unfiltered, so a menu that holds no keyboard is still one a press ends. The press is CONSUMED rather than also delivered, since closing a menu must not click what it covered — except for the grab-owning client, which the protocol gives its pointer events for all of its surfaces as normal, so only somebody else's press is td's to take. Everything that decides a dismissal happens on the thread that read the press — grab, pixels, focus, the configure reset and the record that the menu is over — because a record left for another thread leaves a gap a client's own commit paints the menu back through. Only the wire event is the client's seat thread, since addressing it needs that client's registrations; the delivery carries the xdg_popup as well as the surface so that thread can prove the surface still wears the menu the press was about, and it holds the outbound lock across that lookup so `popup_done` cannot cross `delete_id` — never the registration lock, which the runtime takes with the runtime lock held, and which a blocking socket write must therefore not span. One cost is recorded: the byte ceiling is refunded on destroy rather than on dismissal. What is NOT dismissed yet is a chain on a WORKSPACE SWITCH, which the path now exists for and is held for its own landing. The input-event serial is read and not checked: td keeps no ledger of issued input serials to check one against |
| popup protocol conformance (error object, permanent role, `not_the_topmost_popup`, `defunct_surfaces`, `already_constructed`) | **landed** | — | ~350 — spent. `xdg_wm_base`'s errors name the shell object rather than the xdg_surface they arrived at, and it outlives the surfaces it made so that id stays meaningful; a surface's role kind outlives its role object, so a former menu cannot come back as a tiled window; and a menu may not be destroyed before the submenu hanging off it |
| shell edges across id reuse | **landed** | — | ~600 — spent. Neither shell edge keeps a number the client has back: a popup's parent edge is broken when the surface it names is destroyed, and a wl_surface's role edge is retired when its xdg_surface is. So a reissued id cannot re-parent a menu onto an unrelated window, commit a surface through a stranger's role object, close a popup cycle, or answer a `not_the_topmost_popup` scan for a submenu that does not exist. Per surface rather than a sweep, so one window closing leaves other windows' menus alone. The byte accounting it left open is the row below |
| popup byte accounting across a cascade | **landed** | — | ~120 — spent. A take-down reports the menus it dropped and the client's ledger gives back exactly those, rather than a second walk of the parent edges — which by then reads the edges that walk removed. An application that opens and closes menus is no longer charged for buffers td discarded, and so no longer approaches its own ceiling for holding nothing. All three refunds are reachable, including the one at `wl_surface.destroy`, which looked dead: `get_popup` refuses a parent with no role object, so no new menu can hang off a window whose toplevel has gone — but an existing one only has to be REPAINTED, since its popup object outlives the toplevel and puts the placement back in the scene. Dismissal now unmaps, so that repaint is a whole mapping again rather than a bare attach; it reaches the same refund by a longer road |
| popup constraint solving (slide/flip/resize) | **landed** | — | ~450 — spent. The six version-1 adjustment bits are applied in protocol order, independently per axis, against the usable output in the mapped parent's coordinates; unknown bits remain inert permissions |
| client cursor rendering | **done** (`1c4b7f88`) | — | spent |
| `zxdg_decoration_manager_v1` (answer `server_side`) | **landed** | **U** | ~500 — spent. Suppresses CSD, fits tiling, and removes most of the geometry problem for cooperating apps. One divergence, deliberate: `destroy` asks the compositor to stop decorating, and td keeps drawing the band because it is layout rather than a decoration td can withdraw |
| `zxdg_exporter_v2`/`importer_v2` | **landed** | — | spent. Version-1 exporter/importer globals issue 128-bit random fixed-width bearer handles for currently constructed toplevel surfaces and retain no unknown or oversized handle. Foreign and ordinary toplevel requests share one cycle-checked parent relation: a mapped child joins its mapped parent's workspace and run, grouped overlap keeps the highest child focused, and unmapping bypasses a parent without restoring it on remap. Export revocation batches all of one importer's affected generations into one bounded asynchronous delivery and removes relationships in one pass; generation checks close object-id reuse without letting a stalled importer block its exporter or the runtime. The handle authenticates no application identity: private portal policy still owns that decision |
| `zwp_primary_selection_v1` | absent | C | ~1,000 once data-device exists |
| `xdg_wm_base` v2→v6 | v1 | C | 1,000–1,800 after popups |
| `wp_viewporter` | absent | C at scale 1 | 1,500–2,500 |
| `wl_compositor` v4→v6 | v4 | C | 500–900 |
| `xdg_activation_v1` | absent | C | 1,500–2,500 |
| `zwp_idle_inhibit_v1` | absent | C | 800–1,200 — **not** needed for `.Inhibit`, which uses the private `create_idle_inhibitor` so the inhibitor is attributed to the app rather than to the portal (§E). Never advertise it on a jailed connection |
| `zxdg_output_manager_v1`, `wp_single_pixel_buffer_v1` | absent | C | ~800 each |
| `zwp_relative_pointer_v1` + `pointer_constraints_v1` | absent | app-specific | 2,500–4,000 |
| `zwp_text_input_v3` / `input_method_v2` | absent | **R** until an IME exists | 3,000–5,000 each |
| `wp_fractional_scale_v1`, `wp_presentation` | absent | **R** at scale 1 | — |
| `zwp_linux_dmabuf_v1`, explicit sync | absent | **R** | no GPU, nothing to export |
| touch, layer shell, output hotplug, Xwayland | absent | **R** | — |

**B** blocks a first window, **U** blocks a *usable* one, **C**
cosmetic, **R** refused.

**E2 result, 2026-08-25:** `wl_data_device_manager` is the first-window
blocker; `wl_subcompositor` is not. A registry-listener filter ran Guix's GTK
4.22.1 `gtk4-demo` against Weston 10.0.2's headless pixman backend. With only
`wl_subcompositor` hidden, the client acknowledged its XDG configure, created
a shm buffer, attached it, and remained alive until the four-second harness
timeout. With only `wl_data_device_manager` hidden, it exited 1 before making
a surface and reported that the compositor lacked a required interface.
Hiding both produced the same refusal.

That GTK binary is deliberately identified rather than called "the runtime's
`gtk4-demo`": the exact pinned `org.freedesktop.Platform` 25.08 deploy contains
GTK 3 (`libgtk-3.so.0`) and no GTK 4 library or demo. The experiment settles
current GTK's first-toplevel behavior, not every use of synchronized
subsurfaces and not an as-yet-unselected GTK 4 application runtime. Repeat the
matrix when that runtime is pinned. The result classified
`wl_subcompositor` as class U rather than cosmetic before it landed.

**dmabuf is never advertised.** Advertising it and rejecting every useful
format is worse than letting clients pick the shm fallback immediately.

### Software rendering

E2 proves the runtime's Mesa can present through `wl_shm` with no dmabuf. A
small Wayland-EGL client was compiled in exact Freedesktop SDK 25.08 commit
`b90ed309cc1d505dea48b6a2121c5dcfac22868120eee643b0596d31f96b9bb8` and
then executed with `flatpak build --runtime`, so `/usr` came from the pinned
Platform commit
`bd44a6230581917d04f89812a4c21090c304d390edb73995af1c2f9fd8abf4e8`.
Against a Weston registry with neither dmabuf nor `wl_drm` advertised and with
`LIBGL_ALWAYS_SOFTWARE=1`, it reported `GL_RENDERER=llvmpipe (LLVM 21.1.8,
256 bits)`, created a `wl_shm` buffer, attached it, and committed the surface.

The exact pinned Firefox deploy independently acknowledged an XDG configure
and attached two shm buffers against the same no-dmabuf compositor while
remaining alive for the ten-second harness. That launch intentionally lacked
the portal, D-Bus, accessibility, and input services and is a presentation
probe, not §H's usable-browser oracle.

**GTK4 with no GL at all is still the designed configuration, not a
fallback.** `GSK_RENDERER=cairo`
plus `GDK_DISABLE=gl,vulkan,dmabuf,offload` gives a pure-CPU renderer
submitting shm buffers; GTK3's default renderer is already cairo; and
Firefox's Software WebRender presents via shm natively. What still fails
is `GtkGLArea`, Vulkan, dmabuf offload, and hardware video — which is
darktable's OpenGL darkroom view, so darktable is a *later* and less
certain target than Firefox.

Do **not** rely on `MOZ_WEBRENDER=0`; current Firefox treats
`MOZ_WEBRENDER` as an enable input and has its own Software WebRender
fallback. Select it through a per-profile policy and prove the result in
`about:support`.

The forced-Cairo half was measured too: GTK 4.22.1 with that exact environment
created and attached a shm buffer both with all Weston globals and with
`wl_subcompositor` hidden. The env policy remains a small
**per-runtime-major table** reviewed when a new major is first installed, not
one global set, because each yearly runtime rebases Mesa and GTK.

### Budgets

The browser-scale compositor boundary retains the 512-object cap. One client
may retain at most sixteen shm pool resources and
256 MiB of aggregate declared shm, while each pool retains its existing
64 MiB ceiling. The charge follows each pool resource through live buffer
objects, pending attaches and synchronized subsurface caches after the pool
object is destroyed. A resize raises one monotonic declared charge shared by
the pool and every buffer created from it; an older buffer cannot partially
refund that charge, which leaves only with the last reference. The compositor
also enforces a budget tied to the output size for the pixels it retains from
the client's toplevel, popup and subsurface images (td-compositor/DESIGN.md,
"Wayland surface").

Every non-cursor buffer commit is checked before copying against twice the
scale-1 output's width and height; synchronized child commits receive the same
check when cached and again when applied. The factor admits client-side shadow
and decoration extents outside an XDG window geometry while keeping the bound
derived from the actual output; the independent copied-surface byte ceiling
still applies. Cursor surfaces keep their tighter 256-by-256 rule. At most 128
synchronized subsurfaces may hold an unapplied
commit and at most 256 frame callbacks may be pending, including those held
until their commit's paint is on glass. A compound scene transaction retains
at most 2,048 events and 256 KiB of encoded event bytes, including no more
than 512 buffer releases, before the runtime lock is released. Exact saturation and last-reference
regressions pin every limit. Ordinary surface destruction also retires all of
its pending callback objects in one bounded transaction; the regression holds
client output stalled while proving that scene teardown released the runtime
lock before the transaction flush. A malformed or greedy client is
disconnected without taking the compositor down.

The deterministic offline-document lifecycle records Firefox's object, pool,
declared-shm, callback, synchronized-commit, queued-event, queued-byte,
copied-byte and copied-buffer high-water marks on every QEMU boot and rejects
the record if any compiled ceiling is crossed. It also retains the earlier
observation that startup requests a fifth simultaneous pool resource. The
staged physical-input trace added a native Firefox cursor and context menu and
reached nine retained pools, so the count ceiling rose from eight to sixteen
while the independent 256 MiB byte ceiling stayed fixed. This is a real
navigation/content trace. Item 10 now adds its five-minute mixed workload, but
the structured resource record remains the first-window snapshot rather than
a post-soak high-water query. A later cap change therefore still needs
explicit resource evidence from the broader run.

And a performance caveat that belongs in the claim rather than in a
surprise: the renderer copies client pixels and software-composites the
whole scene into fbdev. A 60 fps 1080p Firefox is several hundred MiB/s
of memory bandwidth. **"Draws a window" does not imply watchable video.**

---

## G. Everything the app expects to find

- **`/etc/passwd`, `/etc/group`** — synthesized per instance: `root`, the
  real uid-1000 account with a home path that agrees with `$HOME`, and
  `nobody`. No shadow file.
- **`/etc/machine-id`** — GTK and GDBus both read it. **This already
  exists**, contrary to an earlier draft that proposed building it:
  `td-firstboot` mints it into `/var/lib/td/machine-id` once, mode 0444,
  preserved across updates like the sshd host key, and a `MUTABLE_ETC`
  entry symlinks `/etc/machine-id` at it — `td-firstboot/src/machineid.rs`
  and `provision_machine_id`, with a boot check already in the image. The
  work here is not to create THE MACHINE'S — the per-app value below is
  work, and a draft's flat "the work here is not to create it" read as
  denying that.
  **What each sandbox sees is a per-app minted value** (§O), not the
  machine's, so the jail mints one at the application-state root on first
  launch, validates its ownership, mode and 32-digit lowercase-hex shape on
  every launch, and copies that value into the instance's immutable
  `/etc/machine-id`: the host id is a cross-application linkage identifier, and
  the draft's "one id per machine — differing per sandbox breaks nothing
  and helps nothing" was written before that decision and contradicts it.
  Initial publication is serialized in the private state directory and staged
  as a fully synced immutable file, so an interrupted first launch is repaired
  without accepting arbitrary invalid state. Minting is cheap, and td has no
  legacy to preserve. The broker currently returns `UnknownMethod` for
  `Peer.GetMachineId`; §D must make that future reply use this same app value.
- **`/etc/resolv.conf`** — read-only bind of the direct regular
  `/run/resolv.conf` (td-netd's product, root's file, written through a
  descriptor root opened), only with shared network and only after td-netd has
  produced it. Naming no server with no lease, and absent before td-netd
  starts, is correct: DNS should fail like the network it names. **`/etc/hosts`** carries loopback
  and the inherited UTS hostname; `/etc/hostname` agrees with the same name.
- **`/etc/localtime`** — **read-only bind of the runtime's own compiled
  zone**, as required by §O. Application timezone resolution uses
  the runtime's data independently of the source-built `tzdata` recipe
  described in `td-install/INSTALLER.md`.
  What §O actually answered — *"a per-user `TZ=` reading the runtime's
  own zoneinfo is zero td code"* — is the split kept here with the
  environment variable removed. **td owns the NAME and the runtime owns
  the ZONE FILE.** glibc reads `/etc/localtime` when `TZ` is unset, so
  the bind is the whole mechanism: no environment entry, no per-app spec
  row, nothing an application has to be told, and `LC_ALL`-style
  overrides still work because `TZ` is left alone.
  The name comes from the system's **`/etc/timezone`** — a bounded IANA
  zone name, every component capitalised, at most three deep. The name is
  read from `/etc/timezone`, not derived from a native `/etc/localtime`
  symlink. The native system carries source-built timezone data at
  `/etc/zoneinfo`, independent of each application runtime. The system chooses
  a name, and each application's runtime supplies and validates its own
  compiled file for that name.
  **Unset is not a zone**, and that is the whole of the first case.
  When `/etc/timezone` is absent — or is the reviewed link out to state
  nothing has minted yet, which is the same "nobody has said" — there is
  no bind, and **the runtime is never asked anything**: no dependency on
  it shipping zoneinfo, and the application keeps the glibc UTC it had
  before this existed. A draft turned unset into the *name* `UTC` first
  and then went looking for a zone file, which made an unconfigured
  machine's launch depend on the runtime carrying a top-level `UTC` and
  bound a zone on a system where nobody had chosen one.
  **A named zone must be answerable**, or the launch is refused —
  including a malformed name, and including `UTC`, which is not special:
  naming it is still a choice. Refusal rather than a quiet fall back to
  UTC is the point; showing the operator UTC and saying nothing is the
  daily irritant §O named, and unset and misconfigured are different
  facts that must not look the same.
  The zone file is pinned by identity like every other bound file, and
  resolution FOLLOWS symlinks where the CA bundle's resolver refuses
  them — a zoneinfo tree is made of links, `UTC` to `Etc/UTC` and
  `US/Eastern` to `America/New_York` — so what replaces the refusal is a
  bound on where a link may LAND: the canonical target, and the zoneinfo
  root itself, stay inside the runtime. Both halves of that are checked
  again in stage 2, on the file the application will actually open —
  containment, the bound inode being the runtime's own file for the
  named zone, and `TZif` magic. A rule proved on one side of a bind only
  is a rule the readback is trusting rather than checking, and glibc
  reads a non-TZif `/etc/localtime` as UTC in silence: the failure would
  have no symptom but a wrong clock.
  **Host mode reads no zone at all.** Its inputs come from the fixture's
  own configuration file, so reaching for the developer's ambient
  `/etc/timezone` would break that contract and would refuse every
  empty-runtime fixture on a machine that happens to name a zone. A
  `timezone=` row at host-config `format=3` is what would change this.
  **Installation seeds the zone for applications and the native clock.**
  `td-install volume --timezone IANA-ID` validates the complete offline
  catalog before destination access and seeds `/var/lib/td/timezone`.
  The image's optional persistent `/etc/timezone` symlink points there;
  first boot leaves it untouched and updates retain it. No selection
  leaves it absent. A post-install setter is still pending. The static
  mail, news and web packages use `static-runtime`, containing only the
  approved source-built tzdata zones and license under `files/share`
  and td-ui's pinned faces and their notices, one directory per font
  recipe under `files/etc/fonts` (`jetbrains-mono-nerd` and `noto`;
  TRUST.md, "Pinned upstream data"), with no
  fontconfig configuration. It has no executable, loader, or rendering
  override. Their launcher
  can therefore answer a named zone with the runtime's own file.
  The bar reads the saved name and source-built TZif rules at startup,
  including future DST recurrence, and displays the active UTC offset.
  Invalid settings show `CLOCK ?`; absence stays UTC. The bounds and
  session snapshot are specified in `td-compositor/DESIGN.md`.
- **CA bundle** — one consumer now, not two, and it survives the
  network stack's removal. Nothing here needs roots for itself
  (§B.3), but the *applications* still browse the web, so: **add a CA
  bundle as a reviewed fixed-output input** with provenance and SHA-256
  pinned, exposed as `/etc/ssl/certs/ca-certificates.crt` inside
  sandboxes. **Which artifact matters and is easy to get wrong.**
  Mozilla does not publish a PEM bundle — it publishes `certdata.txt`,
  the NSS trust database, whose format is NSS's own and which carries
  per-certificate trust bits that PEM cannot express. The PEM file
  everything actually pins is **curl's `cacert.pem`**, which curl
  generates from that `certdata.txt` on a published schedule and ships
  with a SHA-256 beside it. So the pin is curl's artifact, the
  provenance note says "Mozilla's trust store as rendered by curl", and
  the extraction step Mozilla's own file would need does not exist here.
  PEM blocks are hand-parsed strictly; no host OpenSSL. Firefox brings its own NSS
  store regardless, and runtime NSS databases stay runtime-owned. The QEMU
  Firefox HTTPS proof is the sole test-only extension to the closed synthetic
  `/etc` roster: under the exact autotest kernel token, a trusted service creates
  one ephemeral CA and one exact `Certificates.Install` policy under `/run`.
  `td-jail` admits the complete root-owned mode-0444 pair or neither, and binds
  it read-only at `/etc/firefox/policies` only for the compiled Firefox
  application name. This is test-profile trust, not a shipped root or a
  general application-controlled `/etc` extension.
- **Fonts and locale** — the runtime ships fonts, fontconfig caches,
  icons and MIME data; td exposes none of its own (its PSF2 face is not
  an app font). Cache misses rebuild into the app's private
  `XDG_CACHE_HOME`; runtime cache paths are read-only. `LANG=C.UTF-8`
  by default, and a real locale only after proving the `.Locale`
  extension supplies it. `LC_ALL` is never set, so app settings can
  still override a category.
- **`.Locale` subpaths** — without them the Locale extension is hundreds
  of MB; with `subpaths=/en` it is a few. Needed in v1, because runtimes
  declare Locale as autodownload.
- **`/dev/shm` + `memfd_create`** — load-bearing for both Firefox content
  processes and every shm pool. Real writable tmpfs, allowed syscall.
- **`ld.so`** — the runtime's, through the `/lib64` symlink.
  **`builder/src/elf.rs` is never involved.** Rewriting an interpreter or
  RPATH would invalidate the authenticated artifact, mix td's libc with
  the runtime's, make extension resolution diverge from upstream, and
  create an undeclared compatibility ABI. The bootstrap's interpreter
  rewriting exists for binaries that must run against *td's* glibc; a
  runtime is a sealed world that brings its own.
- **Audio: `td-audio`'s runtime, and no device.** This entry said
  "Audio: none. Firefox starts and plays video silently" before §K
  existed, and §K supersedes it: `sockets=pulseaudio` binds td-audio's
  read-only service runtime behind `/run/flatpak/pulse/native`, supplies
  the exact `PULSE_SERVER` and no-autospawn/no-shm client configuration,
  and never exposes `/dev/snd`. Mounting the directory rather than one
  socket inode lets a later connection from the same jail resolve the
  replacement after a daemon restart. The daemon alone receives playback
  nodes — direct ALSA would
  bypass per-app mediation, which is the reason it was refused when there
  was no sound at all and remains the reason now.
- **Accessibility: the a11y bus, per §S.** `GTK_A11Y=none` is the v1
  setting and a stated gap rather than a permanent one; §S designs the
  bus and registry that lets it come off, and it is not silently
  redirected at a host bus in the meantime. Portals do not substitute for
  it.
- **Extensions** — `.Locale` yes; `.GL.default` installed when declared
  (llvmpipe is in the base runtime, and dmabuf stays absent regardless);
  `.openh264` and `.ffmpeg-full` on request, with the codec licence
  question made explicit rather than inherited. `merge-dirs`,
  `subdirectories`, `add-ld-path`, `versions`, `autodelete` and
  `no-autodownload` are parsed, and **unknown extension directives are
  refused rather than ignored**.

**On-demand Rust.** The image's `/bin/rustc`, `rustdoc`, `cargo`,
`cargo-clippy`, `clippy-driver`, `rustfmt` and `cargo-fmt` launch the `td-net rust` applet, also
named `/bin/td-rust`. No compiler, LLVM or standard-library archive ships
in the root image. `/etc/td-rust.tsv` contains the running deployment's
five upstream component URLs and SHA-256 pins, version and td runtime
paths. These are generated from the recipe pins. The account may prepare
Rust explicitly with `td-rust fetch`; `td-rust path` also prepares it and
prints its root. Development workspace jails bind this public configuration
read-only with their other compiler configuration and retain their existing
network and writable-home permissions. Isolated reviews prepare the account
cache before confinement, copy it into their existing executable scratch,
and select that copy through the controller's typed compiler field
(`td-agent/DESIGN.md` §2). Their HOME stays noexec and their network stays
isolated; they never mount or hardlink the account cache.

First use downloads all five components with a shared 30-minute deadline
and a 512 MiB bound per archive, verifies every checksum before unpacking,
and uses `engine/src/rust_dist.rs` and `engine/src/elf_edit.rs` to assemble
and retarget exactly those pinned tools onto td glibc. This is the sole
runtime ELF-rewriting exception: application admission still never rewrites
ELF. Recipe builds use the same transform with their declared store inputs.
The shared tar readers are in `engine/src/tar.rs`; no external unpacker runs.

The toolchain lives under `$HOME/.td-rust/<configuration-sha256>`, behind an
account-owned 0700 directory and a kernel file lock. Staging is private,
fully synced and renamed into place only after assembly succeeds. Failed
or interrupted staging is discarded on the next attempt. Cached use checks
the completion identity and executable shape without a network request;
it does not rehash the whole toolchain and does not protect against the
same account modifying its cache. A damaged published cache fails closed;
removing that version directory permits a fresh download. The configuration
format version must change if a transform change invalidates existing caches.
Updates and rollback select their own configuration identity; old caches
remain available, and the user may remove them when no longer needed.


---

## H. Testing and proof

Layered as the compositor's tests are — pure models, adapter fixtures,
packaged selftest, boot oracle — with **network never in the gate**.

1. **Host tests**: manifest round-trips, refusals, and identity-name
   validation, including every rejection (path separators, leading dash,
   `.`, `..`, over-length, empty), have **LANDED** with the build-time manifest
   API. Alias validation is part of that manifest surface. Permission-file
   round-trips, canonicalization, typed construction, bounds and every closed-
   vocabulary refusal have **LANDED** with that format's typed schema.
   The D-Bus codec must cover both endian modes with malformed bodies, spoofed
   senders and serial-wrap boundaries; the auth state machine;
   name-queue transitions; match-rule evaluation; portal Request/Session
   lifetimes; the popup constraint solver, table-driven; and the BPF
   program through the test interpreter.
2. **Recipe-side seed tests.** The static seed path has **LANDED**. The
   repository fixture corpus is gone with the repository client; what replaces
   it is much smaller and sits where the work now happens. A seed recipe's
   checks assert that the pinned archive unpacks to the declared tree shape,
   that the entry point exists and is executable, that the declared runtime
   resolves, that no setuid bit or device node survives, and that the ELF is
   fully static or names the runtime's interpreter rather than the host's. The
   first seed takes the static branch; the dynamic interpreter/library branch
   arrives with the first toolkit seed. These are ordinary recipe checks and run
   in the ordinary recipe gate.
3. **Jail**: the three seccomp layers of §C, source invariants pinning the
   parent-death/containment ordering and a behavioral parent-death regression,
   plus in-QEMU assertions from
   *inside* a jail — `getuid()==1000`, `/proc/1/exe` is td-jail, host
   processes absent, `/app`, `/usr`, and `/etc` reject writes, `/td/store`
   and the target-root `/etc` sentinels absent,
   `/dev/fb0` and `/dev/input` absent, a large `/dev/shm` mapping works,
   `memfd_create` works, both sockets work.
   The transition-only probes deliberately begin after the application
   bootstrap. The lower-level synthetic fixture traverses both layers in
   dedicated jail tests; the system-image oracle now traverses them with
   Firefox.
4. **Broker conformance**: committed byte streams with expected decode
   and routing; policy tests driving a fake sandboxed peer through an
   injected identity resolver (a trait, precisely so the test stays
   pure); descriptor counting; saturation refusals. Plus a **non-gate
   developer harness** pointing a host `busctl --user` or GLib client at
   td-busd — real foreign-client interop, not td talking to itself.
5. **Portal round-trips.** The landed Settings slice has pure dispatch tests
   for the exact nested dictionary, version variant, `Read`, namespace
   filtering, invalid calls, and the closed settings file. Request tests pin
   caller-derived paths, export-before-reply ordering, directed exact denial,
   owner-only `Close`, capacity, collision, retirement and departure cleanup;
   the independent live client below pre-subscribes before the real call.
   Portal-manager scene and runtime tests independently prove centred floating
   geometry, layout removal and restoration, workspace retention, activation,
   modal keyboard/pointer routing, application/dialog popup stacking,
   newest-first reveal, pre-existing pointer-grab release accounting, preserved
   fullscreen/focus/lone-window presentation, and inheritance from a floating
   portal parent. FileChooser tests now pin its bounded option parser, broker
   credential query, fail-closed non-Firefox identity rule, directed success
   body, and the pure dialog model's grant confinement. A live socket-pair
   compositor supplies the exact registry and keymap descriptor, consumes the
   real shared-memory frame, injects a physical key, and observes the selected
   guest URI after the dismissal handshake. The full-system QEMU oracle then
   drives Firefox's native Open File command, matches the portal's
   presented-frame dimensions and checksum to the captured modal pixels,
   accepts the selected file physically, and validates the exact resulting
   `file:` URL, MIME type and bytes in Firefox content.
   Session-producing and later UI interfaces still need socket-pair coverage
   for their own asynchronous cancellation and disconnect cleanup, positive
   unconfined identity, pid-reuse and start-time rejection,
   nested-mount-namespace attribution, screenshot pixel and PNG hashes, and
   inhibitor acquire/readback/release/crash-cleanup.
6. **The offline QEMU oracle — the centrepiece.** Its synthetic first slice
   established the complete static/empty-runtime jail and first-pixel path;
   that fixture remains lower-level host regression coverage but has no
   `/bin` name, service, application-registry row or launcher role in the
   system image. Its executable personality remains inside the copied
   `td-compositor` store output. The image selects Firefox's declaration,
   whose account fetches the app and runtime (§W.9; until that cutover it
   carried the exact Firefox 154.0 and Freedesktop 25.08 packages), exposes
   it through td-authd's argv[0] launch of td-jail, and under the oracle's
   token starts it under supervision on a fixed document served by the
   guest-local HTTPS fixture.
   An exact QEMU kernel token selects a fresh `/run`-backed automation profile
   and the document; ordinary boots retain Firefox's own profile and first-run
   flow. `td-compositor` publishes its private observation
   endpoint only after a surface asserting the exact
   `org.mozilla.firefox` XDG app id or one of its bounded active subsurfaces
   commits a buffer with at least 4,096 opaque exact-magenta pixels in its
   left half and 4,096 opaque exact-lime pixels in its right half from the
   fixed two-panel document background, and the
   framebuffer paint accepts the complete compound window.
   The scan and endpoint carry bounded pixel and per-client resource
   high-water evidence. An independent trusted evidence unit requires that record, a
   currently live Firefox jail's cgroup-cap readback and a revalidated process
   with an exact same-cgroup `-contentproc` argv token, publishes the evidence
   file, requires Firefox's own Wayland, Software WebRender and fallback
   sandbox report plus nested filters in every reported live child role, emits
   `TD-FIREFOX-FIRST-WINDOW-READY` and
   `TD-FIREFOX-HTTPS-CONTENT-READY` followed by
   `TD-FIREFOX-SUPPORT-READY`, then publishes a completion record that lets the
   autotest greeter exit. QEMU requires all three exact markers, a kernel
   record on a line's end aside, on every system
   boot.
   The separate operator-run network oracle attaches one explicit QEMU
   user-mode NIC with no `hostfwd`. Guest-initiated SLIRP traffic can reach the
   operator host through `10.0.2.2`, reachable LAN services, and the public
   network; there is no host-to-guest forwarding. After td-netd's DHCP, DNS and
   TCP checks and Git's verified HTTPS query, the same evidence transaction
   opens one bounded Marionette session in the jailed Firefox, navigates to
   `https://git.kernel.org/`, and requires a complete HTTPS document on that
   exact origin with status 200 and a nonempty body. Only the exact standalone
   `TD-FIREFOX-NETWORK-HTTPS-OK` line, printed before the evidence completion,
   satisfies the host oracle. The session and every protocol byte share a
   60-second deadline; a navigation error, certificate error, non-200 response,
   wrong final origin, error-document URI, empty document, malformed reply or
   failed session cleanup drops the marker. This test remains operator-run
   because upstream reachability is not a reproducible build input. The
   ordinary headless system oracle's NIC since §W.9's cutover carries its
   applications' fetch from the host's feed; its evidence does not depend
   on public reachability.
   The evidence unit is not a dependency of `bootsuccess`, so user-owned state
   cannot decrement the deployment attempt counter. The application has no
   terminal or console descriptor with which to forge that evidence or alter
   terminal state. In the closed boot topology those independent facts are
   evidence that the imported loader and Firefox reached a painted HTTPS
   document frame through the production package, runtime, broker, jail and
   compositor path while that role-token process remained in the instance.
   The probes do not bind the Wayland peer to the cgroup instance, and both XDG
   fields are client-asserted. The markers also do not prove exact text or
   glyph rasterization, input, portal use by Firefox, external-network
   isolation or audio.
   The earlier plan's direct in-guest `mount(2) == EPERM` subprobe is no longer
   deferred. The dedicated outer-filter helper issues the real call on the
   target kernel, requires `EPERM`, and the bounded audit interval attributes
   that denial to the helper before its same-pid Firefox exec. The capability
   readbacks and standard-filter interpreter remain the structural checks. The
   landed
   broker/portal slice independently calls `Properties.Get(version)` and
   `Settings.ReadAll` through the bus and reads the latter's
   **direct reply** — `ReadAll` is a synchronous method returning
   `a{sa{sv}}`, NOT a Request-producing call, so an oracle that waited
   for a `Request.Response` would hang forever on a portal that was
   working perfectly; an earlier draft said exactly that, and it is the
   kind of error that presents as "the portal is broken". It byte-compares the
   replies to `/etc/td-portal-settings` and emits the
   exact `portal-evidence: TD-PORTAL-READY namespaces=2 settings=11 version=1`
   console line. It separately pre-subscribes to a caller-derived path, calls
   version-1 `Background.RequestBackground`, requires the method reply before
   the directed denial signal, byte-compares response 2 and its false results,
   and emits exact
   `portal-evidence: TD-PORTAL-REQUEST-READY response=2`. It also
   byte-compares live introspection and requires exact discovery and direct
   refusal replies for `ScreenCast`, `RemoteDesktop`, `Camera`, `Secret`, and
   `Print`, then emits exact
   `portal-evidence: TD-PORTAL-UNAVAILABLE-READY interfaces=5 error=UnknownInterface`.
   These prove live routed portal exchanges, not that Firefox made them.
7. **Recipe tests**: every new crate — `td-jail`, `td-busd`, `td-portal`,
   `td-audio` —
   stays a dependency-free roster crate and is picked up by
   `builder/src/affected.rs`'s tree-derived gate roster — which happens by
   existing as a `td-*/Cargo.toml`, with its `Cargo.lock` committed; the
   kernel config contains every required option; the real system-image launch
   needs no installation or package fetch; packages are read-only in the jail;
   host sentinel paths are absent; and no separately injected test executable
   enters the closure. The autotest-only Firefox listener argv and privileged
   evidence unit remain behind the closed kernel-token path. Shipped
   unprivileged probe verbs remain callable on an ordinary boot like the
   resource-cap probes, but have no listener or volatile trust files and
   therefore cannot produce support evidence there.
8. **The §B.8 marker's own tests, which are the ones this design most
   depends on** and which nothing else in this list covers:
   - a recipe naming a marked path in `inputs`/`native_inputs` rather
     than `payload_inputs` is a planning-time refusal — **landed**, in
     both plan builders for a marked recipe output, with a marked source
     pin refused earlier at the recipe-eval/catalog boundary before the
     private builder backend;
   - a `Step::Run` argv expanding a `payload_inputs` path is a refusal —
     **landed** as the pure argv/template audit, over every field the
     builder expands (including `Run` environment values), since this is
     the assertion whose violation is otherwise silent;
   - the interpreter assertion: the first seed is proved fully static, which is
     also a concrete demonstration that an interpreter cannot prevent direct
     execution outside a jail. The later dynamic payload's `PT_INTERP` must be
     absent from the built image tree and is asserted against the image, not
     assumed;
   - the closure query reports every marked path, and the set matches
     the reviewed pin list exactly — including the application→runtime
     edge, which exists only because the spec carries the runtime's full
     store path. The recipe-graph and registered-store queries have both
     **landed**. `ripgrep-seed`'s check binds their answers, proves the exact
     app→`empty-runtime` collector edge, and reports its reviewed archive as a
     build-only provenance input rather than a retained runtime path;
   - metadata normalization — **landed for the first seed**: no
     setuid/setgid bit, file capability, security xattr, device node or escaping
     symlink survives packaging;
   - a package's launcher name collides with no applet farm.

### Before anyone writes "Firefox runs"

The automated markers above deliberately do not claim this whole section.
They prove package selection, jail execution, XDG app identity, attributed
HTTPS pixels, the declared guest-local NSS path, renderer selection, the
global fallback sandbox facts, nested filters in every reported live required
process role, and the staged physical-input subset of item 7. The complete
browser claim also proves the fixed guest-local HTTPS download through its
declared writable grant and native Open File portal round-trip. It still
requires the remaining isolation and stage-1 teardown evidence below.

A recorded proof naming exact hashes for the Firefox package, its
runtime package, the pinned seed archives behind both, and the td kernel
and image commits — showing:

1. a clean **first launch of the shipped Firefox package** from the built
   closure — an install verb until §B.1 put packages in the image, so
   what is proved is now that the deployment carrying it boots and the
   application starts — offline,
   with **no EXTERNAL network reachable from the guest at any point** —
   the earlier wording was "no network reachable at any point", which
   item 6 then contradicts outright, since a page cannot load over a
   network that does not exist. The two are reconciled by making the
   HTTPS origin part of the fixture rather than part of the internet
   (see item 6), so what is asserted is what td actually cares about:
   nothing is fetched from outside the test;
2. every package in the resulting closure reporting its provenance tier,
   and the set of marked entries matching the reviewed pin list
   exactly;
3. no host `/usr`, framebuffer, input node or raw disk in the app's
   mounts or process maps — and **neither `/td/store` NOR `~/.td`
   visible as a directory**, only the application's own package and
   runtime bound at `/app` and `/usr`, and its own state at `$HOME`. Both
   halves are needed and the earlier draft named only the store. Packages
   are in `/td/store` per §B.1 — so that assertion covers them and td's
   own binaries together — and `~/.td` is asserted separately because
   `~/.td/app` is every other application's STATE: cookies and sessions,
   which is the disclosure per-app uids exist to stop. (A draft written
   before §B.1 put packages under `~/.td/pkg` and argued the second half
   from that; the assertion is unchanged, its reason is not.);
4. main and content processes inside the jail; `about:support` reporting the
   expected global sandbox capabilities and configured/effective level; and
   every live content, GPU, socket and media utility class reporting
   `NoNewPrivs: 1`, seccomp mode 2 and at least two stacked filters, with
   content and a media class always required and the socket role required
   on builds with that process architecture (§C). Firefox's
   support page does not expose a per-class level on Linux, so claiming that
   it did would be a false oracle; the per-process status is what proves the
   inherited td filter did not replace Firefox's own filter (§C);
5. `about:support` reporting Wayland and Software WebRender — **LANDED in the
   automated support snapshot together with item 4's sandbox evidence**;
6. one HTTPS page loading and rendering — served by a **declared
   in-guest TLS origin**, not from the public internet: a fixture server
   on the guest is td-net's `td-test-https` applet, the rustls and
   `td-primitives` the crate already links. A trusted
   autotest-only boot service runs its `mint`, which generates a one-day
   ECDSA P-256 CA and localhost server identity under `/run`; the CA's
   private key exists only inside that process, and neither the server's
   key nor any certificate survives the boot or enters a recipe output.
   Before minting it, the same privileged service runs td-netd's DHCP-free
   loopback operation, so origin readiness has an explicit localhost
   dependency and does not wait for a NIC. `td-jail`
   admits the exact root-owned,
   mode-0444 CA/policy pair only for Firefox and only when its own bounded
   `/proc/cmdline` parser sees the exact `td.autotest=1` token, revalidates
   their descriptor identity, and binds them into its otherwise synthetic
   immutable `/etc` as the supported `Certificates.Install` enterprise
   policy. Firefox therefore
   imports the CA into the fresh test profile's NSS database. The exact
   magenta/lime document paint cannot occur unless NSS accepts that chain and
   hostname. Ordinary boots create neither pair and expose no Firefox policy
   subtree. The CA is never added to the shipped bundle, and adding it to the
   bundle would not work either: Firefox trusts NSS's own roots and does not
   read `/etc/ssl/certs/ca-certificates.crt`, so a fixture that put the CA
   there would fail with `SEC_ERROR_UNKNOWN_ISSUER` and look like a
   confinement bug. "A valid public certificate" was the earlier
   wording and it is unreachable under item 1; it is also the wrong
   requirement, since what this item proves is that NSS initialises,
   the TLS stack runs inside the jail, and the renderer paints a real
   page — none of which needs the certificate to chain to a public root.
   The fixture does not disable certificate verification. Before Firefox
   starts, its readiness probe independently validates the same origin with
   the generated CA and refuses a failed chain. A Firefox that rendered with
   verification off would prove nothing about the part that could plausibly be
   broken by confinement. The fixture listener binds IPv4 loopback only.
   `td.autotest=1` is an internal harness mode and is unsupported on a physical
   or otherwise attached machine. Every boot that starts the applications
   uses the exact QEMU user-mode NAT backend with no `hostfwd`, so its
   guest can fetch them from the host's feed (§W.9); the network oracle is
   the one plan whose evidence is public reachability. Tests pin that the
   netdev string has no inbound forwarding. The guests therefore
   retain outbound DHCP, DNS and HTTPS without making the fixture reachable
   from the host or an external network. It now also makes the already-painted
   jailed Firefox leave the local origin, complete a public HTTPS navigation,
   and validate the resulting content document. This complements rather than
   replaces the local origin: the local page is deterministic framebuffer and
   private-NSS evidence, while the public page proves the shared-network jail,
   resolver and public NSS trust path. The interactive `td-recipe-eval run`
   path uses the same explicit QEMU user-network backend, so a normal Firefox
   session can browse. Its guest-initiated reach includes the operator host and
   LAN; it adds no host-to-guest forwarding surface;
7. **keyboard, pointer, cursor, wheel, and a right-click menu opening and
   dismissing are LANDED** in the first full-system boot. A bounded QMP client
   connects only after Firefox's privileged test session has installed fixed
   content and chrome listeners. Its socket lives in a short, exclusively
   created mode-0700 directory under the host-selected temporary directory,
   refuses a path above the Unix-socket limit, is removed on every host exit,
   and every staged exchange shares one thirty-second wall-clock deadline,
   sized for a loaded host's screendumps, across all bytes and replies. It
   moves the existing virtio tablet into the Firefox tile, types `x`,
   scrolls, and right-clicks in separate acknowledged input frames. Tablet and PS/2 acknowledgements do not order their separate
   guest devices. The host therefore sends the first tablet position, waits
   for Firefox's compositor-observed cursor, sends the second in-window
   position, then waits for a bounded content probe to require a trusted
   motion event targeting the test input in that second position's fixed
   surface-local X band, document focus, and the still-focused test input.
   The proof-only transparent input spans the content viewport vertically, so
   target identity proves the point is web content without guessing Firefox's
   internal chrome offset. The host then
   physically clicks that already-attested input point to establish the
   compositor's keyboard focus before crossing from tablet to PS/2 input.
   Only that ordered click admits the key, wheel, and right-click frames. Each
   post-injection Marionette script waits at most
   twenty seconds for its event state within the probe's enclosing
   sixty-second deadline. Under TCG the guest can observe bounded repeats even
   though the host sends one acknowledged key-down/key-up command, so Firefox
   accepts one through four `x` characters and refuses zero, another
   character, or a fifth. It then requires pointer motion, input event,
   positive wheel event, document scroll, content context event, and its native
   `contentAreaContextMenu` `popupshown` state before emitting the intermediate
   marker. Only then does the host move into td-term and
   click; the final Firefox session requires `popuphidden` and closed popup
   state. Independently, the compositor emits one bounded marker only after
   the exact client whose painted content satisfied readiness selects and
   successfully repaints a non-null cursor image. Exact line parsers require
   every staged marker, a kernel record on a line's end aside, and the guest greeter cannot finish the input-enabled
   boot before the final atomic completion record. Other boots expose no QMP
   socket or Marionette input probe. td-term now supplies a bounded core
   data-device source: pointer drag selects and visibly inverts cells,
   `Control+Shift+C`
   offers three text MIME types, and a socket-backed SCM_RIGHTS regression
   receives the exact selected bytes and EOF without reopening the descriptor.
   After the menu closes, the host waits for td-term's keyboard-focus
   acknowledgement, injects `Control+L`, and physically types `Welcome`.
   td-term emits a bounded target marker only
   after a frame containing that exact word is visible; the marker carries the
   settled grid, row and column. The host converts those cells through the
   fixed workspace geometry, and drags the inclusive word. A second exact
   marker waits for the highlighted frame before the host injects the copy
   chord; it then waits for `TD-TERM-CLIPBOARD-READY bytes=7` evidence before
   returning focus to Firefox. Separate bounded content sessions arm and
   acknowledge that physical refocus. The clipboard stage's chrome session
   announces itself before the host injects `Control+L`, since opening it
   moves focus into the page. Its bounded focus wait may lapse at most twice,
   each time publishing an ordered exact retry marker from the same session.
   The host consumes them only while awaiting URL-bar arm, injecting at most
   two additional physical `Control+L` chords; a third lapse is terminal, and
   the input unit announces it so the host stops the boot. One continuous
   browser-chrome session then emits
   `TD-FIREFOX-CLIPBOARD-ARMED` only after the URL bar reports focused with its
   complete prior value selected, stays live while that gate admits physical
   `Control+V`, and emits
   `TD-FIREFOX-CLIPBOARD-OK` only when every nonempty event carries exact
   `Welcome` text and the URL bar contains one or more exact copies, bounded
   above by all paste events and below by events exposing exact data. This
   accounts for Firefox's asynchronous default action when an event exposes
   an empty `DataTransfer`. One guest-acknowledged retry is permitted only
   when the first command boundary exposes one through four empty events and
   leaves the selected URL unchanged; the two commands and at most eight total
   events are hard bounds, and any other nonempty text is fatal. Each command
   ends with a separate Shift tap, and the chrome listener must observe that
   ordered keyup before classifying its batch; no sleep substitutes for that
   boundary. td-term independently emits
   `TD-TERM-CLIPBOARD-SENT bytes=7` only after writing
   that exact proof payload to Firefox's supplied endpoint; closing the
   endpoint then delimits the transfer. Together these records prove the
   compositor's cross-client offer, Firefox's MIME receive and the supplied
   endpoint, not merely that td-term admitted its own source. No sleep stands
   in for an acknowledgement.
8. **a download reaching the explicitly granted directory — LANDED.** The
   authenticated guest-local HTTPS document exposes one fixed download link.
   A bounded content-context probe verifies its exact URL and filename, focuses
   it, and admits one real emulated Enter key only after publishing an arm
   marker. It accepts one through four trusted key events under TCG, suppresses
   every default action after the first, and requires exactly one trusted link
   activation. A following physical Shift keyup is the ordered command boundary,
   so delayed repeats are observed before success. The volatile Firefox
   profile selects its seeded `/home/td/Downloads` grant without a prompt.
   Outside the jail, a td-owned unprivileged probe then requires one stable
   regular inode at the corresponding `/var/home/NAME/Downloads` source,
   derived from the validated primary account:
   uid/gid 1000, no special or executable bits, no group/other write, one link,
   exact 23-byte size and fixture contents, unchanged path/descriptor identity,
   and no partial or duplicate proof name in a bounded directory scan. Only
   that probe emits `TD-FIREFOX-DOWNLOAD-OK bytes=23`, and the private
   input-stage record is written only after item 9. This proves Firefox's real
   HTTPS download path through the authenticated read-write grant; it does not
   claim a public-network download;
9. **the Settings portal, Request lifecycle and FileChooser succeeding —
   LANDED.** The separate uid-1000 direct-reply/directed-signal oracle in item
   6 proves Settings and Request routing. In the input-enabled system boot,
   Firefox's reviewed package environment forces GTK's portal backend with
   `GTK_USE_PORTAL=1`; this is also the supported ordinary launch policy, not
   an autotest-only preference. The portal validates Firefox's bounded native
   filter list and accepts its matching selected `All Files` current filter
   rather than falling back to a native GTK dialog.
   Firefox content first exposes a full-viewport focus control. One trusted
   primary click must focus the document and reach its one-shot refocus
   listeners. A fresh bounded, read-only Marionette session validates that
   persistent record and current Firefox focus before it closes. Only then may
   the host send physical `Control+O`, invoking Firefox's native Open File
   command without a DOM picker call or synthetic file assignment. The oracle
   accepts only the exact broker-derived Request path and a presentation
   record sized to the compositor's centred dialog client, 960x562 at
   (160,141) on the 1280x800 output. It captures that virtio display through
   QMP, requires that client rectangle, the chooser's
   background, panel and selected-row palette with bounded pixel counts, and
   recomputes the portal's FNV checksum from that exact client rectangle.
   Only then does it inject Enter. The root-owned input oracle waits for the
   portal service's next captured exact successful-completion line in its
   volatile bounded log before a fresh Marionette session polls the
   already-delivered navigation result; no stale line or outstanding
   automation input can race the native command. Firefox must load the exact
   `file:///home/td/Downloads/td-firefox-download.txt` URL as `text/plain` and
   expose exact `TD-FIREFOX-DOWNLOAD-V1\n` document text before the final
   FileChooser marker and private input-stage record. Item 10 alone promotes
   that record to the greeter's atomic input completion. The portal marker
   follows its private manager acknowledgement, keyboard enter, shm release
   and frame callback, so neither a D-Bus-only stub, a hidden/non-modal surface,
   synthetic DOM assignment nor a directed response that Firefox never
   consumed can pass;
10. **five minutes of navigation with no compositor or bus disconnect —
    LANDED.** After the physical-input and FileChooser proof, a separate
    root-owned unit waits for a private staging record; that record is not one
    the greeter accepts. The unit records Firefox's exact application-instance,
    main-process pid, and revalidated procfs start time for the `--marionette`
    token after requiring that process's installed no-new-privileges seccomp
    sandbox. A fresh authenticated bus connection records the broker GUID and
    enumerates the exact sorted set of unique connections whose broker-derived
    credentials carry `td.AppId="firefox"`, including each kernel pid. This
    identifies Firefox without assuming that its versioned remote-control bus
    name has one fixed spelling. The compositor readiness record carries a
    random generation for its own process. The unit then holds one Marionette
    session while alternating between two authenticated guest-local HTTPS
    documents every ten seconds.
    The first navigation occurs at time zero and the thirty-first no earlier
    than 300 seconds. Every navigation requires its exact URL and origin,
    HTTP-200 navigation entry, title, and fixed body marker; a failed or
    shortened sequence deletes the session and withholds success.
    Afterwards, all three records must be byte-for-byte unchanged. The bus
    GUID closes broker restart while unique names and pids close connection
    replacement. The compositor generation closes compositor restart, and its
    readiness answer is live-latched to the exact client which published it,
    so client teardown makes the second probe unavailable rather than
    replaying stale first-frame evidence. Only after all three continuity
    checks does the unit print
    `TD-FIREFOX-SOAK-OK minimum-seconds=300 navigations=31` and atomically
    replace the staging record with the completion the greeter accepts. The
    host QEMU oracle requires that exact line, a kernel record on its end
    aside. A fake-clock wire transcript
    permanently checks all 31 alternating commands, their IDs, content
    validations, ten-second schedule, five-minute floor, and cleanup without
    adding five minutes to the ordinary test suite. The real system boot
    remains the end-to-end timing and connection authority;
11. **blocked syscall probes still blocked in the outer app process, with no
    unrostered denial — LANDED.** A dedicated physical-input proof variant
    compiles audit into the target kernel and enables it only for this run. The
    helper described in §C executes all 19 blocked calls after td-jail installs
    its ordinary outer filter, then replaces itself with Firefox without
    changing pid or filter. The final root-owned unit queues an end barrier
    through the audit path after the complete physical-input workload and
    five-minute soak, then accepts only the bounded closed interval and exact
    `TD-FIREFOX-SECCOMP-OK probes=19` result described there. This proves the
    probes are blocked in the real outer application process and that every
    audited non-allow decision during the workload is one the compiled
    filter makes. The concurrent standalone boot-health probe's x32-write
    and
    i386-exit kills are excluded only under the exact identity, ABI, syscall,
    signal and action requirements in §C. They contribute no Firefox probe
    evidence; every other record still requires the assigned external
    Firefox UID. Missing Firefox probes cannot be replaced by these
    standalone records. An earlier wording asked for "zero EPERMs for syscalls outside the
    roster", which is vacuous: a deny list permits those calls. A false hit is
    instead a call wrongly placed *inside* the roster; audit cannot distinguish
    that policy mistake from an intended denial. Firefox completing the real
    workload is therefore the complementary liveness evidence, not a claim
    that audit can infer application intent. Roster misses remain invisible to
    this proof and are covered by §C's row-by-row construction and kernel
    configuration;
12. `kill -KILL` of stage 1 reaping the whole instance — **LANDED**, as
    td-jail's `--probe-kill-reaps`, on the unprivileged health leg beside
    the transition probe, and like that one it runs on every boot rather
    than only an autotest one. (The seccomp leg beside them does not: it is
    gated on a fixture staged only into the QEMU image.) It builds a real
    instance through the same `start_probe_instance` `--probe-transition`
    uses, so this is not a second, easier transition; stage 2 comes up as
    PID 1 with both §C liveness mechanisms armed and spawns a descendant
    inside the namespace; the driver SIGKILLs stage 1 and requires both
    host pids to stop executing — gone from `/proc`, or a zombie, which
    has exited and holds nothing but a pid-table entry — pinned by start
    time. The descendant is
    what makes it *the whole instance*: the driver never spawned it, and
    the only signal this probe sends goes to stage 1. It does resolve the
    descendant's host pid, by walking `/proc` for stage 2's child, because
    watching that pid leave is the measurement — the claim is about what
    this code does, not what it could do, since a process in an ancestor
    pid namespace with a matching uid can signal by host pid. The walk is
    the DRIVER's: stage 2 pivots in the mount namespace stage 1 created and
    shares, and `pivot_root(2)` re-roots every process in it, so stage 1's
    `/proc` shows the jail rather than the host once stage 2 has reported.
    Stage 1 forwards only stage 2's host pid and the namespace pid stage 2
    named.
    The driver spawns stage 1 rather than finding one so the kill is safe
    `Child::kill`; reaching a pid td-jail did not spawn would mean
    `kill(2)` with a real pid, and `UNSAFE.md` §9 pins that syscall to
    `-1`, so an outside-in probe would widen an audited syscall surface
    to test it. The probe now also creates a dedicated
    `td-jail-cleanup-<random>` application leaf through the production
    `ManagedCgroup` and detached `CgroupCleanup` path. The separate prefix
    preserves Firefox's one-active-instance rule. Stage 1 keeps the real
    watcher pipe across its descriptor sweep, attaches the blocked stage 2
    before releasing it, and passes the exact membership for stage 2 to read
    back. Before the kill, the driver twice requires stage 2 and its descendant
    to be the same live processes in that exact populated leaf. The watcher
    does not kill them: it waits for the liveness/PID-namespace teardown to
    empty the cgroup, then removes it. The marker is withheld until the driver
    observes that removal under a separate deadline. The source confinement
    regression pins the shared transition, attach-before-release,
    membership-readback, sole stage-1 kill, and final removal wait, while the
    every-boot target oracle is the kernel authority;
13. **audio PLAYING — LANDED.** The audit-off physical-input boot's first trusted
    Firefox key starts exactly one 440 Hz Web Audio oscillator, schedules 1.2
    seconds at quarter gain followed by 500 ms at 0.001 gain on its exact 48 kHz
    audio clock, and records completion and closure before the input probe
    succeeds. The sub-oracle-floor tail keeps cubeb producing past td-audio's
    negotiated working target and 170 ms HDA ring before stream destruction
    can discard an accepted tone tail. The working target is never negotiated
    below that selected ring. The guest schedule is not playback evidence.
    That boot alone replaces the host-silent QEMU backend with an exact 48 kHz
    stereo S16 WAV sink. That proof-only codec disables QEMU's emulated
    gain/mute mixer, so the measured level is the playback daemon's alone
    (§K.4, "The card's mixer"); the guest still crosses the emulated HDA
    PCM transport. After
    clean VM exit finalises the header, the host refuses a missing, nonregular,
    malformed or over-512-MiB capture, derives the live ceiling from the
    selected timeout plus margin, and refuses a timeout needing more than that
    absolute bound before launch.
    It streams across the bounded boot-time silence, retains only the bounded
    active span, requires 900–1300 ms, a meaningful peak, per-channel AC
    energy, and no internal below-floor run longer than 64 frames. It requires
    the median of each channel's overlapping 100 ms-window zero-crossing
    estimates inside the narrow 435–445 Hz physical output band, then
    independently correlates both channels with one shared-frequency sine over
    those windows. Each channel
    must retain mean correlation of at least 0.85, with no more than seven
    sub-0.9 windows in no more than two contiguous runs. Window-local phase
    therefore tolerates the measured bounded HDA startup and recovery regions
    without mistaking them for silence or requiring one phase across a device
    restart. Half-window overlap makes repeated boundary-aligned phase resets
    cross too many measured windows or runs; the shared frequency, energy,
    quiet-run and correlation checks still reject an unrelated or intermittent
    signal. The bounded fit admits the emulated HDA/WAV clock's measured rate
    difference. The guest evidence alone could pass with a dead audio transport
    and non-silence alone could pass on noise;
    requiring both ties
    Firefox's trusted Web Audio action through cubeb, the jailed Pulse socket,
    `td-audio`, ALSA, HDA and QEMU to the recorded waveform. Ordinary boots and
    the interactive runner retain the host-silent backend;
14. **unsupported portals unavailable — LANDED.** The same unprivileged live
    portal client uses `Properties.Get(interface, "version")` and `GetAll`
    for `ScreenCast`, `RemoteDesktop`, `Camera`, `Secret`, and `Print`. td
    deliberately answers each discovery call with one exact
    `org.freedesktop.DBus.Error.UnknownInterface` string; GLib's reference
    implementation commonly uses `InvalidArgs` for an unregistered
    properties interface, but clients treat either error as unavailable.
    The client also calls one real entry member on each interface and requires
    the exact `UnknownMethod` refusal. It accepts every error only from the
    unique sender that supplied the preceding exact Settings reply, and it
    byte-checks live portal introspection and requires all five interfaces to
    be absent. A method return, extra error argument, other sender, other
    error, missing reply, or transport failure prevents the marker and fails
    every validated QEMU boot. This proves the service reports those
    capability-bearing interfaces unavailable instead of handing an
    application a fake PipeWire, input-control, camera, secret, or print
    result.
Separately from those machine-checkable proof items, the landing review
reconciles the application-path unsafe rosters. The shipped sources and their
derived confinement inventories agree with all four entries: `td-jail` is
surface #9, `td-busd` is #10, `td-portal` is #12, and `td-audio` is #13. Their
confinement tests inventory the compiled source sets, scoped allowances,
syscall numbers, and each component's operation, flag, ancillary-data,
request, and production-caller bounds. The exact crate suites and strict
Clippy pass with those assertions; source review separately reconciles the raw
pointer provenance described by each entry. This adds no syscall or allowance
and therefore requires no roster amendment.

A screenshot alone is insufficient.

---

## I. Milestone ladder

Each row is one landing or a small family, leaving the tree green.

| # | lands | visible result |
|---|---|---|
| 1 | **kernel namespace/seccomp/cgroup config pins + QEMU readback** (§0) — **LANDED**; the functional `unshare` and filter calls subsequently landed with surface #9 at rungs 8 and 11 | none — but this is the gate on everything |
| 2 | `td-login exec-as` with credential readback — **LANDED** | none |
| 3 | **the §B.8 marker — LANDED**: the recipe-level mark, `payload_inputs` as a declared channel, taint propagation from the source pin, and the planning-time refusals — including the argv/template audit at `td-recipe-eval`'s production planning boundary for the otherwise-silent assertion. The channel is `{payload:NAME}` resolution plus `ro,noexec` binds, replacing the un-implementable "never staged at all"; the mark is `foreign` on the source pin, the derived recipe flag, the tool-channel refusal in both plan builders, and the computed `contains_payloads` answer with the recipe-graph closure query that reads it | none |
| 4 | the canonical manifest, its recipe-side generator/parser, short-name validation, and the typed permission keyfile with every rejection — **LANDED** | none |
| 5 | **first seed recipe — LANDED**: upstream's pinned static ripgrep release becomes an unshipped store package with an empty runtime, generated manifest, payload-only edge, compiled source digest, and native §B.3/§B.8 checks | none |
| 6 | **spec compiler — LANDED**: runtime resolution by full store path, fixed effective environment, typed grants/defaults and entry point; the manifest and spec are builder-authenticated, and the registered-store closure query proves the app→runtime collector edge | none |
| 7 | **image application index — LANDED**: typed launcher metadata, the builder-authenticated export, immutable resolver/launcher tables, `/etc/td-app.conf`, and the empty `/bin/<name>` farm through `real_root_steps` + `bin_farms()`; no application is selected until the jail lands | none |
| 8 | **`td-jail` crate + surface #9 skeleton + stage-1/stage-2 transition — LANDED**: one value-pinned `unshare(2)` wrapper, exact identity-map and fresh-namespace readback, a token-synchronized safe-`Command` transition to PID 1, post-exec zero-capability readback for the nonroot app identity, a build-host policy smoke test, and an authoritative target-kernel QEMU probe from the packed static binary; ordinary application launch still refuses | none |
| 9 | **mount transition — LANDED**: inherited-FD closure, a private compiled tmpfs root with individually read-only allowlisted device binds and immutable metadata, fresh devpts/shm/tmp/var-tmp, capability-v3 set/get readbacks, an exact ambient/inheritable `CAP_SYS_ADMIN` exec bridge, an empty/read-back bounding set, stage-2 procfs for its own PID namespace, pivot + old-root detach, mountinfo/device/mode/writability readbacks, and host plus target-kernel probes; application launch still refuses | none |
| 10 | **capability drop/readback + PID-1 reaper — LANDED**: ambient is explicitly cleared before effective/permitted/inheritable become empty, all five sets are read back zero, and a copied static internal helper leaves a zero-capability grandchild for PID 1's bounded `wait4(-1)` oracle; ordinary application launch still refuses | none |
| 11 | **const BPF assembler, standard filter, interpreter tests, build-host and target probes — LANDED**: stage 2 sets and reads back no-new-privileges, validates and installs the constant policy, requires `Seccomp: 2`, and its filtered PID-1 descendants inherit the same restriction; the non-shipped probe (compiled in the Debian build root against td glibc) is injected only into the disposable QEMU volume | none |
| 12 | **synthetic fixture application path — LANDED, then retired from the image interface**: the static `td-compositor` fixture personality, generated application package, empty runtime and host/QEMU regressions established the immutable registry, `/bin/td-jail-fixture` launch, namespace/mount/capability/seccomp/reaper path and first jailed pixels. Its executable remains in the compositor store output, and host confinement tests retain the application path, isolated loopback, writable grant, read-only roots and regular-file grant. The image has no fixture `/bin` name, registry row, service or launcher role. The running-kernel generic transition and seccomp probes remain; recursive read-only grant handling is now structural lower-level coverage because the build sandbox cannot construct a nested source mount. The image registry, supervised boot unit, compositor launcher and QEMU application evidence select Firefox instead | the first jailed-pixel scaffold remains lower-level coverage rather than the shipped application |
| 12a | **explicit development-host launch — LANDED**: `td-jail --host CONFIG APPLICATION [ARG...]` resolves the ordinary authenticated manifest/spec through a separately materialized physical package root, maps the caller to the fixed uid/gid 1000 jail identity, binds caller-owned Wayland and local td-busd sockets, preserves the target `/app` and `/usr` layout and the full namespace/mount/capability/seccomp transition, and refuses missing user-namespace or seccomp support. The ordinary rung-12 fixture is the recipe acceptance test; it asserts exactly one named diagnostic each for the unavailable aggregate cgroup caps and direct host-Wayland global filtering. Mapped downstream bus authentication and host forwarding remain §D work | host mode works, and says exactly what it could not enforce |
| 12b | **immutable typed filesystem grants — LANDED**: canonical source resolution and identity pinning, reserved alias refusal, deny-wins/overlap merging, separate recursive bind targets, nested-mount hardening and stage-1/stage-2 readback. Mutable per-user overrides remain a later lifecycle landing | a jailed app can open only a builder-authenticated explicitly granted host path |
| 12c | **typed memory/task policy — LANDED**: cgroup2 is mounted by PID 1; PID 1 and system services remain at the hierarchy root under cgroup v2's root exception while td-svc enables `memory`/`pids` top-down and delegates an empty user subtree; td-jail creates one direct per-instance leaf, writes and exactly reads `memory.high`, `memory.max`, `memory.swap.max` (equal to `memory.max`), `memory.oom.group=1`, and `pids.max`, moves blocked stage 2 before release, verifies membership, sets and reads equal hard/soft `RLIMIT_DATA`, reports `memory.events`/`memory.peak`, and removes the empty leaf. Omitted policy gets the documented finite baseline; partial or page-rounded policy is refused. Lower-level regressions pin the 48 MiB/64 MiB/32-task case; the live Firefox cgroup readback gates its QEMU evidence. `cpu-max` remains refused until the kernel bandwidth controller lands | application resource limits are effective rather than metadata |
| 12d | **application terminal/session containment — LANDED**: the argv0-selected launcher waits on a later-born stage 1; stage 1 binds its lifetime to that exact parent, then either preserves and reads back an existing no-terminal supervisor group or enters and reads back a new session with no controlling terminal. Only then may it resolve authority, register or create state. Parent death still tears down stage 1, stage 2 and the cgroup leaf. `devices=tty` remains refused until a fresh-terminal policy exists | the jail is not an ambient terminal member, and it does not escape a dedicated service stop scope |
| 12e | **typed CPU bandwidth policy — LANDED**: permission format 2 adds bounded `cpu-max=QUOTA PERIOD`; format 1 remains accepted and inherits a one-CPU baseline. The kernel pins fair-group scheduling and CFS bandwidth while keeping real-time group scheduling off; td-svc delegates `cpu` top-down; td-jail writes and exactly reads `cpu.max` and reports the bandwidth rows from `cpu.stat`. A lower-level fixture pins the 50% case; the live Firefox cap readback gates its QEMU evidence | aggregate CPU time is capped with the memory and task budgets |
| 12f | **typed shared-network policy — LANDED**: the authenticated `shared=network` permission selects the compiled namespace set without `CLONE_NEWNET`; stage 1 requires the network namespace inode to remain unchanged and skips the isolated-loopback ioctl. Omitted policy retains `CLONE_NEWNET`, exact changed-inode readback and the up-loopback oracle. The host fixture launches both its isolated defaults and a derived shared-network variant; the shipped Firefox policy selects shared networking. `/etc/resolv.conf` is supplied by selective immutable `/etc`; mediated network policy remains later work | a declared application can use td's network stack without weakening the default isolated path |
| 12g | **selective immutable `/etc` — LANDED**: a bounded tmpfs admits only the closed runtime configuration allowlist, synthesized passwd/group/host/NSS identity, one persisted per-application machine id, the pinned curl-rendered Mozilla CA bundle, and a read-only resolver bind only for declared shared networking. Stage 1 source-identity-checks every external file and recursively hardens selected runtime directories; stage 2 derives the exact tree from `/usr/etc`, checks synthesized contents, mount flags, nested mounts, PEM shape and write refusal. Host mode names fixture-owned CA and resolver inputs rather than borrowing ambient `/etc` | applications get libc/toolkit identity and trust data without seeing the host configuration |
| 12h | **dynamic Firefox jail runtime — LANDED**: the exact Firefox/Freedesktop 25.08 pair is the sole target policy allowed to carry `LD_LIBRARY_PATH=/app/lib:/app/lib/firefox`; token-gated stage 2 revalidates the value after privileged stage 1 installs the four immutable `/usr` aliases, then reads those aliases back. Every application receives and stage 2 requires writable mode-0700 `$XDG_CACHE_HOME/tmp`. In this pre-image increment, a source-built surrogate ran under Firefox's real compiled spec through the complete host jail and broker path while imported Firefox bytes remained inert | the Firefox package has an automated confinement/runtime preflight without a manual desktop session |
| 12i | **Firefox selected into the system image — LANDED**: the immutable application registry and a `/bin/firefox` launcher (since dropped, §A.0) pair the exact Firefox 154.0 package with Freedesktop 25.08 (since §W.9's cutover, Firefox's declaration with its Flathub refs). The supervised service owns the one instance, started on request or under the oracle's token since §W.9's cutover; the compositor menu activates its observed mapped surface and never starts another jail. td-authd now execs td-jail under the name, and a by-name launch from any other account is refused (§A.0). No global single-instance lock has landed. Headless QEMU accepts an exact marker only after a surface asserting `org.mozilla.firefox` commits a buffer successfully painted to the framebuffer and an independent probe sees a live Firefox jail with its cgroup limits. Mutable Firefox state remains independent of deployment-health authority | **first real Firefox frame without manual testing** |
| 12j | **application timezone in the mount plan — LANDED**: the launch reads a bounded IANA zone name from the system's `/etc/timezone`, resolves the runtime's own compiled zone for it under `usr/share/zoneinfo`, pins it by identity, and read-only binds it at `/etc/localtime`, which glibc reads whenever `TZ` is unset. Resolution follows symlinks because a zoneinfo tree is made of them, and bounds where one may land: the canonical target and the zoneinfo root both stay inside the runtime. `TZif` magic is checked before the bind and again by stage 2 on the bound file, together with containment and the bound inode being the runtime's own file for the named zone. Unset is not a zone: with nothing named the runtime is never asked and nothing is bound, so a minimal runtime is unaffected; a named zone must be answerable and `UTC` is not special about it, and a malformed name refuses outright. Host mode reads no zone, its inputs being fixture-owned. Installation may seed the name as described in rung 12k; an unconfigured image keeps the unset path | a jailed application reads the operator's zone |
| 12k | **installer zone writer — LANDED**: optional `td-install volume --timezone` seeds `/var/lib/td/timezone`, exposed through the reviewed optional `MUTABLE_ETC` link at `/etc/timezone`. First boot leaves the choice or absence intact. Static mail and news use a data-only runtime carrying source-built timezone files. A named operation to change the zone after installation remains pending | the operator can choose a zone, and it survives a deployment |
| 13 | `td-busd` codec, auth, surface #10 | none |
| 14 | names, routing, match rules, descriptor passing | none |
| 15 | per-app policy, lineage identity, in-jail activation | none |
| 16 | **`td-portal` static service, Settings and Request core LANDED**: broker activation, immutable two-namespace/eleven-key policy, version-1 `ReadAll`/`Read`/Properties, a 64-entry caller-owned handle table, owner departure cleanup, and Background v1's exact response-2 denial. QEMU proves the Settings direct reply and a pre-subscribed method-reply/directed-`Response` sequence. Session machinery is staged but no public interface creates one; Account remains behind consent UI | GTK's Settings call has a real routed answer and portal handle routing is live without inventing background permission |
| 17 | Wayland A: `set_window_geometry`, decoration manager, ARGB golden, single-pixel-buffer; **E2's GDK, llvmpipe, and Firefox presentation answers are recorded in §F and `td-compositor/DESIGN.md`** | none |
| 18 | Wayland B: `wl_subcompositor` — **LANDED** | a compound window renders and receives input in client-defined subsurface order, with synchronized frames applied on the parent commit |
| 19 | Wayland C: `xdg_positioner`/`xdg_popup`, click-outside dismissal and edge constraint solving LANDED | a menu appears where its client asked, takes the keyboard while it is up, closes when the operator presses outside it, and is flipped, slid or resized clear of an output edge as its positioner permits |
| 20 | **clipboard producer and cross-client paste LANDED**: data-device v3 selection forwards a focus-scoped MIME offer and one bounded descriptor to its source. td-term adds visible pointer selection, bounded UTF-8 extraction, `Control+Shift+C`, three text MIME offers, exact endpoint ownership, eight-source/sync/offer ceilings and a four-entry nonblocking handoff whose five-second destination deadline restores prior status. The image oracle physically types `Welcome`, waits until its exact rendered cells are attested, selects them, waits for exact seven-byte source admission, then requires both td-term's exact-payload transfer record and Firefox's browser-chrome observation; client cursors landed separately (`1c4b7f88`) | a real terminal selection reaches Firefox through core Wayland clipboard without manual testing |
| 21 | **xdg-foreign + private portal manager centred/modal presentation LANDED**; the dialog leaves tiling, retains its workspace home, stacks over application popups, captures keyboard/pointer input with owed-release preservation, and unwinds newest-first. A D-Bus dialog consumer remains | compositor-tested modal portal presentation without manual inspection |
| 22 | **FileChooser `OpenFile`, modal surface and Firefox image oracle LANDED**: the bounded directory, filter, selection, URI and PSF2 pixel core is joined to asynchronous broker-authenticated D-Bus Request routing and the private Wayland manager. A host peer reads the real shm pixels, supplies the exact keymap, drives a protocol-level selection and checks the directed guest URI. The system boot additionally makes Firefox issue the call, hashes the captured centred modal pixels, selects physically, and validates the returned file bytes in content. Save, Documents, Screenshot and Notification remain absent; `OpenURI` has since landed (§E row 4) | a real modal chooser completes from Firefox without manual inspection |
| 23 | **a pinned small GTK application as a seed package** | **first foreign-toolkit window** |
| 24 | runtime compatibility sweep; the launcher table is read from the image | none |
| 24a | **dedicated audio service identity — LANDED**: the immutable account table carries locked, non-login `audio` uid/gid 994, and the seat assignment receives both the distinct graphical and audio identities. It creates and reads back `/run/td-audio` as audio-owned mode 0755 while retaining `/run/user/1000` as tester-owned mode 0700. Sound-device ownership and the service-only `td-login` credential class wait for the first ALSA backend, because no daemon starts in this precursor and the current kernel intentionally creates no `/dev/snd` nodes | the privilege and socket-directory boundary exists before an adversarial audio parser does |
| 25 | **`td-audio` crate + surface #13 — LANDED**: the direct ALSA PCM back end is driven by a deterministic tone fixture. The surface number was written as `#11` when the audio reversal reached this ladder; `#11` was already `td-profiler` then and `td-portal` has since taken `#12` | the hardware-facing PCM path and its headless signal oracle exist without a browser or jail |
| 26 | **`td-audio` PulseAudio protocol and daemon — LANDED**: frames, tagstruct codec, the captured command table, session state machine and daemon serve `/run/td-audio/native`; `getsockopt(2)`/`SO_PEERCRED` joins surface #13. Permanent fixtures replay the captured schemas, mix two socket clients, and prove exact PCM through the session state machine. A one-time libpulse 16.1 run established compatibility; rung 26a selects the daemon into the image and rung 27h carries the Firefox-to-WAV proof | captured Pulse traffic plays through the bounded daemon and mixer without making the one-time host libpulse run a permanent gate |
| 26a | **system and jail audio integration — LANDED**: `td-login` has an exact service-only credential path for the locked audio account; `td-seatd` assigns only ALSA playback PCMs to it; and td-svc starts the daemon after seat setup, probes its live socket as that identity, and orders Firefox behind that result. Every daemon start repeats the bounded playback-node assignment before dropping privilege, so a device that appeared after the seat oneshot is covered. Firefox's compiled `sockets=pulseaudio` policy derives the exact server/config environment. td-jail validates the owned server runtime and endpoint, then bind-mounts the stable directory read-only behind the private `/run/flatpak/pulse/native` alias. Replacement of a stale socket after a supervised daemon restart is therefore visible to existing clients instead of leaving their jail pinned to the dead inode; a missing mandatory runtime or endpoint still refuses launch rather than silently dropping the grant. Normal-system and interactive QEMU plans attach one explicit HDA codec to a host-silent backend; rung 27h changes only the deterministic physical-input boot to a bounded WAV capture | the system image can start Firefox against its mediated audio server without exposing ALSA devices to the browser |
| 27 | **Firefox policy, first-window and deterministic offline-content image proof — LANDED**; browser-scale compositor admission bounds retained shm resources, copied surface bytes, output-relative commits, synchronized caches, callbacks and deferred releases without raising the 512-object ceiling. The initial proof selected a fresh volatile automation profile and fixed local document, then accepted only an app-id-matched buffer with the bounded exact background-pixel region after a comparison render attributed both colors in the successfully rendered output to that same surface, a process with Firefox's exact `-contentproc` argv token revalidated in the same cgroup, and a validated per-client high-water record. Rung 27a retains that authority and replaces the local-file transport with verified HTTPS. The profile uses Mozilla's test-only pre-onboarding bypass and is never selected on an ordinary boot. The broader §H workload remains the authority for later tuning | Firefox starts, creates its content-role process and paints deterministic content without manual inspection |
| 27a | **Firefox HTTPS/NSS image proof — LANDED**; td-net's rustls `td-test-https` applet supplies a guest-local TLS origin. The exact autotest boot brings up loopback without waiting for DHCP, then mints an ephemeral CA and localhost leaf under `/run`; td-jail's own exact boot-token gate admits only the complete root-owned mode-0444 CA and exact Firefox `Certificates.Install` policy pair, binds them into the immutable synthetic `/etc`, and Firefox imports that CA into its fresh test profile. The independently chain-verified origin serves the sentinel document, and the existing same-cgroup, resource and framebuffer attribution gates emit `TD-FIREFOX-HTTPS-CONTENT-READY` only after Firefox paints it. Ordinary boots have no fixture CA, policy, profile or origin. The loopback-only test listener and the autotest token are supported only inside the pinned NIC-less or inbound-unreachable QEMU harness, never on a physical/attached autotest boot | Firefox's NSS and TLS path accepts a verified certificate and paints an HTTPS page without manual inspection |
| 27b | **Firefox renderer and nested-sandbox image proof — LANDED**; only the volatile QEMU profile enables Firefox's loopback-only Marionette server and privileged system access. A bounded protocol client runs one fixed browser-context script, validates Firefox's own `Troubleshoot.snapshot()` Wayland, Software WebRender and fallback level-6 sandbox facts, then maps Firefox's namespace-PID role report back to revalidated members of its active cgroup. Every reported live role must show no-new-privileges, seccomp mode 2 and at least two stacked filters; content and one RDD or typed media-utility role are mandatory, and the socket role follows the release and interface rule in §C while the separate GPU role is conditional on Firefox creating it under Software WebRender. The independent `TD-FIREFOX-SUPPORT-READY` line is mandatory boot evidence; ordinary launches expose no remote-control listener | Firefox's own renderer and inner process sandboxes are proved without manual `about:support` inspection |
| 27c | **Firefox physical-input image proof — LANDED**; the first system boot uses a bounded private QMP controller, the already enumerated virtio tablet, and the PC machine's PS/2 keyboard, while staged Firefox content/chrome probes and a compositor-owned cursor marker independently attest the semantic results. Because host QMP acknowledgements do not order those separate guest devices, the host sends one tablet position, waits for Firefox's compositor-observed cursor, sends a second in-window position, and withholds the key until a bounded content stage observes a trusted motion event targeting the test input in that second position's fixed surface-local X band plus document and input focus. The proof-only transparent input spans the content viewport vertically, so its target identity proves the point is web content without guessing Firefox's internal chrome offset. It then physically clicks that attested input point to establish compositor keyboard focus before typing. The remaining handshake proves typing, scrolling, native right-click menu opening, outside-click dismissal, and a painted Firefox cursor without sleeps or manual observation. The test page retains the authenticated magenta/lime framebuffer sentinel and adds only that fixed input, scroll extent, and cursor style | the supported Firefox path accepts real emulated input end to end; rung 27d extends the same handshake across clipboard paste |
| 27d | **Firefox clipboard image proof — LANDED**; after the physical menu proof, the same marker-driven QMP controller waits for td-term's focus acknowledgement, clears its prompt, physically types `Welcome`, and waits until td-term attests the visible word's settled live grid and cell coordinates. It drags those exact cells, waits for a second marker proving the highlighted frame is visible, injects the terminal-owned copy chord, waits for `TD-TERM-CLIPBOARD-READY bytes=7`, then focuses Firefox and, once the clipboard stage's own browser-chrome session announces that it is open, injects `Control+L`. If the URL bar has not taken focus within one bounded wait, that session publishes an ordered exact retry marker and waits again; the host consumes them only while awaiting URL-bar arm and injects at most two additional physical `Control+L` chords; a third lapse is terminal, and the input unit announces it. One continuous bounded privileged browser-chrome session emits `TD-FIREFOX-CLIPBOARD-ARMED` only after the URL bar reports focused with its old value selected, then remains live while that gate admits physical `Control+V`. A second paste command is admitted by one exact retry marker only when the first boundary exposes no nonempty paste data and leaves that URL unchanged. Firefox may expose an empty `DataTransfer` while its default action consumes the asynchronous Wayland transfer, so the final gate accounts delayed insertions through the URL value: every nonempty event must be exact `Welcome`, the URL must be one or more exact `Welcome` copies no greater than the paste-event count, and an event that exposes exact data must have a corresponding final copy. The two paste commands plus eight total events are hard bounds. A separate Shift tap ends each paste command, and Firefox must observe its ordered keyup before classifying its batch, so success cannot precede an unobserved chord. The input unit completes only after that browser record and td-term's exact-payload transfer record. The proof-only terminal scan, markers and repeat suppression require the exact input-test boot token. Unit tests pin all QMP commands and marker gates; the full-system QEMU boot is the end-to-end authority | core selection crosses from td-term to Firefox without manual testing |
| 27e | **Firefox download image proof — LANDED**; the authenticated local HTTPS page carries one fixed fixture link. After the clipboard proof, Firefox content focuses and validates that link before admitting a real emulated Enter key. A td-owned probe outside the jail accepts completion only after the exact 23-byte regular file is stable at the uid-1000 source of Firefox's `/home/td/Downloads` grant, with bounded mode, link, identity and duplicate/partial checks. The same trusted input-stage record follows the download and FileChooser markers, so neither a synthetic DOM click nor a stale file can pass; rung 27j owns final greeter completion | Firefox writes a verified HTTPS download through its declared persistent grant without manual testing |
| 27f | **Firefox FileChooser image proof — LANDED**; after the independent download validation, Firefox content exposes a full-viewport focus control and a trusted physical click focuses the browser. A fresh bounded read-only probe validates that persistent click record and current focus, then the host sends physical `Control+O` to invoke Firefox's native Open File command without a DOM picker call or synthetic assignment. The host accepts one exact portal presentation record, validates the centred 960x562 chooser palette and selected row in a bounded 1280x800 PPM, and recomputes the announced client-buffer checksum from those displayed pixels before injecting Enter to select the file. Firefox must then load the exact granted `file:` URL as plain text with the fixture's exact contents before the private input-stage record. Ordinary boots expose none of the Marionette, QMP or fixture-page machinery | Firefox's broker-authenticated portal request, modal presentation, physical selection and directed result complete without manual testing |
| 27g | **Firefox public-network image proof — LANDED**; the interactive runner replaces its explicit NIC absence with an explicit QEMU user-mode NIC and no host-to-guest forwarding. Guest-initiated SLIRP traffic can reach the operator host, LAN and public network. The operator-run network oracle retains td-netd DHCP/DNS/TCP and Git HTTPS evidence, then requires the jailed Firefox to navigate to the same public host, complete a verified HTTPS 200 document load and validate the final content origin/body inside one 60-second bounded Marionette session. The trusted evidence unit checks and prints one exact marker before its atomic completion, and the host accepts only that line. The system oracle's boots carry the same NIC since §W.9's cutover, to fetch the applications from the host's feed; public reachability is still not evidence there and is deliberately not a build gate | ordinary interactive Firefox can browse, and the same path has a repeatable non-manual public HTTPS check |
| 27h | **Firefox Web Audio image proof — LANDED**; the deterministic audit-off physical-input boot uses its first trusted key to start one 440 Hz oscillator in Firefox, schedules 1.2 seconds at quarter gain plus a 500 ms 0.001-gain tail on the same audio clock, then closes the context after the oscillator ends and a bounded downstream-drain interval. The QEMU runs exposed cubeb's real 48 kHz stereo FLOAT32 stream, its 50 ms working target against a larger HDA ring, the built-in test loopback taking card 0 ahead of HDA, and TCG audio-clock progress that can outrun the frames cubeb delivers to HDA. `td-audio` now converts that one same-rate/channel shape into its fixed S16 mixer with saturating samples, negotiated-byte grants/indexes, one wire-frame-bounded scratch per connection and partial-frame refusal; default selection excludes the exact `snd-aloop` PCM while preserving explicit card/device access to it. The negotiated working target is raised to at least the selected device ring plus one transfer period, retaining bounded software refill headroom behind the initially primed ring. Pulse-compatible prebuffering, idle-output suppression and whole-period ALSA-ring priming keep continuous client frames contiguous instead of starting HDA on an empty period; moving the last private-queue frame into a live device ring is not an underflow; each stream rearms only if the shared playhead reaches its exhausted accepted endpoint before a refill extends it. `TRIGGER`, `DRAIN`, bounded shutdown, an initial completed prebuffer gate, a below-period target watermark, or an explicit zero prebuffer may release a complete shorter tail. The scheduled sub-oracle-floor tail and delayed close keep cubeb alive past the bounded downstream queues; that guest schedule is not evidence, and the host WAV duration and waveform checks remain authoritative. The selected HDA device writes through a private 48 kHz stereo S16 QEMU WAV backend. The proof-only codec disables QEMU's emulated gain/mute mixer, so the measured level is `td-audio`'s alone, but retains the HDA PCM transport under test. QEMU writes silence for the whole bounded boot, so the host derives a live file ceiling from the selected timeout plus margin within an absolute 768 MiB bound, raised from 512 MiB to 640 MiB when the since-removed Claude Code terminal oracle lengthened the timeout and to 768 MiB when the applications' fetch did, and refuses a larger timeout before launch. The post-exit oracle streams that file through a fixed buffer, retains only the bounded active span, validates the canonical header, 900–1300 ms duration, peak and per-channel AC energy, no internal below-floor run over 64 frames, the median of each channel's overlapping 100 ms-window zero-crossing estimates inside 435–445 Hz, and both channels' mean correlation of at least 0.85 with one shared-frequency sine over those windows. No channel may have more than seven sub-0.9 windows or two contiguous transient runs. Window-local phase therefore tolerates the measured bounded HDA startup and recovery regions; half-window overlap makes repeated boundary-aligned phase resets cross too many measured windows or runs, so the combined checks reject silence, noise, an intermittent signal or an unrelated tone. The authoritative rung-27h landing run measured 1,174 ms active at fitted 440.00 Hz, 440.08/440.08 Hz median zero-crossing estimates, 5,792.4/5,792.4 AC RMS, 0.9990/0.9990 mean correlation, and no sub-0.9 transient window or run in either channel. That AC RMS is now the unity baseline: since the audio-control rung the boot first presses volume-down four times through the guest's PS/2 keyboard, each only after the compositor's `wayland: TD-VOLUME level=N muted=no` line for the step before it, failing at once on `TD-VOLUME unavailable` or an off-grid line and naming the step after 12 s, and requires each channel's AC RMS within 8% of 5,792.4 × 0.8³ = 2,965.7, the level td-audio's cubic gain plays at 80%. Diagnostic failures report the exact active span, count above the sample floor and longest internal quiet run. Unit regressions reject malformed input, silence, DC with a negligible tone, a missing channel, a long quiet interval, repeated phase resets, a short tone, an overlong tone and low or high off-band frequencies, accept bounded phase-reset and clock-stretch fixtures, pin the exact float conversion, accounting, refill-before-endpoint continuity, device-ring-plus-period target floor, prebuffer/start continuity, mixed HDA/loopback selection and audio-clock tail, and pin the exact QEMU argv including comma-safe capture paths. The dedicated seccomp-audit variant repeats the real input/soak workload against a host-silent backend; other system boots and the interactive runner remain host-silent | Firefox Web Audio crosses cubeb, the jail's Pulse alias, `td-audio`, ALSA and emulated HDA into a machine-checked waveform without manual listening |
| 27i | **unsupported portal discovery proof — LANDED**; the live uid-1000 portal client asks the version property and `GetAll` for `ScreenCast`, `RemoteDesktop`, `Camera`, `Secret`, and `Print`, calls one real entry member on each, and accepts only complete exact error replies from the activated service's unique sender. Live introspection must omit every interface, and QEMU requires a distinct trusted service-prefixed marker after the whole sequence | unsupported capture, remote-control, camera, secret, and print capabilities fail closed rather than appearing to succeed |
| 27j | **Firefox five-minute connection soak — LANDED**; one Marionette session alternates 31 exact guest-local HTTPS navigations at ten-second boundaries through at least 300 seconds. Before/after equality pins Firefox's application instance, pid and procfs start time; the bus GUID plus its exact broker-authenticated Firefox connection/pid set; and the compositor generation. Its live-latched readiness answer separately proves the publishing Wayland client did not depart. Only the final unit can publish the greeter's completion, and QEMU requires its exact soak line | browser, bus and compositor connections survive a bounded real navigation workload without manual observation |
| 27k | **Firefox outer-seccomp denial audit — LANDED**; a dedicated physical-input variant alone enables the target kernel audit path and asks the standard outer filter to log non-allow decisions without changing their actions. A root-owned, executable-only bind of the existing non-shipped helper makes all 19 blocked calls under that installed filter, then replaces itself with Firefox in the same pid. After the full input workload and five-minute soak, a bounded root parser requires every helper denial, rejects loss, suppression, malformed ABI/uid/action data and any unrostered denial, and emits one exact host-required result. The variant retains all real input, browser, bus and compositor continuity evidence but uses the host-silent audio backend because kernel audit work measurably perturbs the separate TCG HDA waveform oracle | the shipped Firefox path proves its outer deny filter blocks the rostered probes while completing its real workload without an unrostered denial |
| 28 | **Firefox proof closure — LANDED**; §H's every-boot kill-reaps leg now creates a dedicated application cgroup through the production detached watcher, proves stage 2 and its descendant occupy it before killing only stage 1, and accepts only after PID-namespace teardown empties the leaf and the watcher removes it. The previously deferred real target-kernel `mount(2)` refusal is supplied by the landed 19-call outer-filter audit. `AGENTS.md` names the source graph, host control plane, and marked foreign payload as three distinct trust zones. The complete shipped source and confinement regressions were reconciled against application-path `UNSAFE.md` surfaces #9 (`td-jail`), #10 (`td-busd`), #12 (`td-portal`), and #13 (`td-audio`); their syscall, operation, flag, ancillary-data, pointer-provenance, and scoped-allow rosters remain exact and require no roster amendment | **Firefox portals, isolation, soak and sound are all proved without manual testing** |
| 29 | **native clock in local time — LANDED**: the bar snapshots rung 12k's saved name and source-built TZif v2/v3 data, including future DST recurrence. Absence stays UTC; invalid or unsupported data displays `CLOCK ?`. `td-compositor/DESIGN.md` owns bounds, session lifetime and tests | the bar shows local civil time with the actual UTC offset |
| 30 | **fresh-terminal grant — LANDED** in the jail; `devices=tty` parses and is honoured. Stage 1 requires one pseudo-terminal slave on its own stdio, issues a single non-stealing `TIOCSCTTY` from the session the bootstrap proved, and reads the terminal back from procfs before any registration, namespace or cgroup; stage 2 re-proves the same device on its stdout before mounting, binds `/dev/tty`, and gives the entry three clones; `TERM` forwards under a closed grammar beside `TERMINFO`, with the one matching description bound; td-term `--command` is the producer of such terminals. Unit tests and confinement pins cover the grammar, the wire format, the procfs decoding, the devpts identity and the order; rung 31's boot oracle proves the acquisition end to end | a terminal application runs in the jail with a terminal of its own, and never the operator's |
| 31 | **terminal applications — LANDED**: `mail` (td-mail) and `news` (td-news) are source-built static packages on the data-only `static-runtime`, root-supervised launches from their cards (§A.0, §W.7), and two td-svc units (since run at boot only on an oracle's, §W.7) that ran each as td-term's `--command` (until rung 36 moved both into td-ui windows) in a window of its own after the first terminal, on the second workspace, which the control channel makes active before they start and leaves for the shell's once both are decided, so that the first workspace stays the shell's and Firefox's, never restarted by the supervisor; a user-level relaunch is §W.7. td-firstboot provisions each a first human-editable configuration once under the login user's `.config`, exposed through an application-scoped grant. Each package carries its binary's debug companion and, at the root of that debug tree, the assembly marker, so the profiler's object index finds under this source-built root what it requires. Under the autotest token the evidence units, which require their window, print `TD-MAIL-RUNNING` and `TD-NEWS-RUNNING` only after td-jail finds the client itself, by the program its entry runs as, still in the instance five seconds past the window's readiness, and `TD-APPLICATIONS-PLACED` once the compositor's report shows the first workspace active, no workspace occupied but the first and the applications', and the shell's window alone on the first; the boot oracle requires all three. Neither holds a bus name; §D names the residual | the machine boots to mail and news beside the shell, each in a jail on a terminal td-term made for it (since only on an oracle's boot; the session starts them, §W.7) |
| 32 | **a second bus-holding application's peer attribution — LANDED** in the broker, in two halves. A jailed or unproved caller is told no host pid, about itself or the broker: `GetConnectionUnixProcessID` answers `UnixProcessIdUnknown` and `GetConnectionCredentials` carries the uid without `ProcessID`, and only a caller the lineage walk proved unconfined gets one. Queued descriptors are charged to the admission key HOLDING them beside the bus's ceiling, in two counts per key with a quarter of it each: the sender's freight count until every recipient is charged, each recipient's queued count once a frame is queued to it, apart so a stall on one of a key's connections does not refuse its siblings. A recipient key at its queued share costs the sender a `LimitsExceeded` reply and nobody a connection; a sender key at its freight share is refused; only the ceiling, which one key's two counts cannot reach, relieves a holder. Both halves have tests that drive them through the broker. The roster tripwire stayed at one bus-holding application until the entry that lifted it, web's link intake, brought the first two-application boot oracle, `web-link-evidence` (§E row 4) | a second bus-holding application shares the broker without reading a host pid through it, and without starving the first of descriptors |
| 33 | **Claude Code — shipped, then removed.** It was the fourth shipped application and the first foreign-payload terminal program, UID 65539, on Firefox's runtime under the `devices=tty` grant, with its own boot oracle; it has left td by the user's decision, with its recipe, release stream, shell launch and oracle. Its oracle's findings stay: the jail keys the `/usr` aliases on the runtime rather than on Firefox's package library path; the boot emulates `Nehalem` because `qemu64` lacks the x86-64-v2 baseline a modern payload assumes; and the jail's post-exit read of an already-reaped cgroup leaf is `None`, not a failed launch. An install enrolled while it shipped keeps its 65539 reservation (§W.9, "Removed: Claude Code") | no shipped application holds the `devices=tty` grant; the grant and its stage-1 acquisition remain, unit-tested, for the next terminal application |
| 34 | **the admitted caller's working directory**: stage 1 maps its own directory through a declared filesystem grant and passes the bounded canonical result to stage 2, which starts there or falls back to `/` if it cannot enter it. The private-UID cutover makes the stock root authority the supported launcher; it starts from `/` and does not forward an operator's working directory. Direct human-UID application launch is refused. A later typed launch request must carry an admitted working directory to restore that operator flow. The jail's existing grant mapping and argv/refusal tests remain applicable to admitted callers | an admitted caller's directory is retained only inside its declared grant; stock launches currently start at `/` |
| 35 | **news in a td-ui window — LANDED** (§W.8, "Reworked"): td-ui gains the cell screen, a grid of styled cells presented as a plain toplevel that polls the program's handler each turn, and td-news's views draw on it whole; its terminal layer and UNSAFE.md §18 surface are gone, the crate forbids `unsafe`, the recipe is a static PIE Cargo build over the toolkit, the `news` package drops `devices=tty`, and the `[news]` unit launches it direct and is ready when the compositor's layout names its toplevel. Mail follows in its own increment. Reworked again (§W.8, "Reworked again"): for news the toolkit's lists and td-editor's read-only document pane in the widget window replace the cell screen, since deleted (`td-ui/DESIGN.md`, increment 13), and the recipe stages `td-editor` beside `td-ui` | one of the two source-built applications no longer needs a terminal, a pty grant or td-term to exist |
| 36 | **mail in a td-ui window — LANDED** (§W.8, "Reworked"): td-mail's views keep their cursor-and-attribute writer over the window's cell screen, so they move untouched; its terminal layer and UNSAFE.md §17 are gone and the crate forbids `unsafe`; the recipe is a static PIE Cargo build over the toolkit, the `mail` package drops `devices=tty`, and the `[mail]` unit launches it direct with the anchored layout probe. The direct-rustc local-source ladder keeps one user, td-install-qemu-test. Reworked again (§W.8, "Reworked again"): for mail too the toolkit's lists and td-editor's read-only document pane in the widget window replace the cell screen, since deleted, and the recipe stages `td-editor` beside `td-ui`; composing is in an editable pane in the same window (§W.8, "Composing in place"), so the package ships no editor | neither source-built application needs a terminal, a pty grant or td-term to exist; no shipped application holds the terminal grant, and §W.7's relaunch is a window request |
| 37 | **web, td's own browser — LANDED** (td-web/DESIGN.md §3): `web` (td-web) is a source-built static package on the data-only `static-runtime`, like mail and news, but a service-account application, `tda65540`, UID 65540, with no `/bin` name: its launcher card starts the `[web]` unit, which an oracle's boot alone starts unasked. A service-account jail takes the fetch socket only from its own runtime directory, so `[web-fetch]` runs td-fetchd as that account at `/run/user/65540/td-fetch/socket`, and `[web]` requires it. Its permissions are `sockets=wayland;fetch` and resource limits: no network, filesystem grant or terminal, and no bus name (since the link intake, the `org.td.web.*` suffix grant and its manifest's `WEB_LINKS_FROM=portal`, through which §E row 4 hands it a link a caller asked td-web for). It keeps the standard seccomp program (since given an allowlist of its own, "Per-application allowlists") and has no boot oracle yet (since `[web-evidence]` prints `TD-WEB-RUNNING`, asked as `tda65540`, which the system boot requires) | the session opens td-web from its card, in a jail of its own account with a fetch service of its own |

**Of the two reversals this ladder used to omit entirely, timezone now
has a rung and accessibility still does not.** §O made timezone support
("must be addressed", 17) and accessibility ("wanted", 13) required
while §G specified UTC-only and `GTK_A11Y=none`, and neither had a rung,
an interface, or an acceptance test — which is how a required thing
quietly becomes a permanent one. Naming them here is what stopped the
ladder reading as the whole plan.

Timezone was described here as "a TZif input plus `/etc/localtime` in
the mount plan", and the mount-plan half is rung 12j. The **input** half
turned out not to be a td input at all: §O's own answer reads the
*runtime's* zoneinfo. The application mount plan carries the zone NAME
and binds the runtime's compiled file. Separately, the installer has
an approved IANA `tzdata` source recipe compiled with td's existing
imported Debian glibc `zic`; its data ships in the native-system image through
`/etc/zoneinfo`, not as an application runtime input. What remains is
the writer for that name and td's own clock, which are rungs 12k and 29
rather than an unscheduled gap.
Accessibility is unchanged: it belongs **after** M28 and before "daily
usable", it is §S's second-bus landing, and it is not small.

**Rungs 25 and 26 are the audio reversal arriving in the plan**, and
they were missing from an earlier version of this ladder — which is how
the document came to say audio was required in §K and unavailable in
§G and §H at the same time. They sit *before* Firefox rather than after
it deliberately: Firefox with no sound is a Firefox that half the
proof items cannot be written for, and the ALSA half (rung 25) is
testable with no browser, no jail and no protocol, which makes it the
cheapest place to find out that the pinned kernel's sound pins are
wrong. Splitting the crate's own landing from its protocol landing is
the same instinct as splitting `td-jail`'s skeleton from its mount
plan: the surface amendment gets reviewed on its own diff.

**The ladder has no GPU rung, and premise 6 says GPU is required.**
Stated plainly because the two read as a contradiction and are not quite
one. Every rung above delivers against td's **software** compositor: M12
is jailed pixels through `wl_shm`, M28 is a Firefox Software WebRender window
presented through runtime shm and blitted by td's CPU renderer. The runtime's
llvmpipe-over-shm path is available separately for EGL applications. Nothing
here does modeset, dmabuf import or direct scanout.

That is deliberate, and the reconciliation has three parts:

1. **GPU is a `ui-rolling` track, not an application-layer one.** DRM/KMS output,
   `zwp_linux_dmabuf_v1` and buffer leases are compositor work
   (§M), owned by whoever owns `td-compositor`. Putting them on this
   ladder would make the app tier wait on the display stack for
   something the app tier does not need in order to be correct — a
   sandboxed browser that renders in software is a *slow* success, not a
   failure, and it is the milestone that proves the whole model.
2. **What this ladder owes the GPU track is the seams, and they are
   cheap now and expensive later.** §M's table is the list, and three of
   its rows must land *within* the rungs above or M28 has to be
   partly rebuilt: the buffer abstraction (so `ShmSnapshot` is a variant
   rather than the only shape), the `OutputBackend` split with `paint`
   defined as *submit*, and per-buffer-type resource accounting — which
   §P's caps must be written against from the start, since counting CPU
   bytes is the wrong unit the moment a buffer lives on a card. Add them
   to rungs 17 and 27 rather than to a rung of their own.
3. **The premise is about the destination, not the order.** "Required,
   not eventual" was the maintainer's answer to a draft that proposed
   shipping a software-only desktop and treating GPU as a someday item;
   it rules out *designing so GPU cannot arrive*, which is exactly what
   §M exists to prevent. It does not oblige the app tier to deliver
   scanout before it delivers a jail.

If that reading is wrong and GPU is wanted *before* a foreign window,
the change is not to this ladder but to the ordering between two
workstreams — and it costs M23–M28 a delay measured in the display
stack's own schedule.

**Size, revised down.** The earlier estimate — 20,000–30,000 production
lines to first jailed pixels and 55,000–80,000 to a defensible Firefox
window — was for a design that included a repository client. §R put that
deletion at **15,000–25,000 lines**, and it comes off the front of the
ladder where the repository rows used to be. So: first jailed pixels
(M12) is on the order of **15,000–22,000 lines**, a defensible Firefox
window **40,000–60,000** plus fixtures and tests, and broader GNOME and
darktable support, Documents, audio and the optional protocols move it
toward **70,000–105,000**. What replaces the deleted code is recipe work
rather than production Rust, and it lands per application instead of all
at once — which is the shape difference that matters more than the
count.

This is still a large project. Stating that plainly at the design stage
is cheaper than discovering it at milestone 22.

---

## J. Risks, unknowns, refusals

Ranked by how likely they are to change the plan:

1. ~~**The kernel argument (§0) may simply be refused**~~ — **RETIRED,
   approved.** It was ranked first because a refusal killed the design;
   it is now a landing to write. What remains of the risk is narrower
   and belongs to that commit: the pins interact (`olddefconfig` takes
   the default of a symbol that a pinned dependency made visible, which
   is how `NET_NS` arrived unasked), so the landing is checked against
   the *resolved* config rather than the pin list, and the boot oracle
   is what keeps a later regression from surfacing as a broken app.
2. ~~**Toolkit hard requirements and Mesa-over-shm**~~ — **RETIRED by E2.**
   Current GTK 4 requires data-device but not subcompositor for its first
   toplevel, forced Cairo attaches shm, and the exact pinned Platform's
   llvmpipe attaches shm without a dmabuf global. A newly selected GTK 4
   runtime major still repeats the matrix (§F).
3. ~~**Firefox's nested sandbox**~~ — **RETIRED by E2.** Stock Firefox keeps
   its effective level-6 content seccomp sandbox when Flatpak denies the
   nested user namespace, so Firefox runs under the one standard deny filter (§C). The
   full per-process §H oracle remains implementation work.
4. **Seed repackaging turns out to be lossy.** The seed path (§B.3)
   assumes a foreign deploy tree is a self-contained `files/` hierarchy
   that runs given its runtime. If some application needs
   install-time work that upstream's tooling performed — a post-install
   step, a generated cache, a path baked at deploy time — the recipe has
   to reproduce it, and each such case is bespoke. **E1 exists to find
   this out for the price of an afternoon**, and it is why E1 comes
   before the workstreams (§V).
5. **The deny list's misses**, whose failure mode is silent while its
   false hits are loud. Mitigated by matching upstream's decade-tested
   list, by isolating System V IPC in a private namespace,
   and by each divergence being individually argued so review can attack
   it row by row.
6. **Broker policy equivalence with `xdg-dbus-proxy`** — a subtle
   divergence is an app that works in testing and hangs on a filtered
   signal in life. Mitigated by a pure, vectored policy engine and the
   real-GLib-client harness.
7. **The curated set's maintenance cost is now td's**, which is the
   standing cost §R accepted rather than a surprise. A seed bump is a
   pin review plus a rebuild; the risk is that it is *nobody's job* by
   default, and the mitigation is that every package's pin is a
   reviewed line in one file rather than an update policy in code.
8. **Nested-namespace identity**, **PID-1 semantics** under Firefox's
   process tree, **performance** on a software compositor, and **storage
   capacity** for a store holding several runtimes.

**Never implemented:** app building or `flatpak-builder`; a target-side
repository client of any format (§B.6); a setuid `bwrap`, `fusermount`
or helper of any kind; `libflatpak`, libostree, GLib, GIO, libseccomp,
libwayland or GPGME as td dependencies; a seed admitted without a
reviewed pin, or a sandboxed-application package presented as source-provenanced;
`apply_extra` or any post-install script; runtime ELF rewriting; device
nodes, setuid bits, file capabilities or security xattrs from app
payloads; blanket host/home exposure; the system bus; X11 and Xwayland;
dmabuf on an fbdev backend; a Documents portal backed by a retained
privileged process; fake success from PipeWire, camera, screencast,
print, audio or inhibit; and "best effort" acceptance of an unknown
permission or trust directive.

---

## K. Audio

The first draft declared audio a non-goal. That was wrong, and the plan
below replaces it. Both design passes reached the same answer
independently, which is worth noting because the answer is not the
obvious one.

### K.1 Target the PulseAudio protocol, not PipeWire

Start from what the application dials, not from what the ecosystem
currently ships. Firefox's audio layer is **cubeb**, whose Unix backends
include `pulse` (Rust and legacy C), `alsa`, `jack`, `oss`, `sndio` and
`sun`. **On a PipeWire desktop today, Firefox reaches it through
`pipewire-pulse` — a PulseAudio-protocol server.** "Firefox on PipeWire"
is Firefox speaking Pulse to a socket with PipeWire behind it.

That framing is deliberately about what the shipped binary *selects*
rather than about what cubeb's tree contains, because the second is a
moving target and reviewers disagree about it — one reviewer here
asserted an upstream PipeWire backend exists. It does not matter to this
decision, and that is the point of stating it this way: a PulseAudio
socket serves Firefox whether or not such a backend exists, since it is
what the binaries in circulation select and what every PipeWire system
already presents. td serving the Pulse protocol is correct under both
readings; td serving PipeWire's native protocol is correct only under
one, and costs a second protocol either way. **E1 settles it for the
actual seed** by checking which backend the pinned build reports at
runtime — one line of `about:support`, not an argument.

A second fact narrows it to one door: **official Mozilla builds compile
only the Pulse backend** (ALSA support was removed and re-requests are
WONTFIX), and the seed td repackages is that official build. So no
amount of exposing `/dev/snd` into the jail can ever
give Firefox sound — it would be serving a backend the binary does not
contain. A Pulse-protocol server on a socket is not one option among
several; it is the only interface the target application speaks.

The costs are asymmetric in the same direction. A minimal Pulse server
is order 10⁴ lines. A PipeWire-native audio server is 40–70k, **and
would still need a `pipewire-pulse` equivalent on top to serve cubeb** —
PipeWire-first means implementing two protocols to get sound, Pulse-first
means one. PipeWire native remains genuinely required for the ScreenCast
and Camera portals, whose APIs hand the client a PipeWire remote
descriptor and node id; that is a separate, later design whose driver is
video, not audio.

Build `td-audio` around an internal `AudioSink`/mixer boundary a future
PipeWire service could reuse, and record that this is sequencing rather
than a vote against PipeWire.

### K.2 What the sandbox expects to find

Verified against upstream `common/flatpak-run-pulseaudio.c`: flatpak
discovers the host socket and presents it read-only at the fixed path
**`/run/flatpak/pulse/native`** — *not* at `$XDG_RUNTIME_DIR/pulse/native`
— and sets `PULSE_SERVER=unix:/run/flatpak/pulse/native` plus
`PULSE_CLIENTCONFIG=/run/flatpak/pulse/config`, whose generated content
includes **`enable-shm=no`**. td keeps those exact client-visible paths
and bytes, adds `autospawn=no`, and makes `native` a fixed alias into a
read-only bind of the service runtime. The directory bind is deliberate:
unlike a bind of today's socket inode, it exposes the replacement pathname
after td-svc restarts the daemon. The highest private ancestor is a read-only
mountpoint, making the generated configuration and both private directories
immutable: the application cannot rename an ancestor, recreate the fixed
path and replace the policy.
Before creating the jail, td-jail also completes a bounded connection to the
resolved socket. A dead daemon's leftover socket inode is therefore not
authority and cannot admit a permanently silent application.

`enable-shm=no` is a gift: upstream already forces sandboxed clients onto
plain socket data, so a server that declines both the SHM and memfd
feature bits in the handshake matches what every flatpak app on every
distro does today. That removes SCM_RIGHTS, pool and block identifiers,
release/revoke synchronisation, seal policy, and recovery from a client
dying with blocks in flight — collectively the largest and most
lifetime-hazardous part of the protocol — from v1 entirely.

If an app requests `sockets=pulseaudio` and the daemon is unavailable,
the launch fails *before* starting it rather than producing an
apparently healthy but permanently silent session.

### K.3 The wire, and what "minimal but honest" means

Frames are a 20-byte descriptor of five big-endian `u32` — `length`,
`channel`, `offset_hi`, `offset_lo`, `flags`. `channel == 0xFFFFFFFF`
marks a control frame carrying a **tagstruct**; any other channel is
stream data for that playback stream, with `flags` as the seek mode. A
tagstruct is type-tagged values (`L` u32, `B` u8, **`1`/`0` boolean
true/false**, `t`/`N` string, `x`
arbitrary bytes, `R`/`r` u64/s64, `U` usec, `T` timeval, `a` sample
spec, `m` channel map, **`V` volume**, `v` cvolume, `P` proplist, `f`
format info). Two of those are corrections a review supplied and both
would have produced a decoder that fails only against real clients: a
boolean is its own pair of tag bytes and is NOT a `B`, which is an
arbitrary byte, so a schema expecting `B` where libpulse writes `1`
desynchronises the whole packet; and `V` (a single volume) is distinct
from `v` (a channel volume vector) and is required by the sink-info
schemas listed below, which the first draft's alphabet could not
express. It
is self-describing **at the value level and not at the message level**,
and that distinction is the one the decoder turns on. Every value carries
its type tag, so a parser can walk a tagstruct and skip values without
knowing what they mean — but nothing in the encoding says how many values
a given command carries or what each one *is*. That comes from the
command number and the negotiated version. So the decoder still needs
version-conditioned schemas, exact packet-exhaustion checks, and bounded
strings and proplists; what it does not need is to guess at framing.
(An earlier draft said "not self-describing" flatly, which is wrong about
the encoding and right about the consequence, so it is corrected rather
than dropped: the tags make a malformed packet *detectable*, and the
schemas are what make a well-formed but unexpected one an error.)

Advertise **version 35** and parse each command at
`min(client_version & PA_PROTOCOL_VERSION_MASK, 35)`. **The mask is not
decoration**, and an earlier draft's `min(client_version, 35)` on the raw
word is wrong in the dangerous direction: the `AUTH` version field
carries protocol FEATURE bits in its high half — the SHM and memfd
negotiation flags this design clears two sentences later — so an *older*
client that sets one of them presents a raw word far above 35 and would
be parsed at 35, against schemas it does not speak. Mask first, cap
second, and negotiate the feature bits separately, which is the same
order libpulse itself uses. A lower version would shrink the schemas but
steer clients into downgrade paths nothing in the ecosystem exercises —
`pipewire-pulse` answers 35, so 35 is what modern libpulse is tested
against. Authenticate by `SO_PEERCRED` uid rather than by the cookie
(which is still parsed at its exact 256-byte length and then ignored),
and clear both the SHM and memfd feature bits in the reply.

Playback needs: `AUTH`, `SET_CLIENT_NAME`, `GET_SERVER_INFO`,
`GET_SINK_INFO`/`GET_SINK_INFO_LIST`,
`GET_SOURCE_INFO_LIST` (an **empty list** to a player, not an error, so
device pickers see "no microphone" rather than a broken server; a
controller or the compositor is shown §K.4's microphone mute), `SUBSCRIBE`,
`CREATE_PLAYBACK_STREAM`, stream-channel writes, server-initiated
`REQUEST` byte grants, `CORK`/`FLUSH`/`PREBUF`/`TRIGGER`/`DRAIN`,
`GET_PLAYBACK_LATENCY`, per-stream volume and mute,
`UPDATE_PLAYBACK_STREAM_PROPLIST`, `DELETE_PLAYBACK_STREAM`, and the
`STARTED`/`UNDERFLOW`/`OVERFLOW` events. `REQUEST` is what makes sound
happen at all — without byte grants the client writes one buffer and
stops forever.

The negotiated target and prebuffer are equally load-bearing. The client's
working `tlength` is raised to at least the selected device ring plus one
transfer period (while a larger bounded request is preserved), so completing
a short client threshold cannot deliberately start an underfilled ring with
no software refill reserve behind it. `maxlength` is raised when needed to
contain that target. An omitted threshold uses Pulse's `tlength + one frame -
minreq` default, while an explicit threshold is capped there.
`PREBUF` and `FLUSH` arm it; `TRIGGER` and
`DRAIN` release it, including a drain issued while the stream is empty.
Copying the last private-queue frame into a still-playing device ring does
not rearm it and does not report `UNDERFLOW`. Each exhausted stream keeps the
absolute endpoint of the samples the device accepted. A contiguous-output
refill accepted before the shared playhead reaches that endpoint extends the
same audible run. A refill after peer-only output is a distinct run and cannot
erase the earlier gap, even if it enters the ring before the playhead reaches
that gap. If the playhead reaches an exhausted endpoint first, that stream
alone underflows and rearms its negotiated threshold even when another stream
keeps the device running. Each event carries that candidate's exact
stream-local byte endpoint. One service pass emits at most 32 positions; a
shared 1,024-record ceiling covers both live discontinuous runs and queued
event positions. A due candidate keeps its run reservation until the exact
event replaces it; a full record budget backpressures that stream's next
discontinuous run rather than dropping, coalescing, or growing another queue.
`STARTED` for an already accepted later run waits until every older batched
`UNDERFLOW` position has been emitted.
Corking preserves the endpoint, but crossing it while the stream remains
corked consumes the candidate without an event or rearm. Completing an active
`DRAIN` likewise suppresses the event while acknowledging the drain. Device
XRUN recovery resolves the accepted endpoints against the discarded device
epoch rather than inventing a second, device-global underflow rule.
Device shutdown releases every stream's gate before its bounded drain.
Because streams share one device ring, an accepted unreleased contribution
blocks another stream's finite-tail start until the ring is full, that stream
is explicitly released, or its owner removes it; removal releases unavoidable
frames already mixed into the shared ring rather than stranding every peer.
Deletion or disconnect still discards that stream's private, unmixed queue, as
Pulse stream teardown does; a client that needs its tail played must `DRAIN` or
keep the stream alive through a bounded downstream-drain interval.
An idle mixer leaves the device clock alone. On an ALSA device advertising
batch transfers, an explicit drain can end inside the last hardware period.
When no real audio is runnable, the mixer completes just that partial period
with silence so the device can consume the client's final frame. The padding
advances the shared output position and carries no client's frames. Once
real audio is runnable, the daemon fills every whole-period slot in the
prepared ALSA ring before `START`. `TRIGGER`, `DRAIN`, bounded device shutdown,
an explicit zero prebuffer, or crossing a non-zero prebuffer while the device
is stopped may release a complete finite tail before that boundary. Reaching a
negotiated target below one period must also release it, or a grant-respecting
client can receive neither output nor another grant. A queue that is merely
empty or below one device period between continuous client writes after START
is not such a release. An
unreleased sub-period remainder is not polled as writable: the client socket
wakes the loop when more audio or a release arrives, and that wake also
discovers and recovers a device underrun before transferring more samples. A
period is the maximum transfer size rather than implicit audio. When every
runnable stream holds less than one period, the mixer writes the largest
explicitly released tail. A continuous peer contributes across that whole
interval when it can do so without emptying; otherwise it retains at least one
frame rather than having its whole available run mistaken for silence. If no
stream is released, the mixer waits. One client's remainder therefore cannot
block a peer's `DRAIN`, while neither stream gains invented zero frames. The
same predicate applies after recovery and during shutdown. These are
continuity rules, not latency polish: starting on the first fragment, draining
a continuous
remainder, or padding its last fragment makes HDA consume faster than cubeb
refills and turns valid samples into a phase-reset or silence-separated
waveform. The host oracle refuses a long quiet interval and evaluates the
overlapping fixed-window waveform independently of a bounded device-recovery
phase edge;
it does not claim that a software stack can prevent every emulated HDA XRUN.

**Latency is not polish.** The reported figure must be the stream frames
still queued before the mixer, plus any conversion or resampler delay, plus
`SNDRV_PCM_IOCTL_DELAY`'s complete kernel-and-device delay, every count
converted at the actually-negotiated rate. The accepted and consumed
positions travel beside that derived latency. Absent, the audio
clock never advances and video stalls or free-runs; fabricated, the clock
is offset by exactly the hidden buffer, which is lip-sync error, jumpy
seeking, and cubeb sizing its callbacks against a phantom margin.
A constant 50 ms is not an implementation.

Three refinements a review supplied, all in the direction of "the sum is
harder than it looks". **Do not double-count**: bytes already accepted
that have been handed to the mixer are represented in the mixer queue,
so adding both the accept counter and the queue counts them twice, and
the resulting clock runs ahead of the sound by exactly the overlap.
Track one position per stream and derive the rest from it. **A Pulse
timing reply is not a scalar**: it carries timestamps plus read and write
indexes, and clients compute latency from those — so the server must
report a consistent *set*, not one number squeezed into a field. And
**per-stream `DRAIN` cannot map to ALSA `DRAIN`**, which drains and stops
the shared mixed PCM — draining one stream would silence every other
app. A stream is drained when its own output-frame position has been
consumed by the device, which is bookkeeping against the mixer rather
than an ioctl; the ALSA `DRAIN` in the roster exists for shutting the
device down, not for serving this command.

**Do not write the command table from memory.** Capture it: run the
pinned runtime's own libpulse and Firefox against a logging stub —
Web Audio, a local video, pause, seek, mute, tab close, and a
deliberately slow sink producing underruns — and commit the captures as
golden fixtures. This is the `.filez` rule again: the bytes in tree are
the oracle.

**Two plausible commands are never sent, and capturing is what found it.**
`pa_context_get_sink_info_by_name` sends `GET_SINK_INFO` (21)
with the name and an invalid index rather than `LOOKUP_SINK`; and
`pa_stream_set_name` sends `UPDATE_PLAYBACK_STREAM_PROPLIST` (81) with a
`media.name` property rather than `SET_PLAYBACK_STREAM_NAME`. Both
survive in the protocol for clients older than anything td ships.
The admitted property is one bounded UTF-8 string with exactly one final NUL
and none inside it. A raw or interior-NUL value is refused before stream
identity is allocated; otherwise the stored name and its later tagged reply
would be different values.
Implementing the two names above would therefore have added code no
client exercises while leaving the paths clients actually use unhandled
— which is the exact failure this capture rule exists to prevent, found
by following it. The server-to-client numbers cannot be captured from a
client at all, so each was established by sending a candidate and
observing which libpulse callback fired: a firing callback names the
command, a wrong packet shape fails the connection instead, and
`UNDERFLOW` is pinned twice over because
`pa_stream_get_underflow_index()` returned the exact `s64` offset the
candidate carried.

### K.4 Reaching the hardware

Direct ALSA PCM in **`SNDRV_PCM_ACCESS_RW_INTERLEAVED`** mode. The trap
to refuse is assuming ALSA-direct means the full mmap machinery — mapped
ring, status and control pages, `SYNC_PTR`, boundary arithmetic. None of
it is needed: RW mode drives the device with ordinary write ioctls and
`poll`, and the kernel paces the writer. At 48 kHz stereo `S16_LE` the
copy that mmap would avoid is under 200 KiB/s, so shared-control-page
correctness is not a dependency worth taking for v1.

The roster is nine to twelve requests — `PVERSION`, `HW_REFINE`,
`HW_PARAMS`, `SW_PARAMS`, `PREPARE`, `START`, `WRITEI_FRAMES`, `DELAY`,
`DROP`, `DRAIN`, with `STATUS` optional — each pinned by value.
`INFO` is **not** optional once discovery reads `/proc/asound/pcm`: it is
what confirms the node just opened is the playback device that file named,
and a daemon that skips it is trusting a path string on a real machine.
The struct discipline is td-compositor's `EVIOCGABS` argument arriving at
a bigger struct: `snd_pcm_hw_params` is **608 bytes** (verified against
the pinned `linux-7.3.1` `include/uapi/sound/asound.h`: 4 + 8×32-byte
masks + 21×12-byte intervals + 24 + an 8-byte `fifo_size` naturally
aligned at offset 536 + 16 + 48, no padding), and the kernel copies all
608 in *and* out with no length negotiation.

The pin has a property worth stating, and worth stating **more narrowly
than an earlier draft did**: the ioctl request number encodes the
argument size. `_IOWR('A', 0x11, struct snd_pcm_hw_params)` is
`0xC2604111`, in which `608 << 16` is `0x02600000`. Composing the request
constant *from* the pinned length means the two cannot drift apart in the
source: change the length, get a different request number, and the
kernel's dispatch refuses it with `ENOTTY`.

What that does **not** do is validate the buffer. The kernel copies the
number of bytes the request encodes, through whatever pointer it is
given; it has no way to know how large the caller's allocation is. So
passing the correct request number with an undersized buffer is still an
out-of-bounds write, and the encoding prevents only the *other* failure —
being tricked into a copy of a length nobody intended. The buffer's size
is a separate obligation, discharged the way td discharges it elsewhere:
the argument is one type whose length is a tested constant, and no call
site composes a request or sizes a buffer by hand. Both halves are needed
and the earlier draft claimed the first covered the second.

`SNDRV_PCM_IOCTL_DELAY` already reports the complete number of frames from
the application-visible ring through the device output. The `fifo_size` in
`snd_pcm_hw_params` is the configured FIFO capacity, not its current
occupancy; adding it to `DELAY` double-counts hardware latency, makes the
client clock late, and can prevent a bounded drain from ever reaching zero.
The read-back ring is admitted only through one second at its exact negotiated
rate. Device shutdown gives that ring one absolute monotonic 1.28-second
deadline, sampling no faster than every 20 ms even when the PCM remains
level-writable, before reporting timeout and dropping it. Every admitted ring
therefore fits inside the drain deadline with explicit scheduler margin.

**Every constant in the two paragraphs above is an x86-64 fact, not
merely a Linux 7.3.1 fact, and premise 8 makes that worth flagging
here rather than discovering on the first port.** `snd_pcm_uframes_t` and
`snd_pcm_sframes_t` are pointer-width, so the 608-byte `snd_pcm_hw_params`
layout, the `0xC2604111` request number that encodes it, the
pointer-bearing `WRITEI_FRAMES` argument and `DELAY`'s size are all
different on a 32-bit target — and `_IOC`'s own bit layout differs on
some architectures again. So the rule for these is the one td already
applies to syscall numbers: **generate and test the layout per
architecture, never share a constant across two**, with the length
derived from the type on the target being built rather than written
down. A second architecture that inherited these numbers would issue
well-formed ioctls with the wrong size field, which is the
out-of-bounds-write case the paragraph above exists to prevent. Inside
the struct, the used
intervals are indexed from `FIRST_INTERVAL` and `RATE`/`PERIOD_SIZE`/
`BUFFER_SIZE` are adjacent same-typed fields, so an off-by-one is a
well-formed constraint on the *wrong* parameter — name them by an enum
with exactly the arms the daemon uses (td-sh's `Disposition` shape) and
let one tested function own the offset arithmetic. Then read back: after
`HW_PARAMS`, re-read the chosen rate, format and channel count out of the
returned struct and refuse to serve a stream the device did not take,
because nothing observable distinguishes a mask the kernel narrowed from
one it honoured until the pitch is wrong.

**The card's mixer.** Volume is multiplication in the mixer, so the
card's own output stage has one job: to pass the mix at unity. A codec
does not boot that way. HD-audio brings its `Master Playback Switch` up
off and its master gain at the bottom and leaves turning them on to
userspace, and a laptop's mute LED (the ThinkPad's `platform::mute`,
under the kernel's `audio-mute` trigger) shows that switch, lit; with
nothing turning it on, every frame the daemon wrote reached a muted
amplifier. So the daemon opens the active output's card control node,
and for the microphone mute (below) each offered card with a capture
device, `/dev/snd/controlC<card>`, which td-seatd assigns to `audio` beside the
playback nodes (§K.5), for five requests and no others: `ELEM_LIST`,
`ELEM_INFO`, `ELEM_READ`, `ELEM_WRITE` and `TLV_READ`, value-pinned in `UNSAFE.md`
§13. Its output elements are the mixer-interface elements named `<stage>
Playback Switch` or `<stage> Playback Volume` for a fixed list of output
stages (`Master`, `PCM`, `Speaker`, `Bass Speaker`, `Headphone`,
`Headphone+LO`, `Front`, `Surround`, `Center`, `LFE`, `Side`, `Line
Out`); the `Mic`, `Line` and `Beep` playback elements, which route an
input back into the output, and every capture gain are left alone, and
the capture switches are the microphone mute's alone.
The first time an output plays, each output gain whose TLV dB scale it
reads (`DB_SCALE`, `DB_MINMAX`, `DB_MINMAX_MUTE`, or a `DB_RANGE` of
them) is set to the highest value at or below 0 dB; a gain with another
scale or none is left as it is. From then on the card's output switches
follow the active output's mute, so the mute key and the LED agree while
that card plays; a card the daemon has switched away from keeps the
switches it last had, its LED with them, until it plays again. A card
that will not open, an element that will not describe or a write that
will not take never stops the audio: the element is passed over, a
failed open or write is tried again once a rescan period has passed,
which covers a control node td-seatd is still handing over, and the
failing is said on stderr once until it follows. The writes are
synchronous on the audio thread, on the first pass and after a switch,
and the microphone mute's on each of its tellings below, when a
runtime-suspended codec may take tens of milliseconds to wake.
Unity is a decision, not an accident: the human's level is the daemon's
(its default 100%), and the card adds no attenuation of its own, so a
first sound plays as loud as that level says.
The node is the whole
card's mixer, not only these elements: a compromised daemon could set
any element on it, an input's loopback into the output included, though
it still cannot open a capture node. The kernel's own
headphone auto-mute, which turns the speaker pin off while a headphone
is plugged in, is left to the kernel.

**Ports.** What the auto-mute chose is the human's to see. The playing
output's card keeps its `Headphone Jack` (a read-only boolean on the
card interface) beside its output elements, and the daemon reads it with
`ELEM_READ` on the first pass and once a rescan period after, on the
audio thread; a read that fails keeps the ports last read. An output
whose card has the jack, other than a display link, whose HDMI PCM may
share an Intel card with the analog codec without playing on its jack,
has ports, shown to a controller or the compositor in its sink info:
`analog-output-speaker` ("Speakers", when the card has a `Speaker
Playback Switch`, availability unknown, as Pulse leaves a port with no
jack) and `analog-output-headphones` ("Headphones", available as the
jack says), and the active port the headphones when plugged or when
there are no speakers, the speakers otherwise. That is where the sound
goes while the codec's `Auto-Mute Mode` is on, the kernel's default; a
human who turns it off hears both, which the ports do not say. A
change is a sink CHANGE event; no write switches a port, since the
kernel already moves the sound, and `SET_SINK_PORT` stays a command the
daemon does not have. A player's sink has no ports, and an output that
is not playing has none read. A jack named otherwise (`Front Headphone
Jack`, say) is not read. `td-audio status` prints `port Headphones`,
and `td-mixer` names the port beside the output's description.

**The microphone mute.** A laptop's mic-mute key and LED (the
ThinkPad's `platform::micmute`, under `audio-micmute`) are the capture
side's twin: the LED shows the codec's `Capture Switch`, which boots
off. v1 records nothing, so the daemon's one input setting is a mute: a
flag in the mixer, unmuted at every start and not kept (the state file's
exact shape is a previous deployment's too, and a line it does not know
would cost it every level). Starting unmuted turns every capture switch
on where the kernel left it off, and a restart forgets a mute the human
set; with no capture node reachable that costs nothing, and capture,
when it comes, must decide this afresh. The daemon writes the mute to
every capture switch, `Capture Switch` and `<input> Capture Switch` on
the mixer interface, of each offered output's card that has a capture
device, once per card: at start, on each change, and when an output
appears, through the same control requests, opening the card for
its capture switches alone, with no gain described. A card that will not
take it, a control node left root's say, is tried again after a rescan
period that doubles with each failure up to 64 seconds, or at once when
the mute asked for changes or an output appears, and is said once,
named, until every card follows. No capture gain and no capture node is
touched, and a capture-only card (a USB microphone with no playback, a
DMIC behind a driver td does not build) is not an offered output and is
not told. A controller or the compositor is shown it as one source,
`td-audio-input` ("Microphone"), index 0, at unity, suspended, with no
ports, and may set its mute with `SET_SOURCE_MUTE` by that index or name
or `@DEFAULT_SOURCE@`; a change is a `SOURCE` CHANGE event, which a
controller and the compositor hear from any connection. A player is
shown no source and hears of none, as above. The compositor's mic-mute
key, `td-mixer`'s Microphone row and `td-audio mic` set it, and `td-audio
watch` prints its changes.

**Device discovery reads `/proc/asound/pcm`, not `/proc/asound/cards`.**
The earlier draft named the wrong file, and the difference is exactly
what discovery needs: `cards` lists *cards* — one line per adapter, with
no playback device or subdevice numbers — while the PCM node this daemon
must open is `/dev/snd/pcmC<card>D<device>p`, whose `<device>` appears
only in `pcm`. A card with no playback PCM at all (an HDMI-capture-only
adapter, a card whose only stream is capture) is indistinguishable from a
usable one in `cards`, so a daemon that guessed `D0p` would open the
wrong node or fail on a real machine while passing every test on a
single-device fixture. Both remain ordinary file reads — no new
syscall — and `pcm`'s format is stable and line-oriented. The fallback
if a line cannot be parsed is to refuse with a diagnostic naming the
device, never to guess a number.

Implicit selection orders card then device but excludes the exact
`Loopback PCM` test oracle. The image kernel links `snd-aloop` before HDA and
the loopback can therefore claim card zero; choosing it by default would make
successful playback inaudible. Tests that need the capture oracle name its
card and device explicitly, while a loopback-only machine has no implicit
audible sink. Display links, the PCMs HD-audio names `HDMI <n>` for every
HDMI and DisplayPort output, order after every other playback PCM listed
when the daemon starts, both for the implicit choice and as fallbacks:
nothing says a monitor with speakers is on the far end of one, and on a
Ryzen laptop the graphics function's HDMI card probes before the analog
codec's, so card-then-device alone chose an HDMI port with nothing
plugged in over the speakers. An output that appears later is appended
in arrival order and takes nothing over (below), whatever its kind. A
machine whose only outputs are display links plays on the first, and the
human's chosen output (below) leads whatever its kind; a machine that
played on a display link only because it was listed first now starts on
its other output until the human chooses the link once.

**Every non-loopback playback PCM is an output.** Each is keyed by its
card's `/proc/asound/card<N>/id` and the device (`PCH:0`), cut to the
`[A-Za-z0-9_-]` the kernel allows in an id (a card whose id is missing
or unreadable is `card<N>`). Its sink name is that id lowercased with
`_` as `-` and the device appended (`pch-0`); a name an earlier output
already took, which that folding can make of ids the kernel keeps apart,
gains `.<card>`, which no derived name otherwise holds. Its description
is the PCM line's name. The key is what follows an adapter across the
renumbering of a restart or a replug. The list is read at start and
again while the daemon runs ("Hotplug" below). The implicit choice, or
the named `--card`/`--device`, is first and the rest follow by card and
device, display links last; a named loopback is an output, an
unnamed one is not. Only the active output is open. At start the daemon
opens the first that will (a named one must; another that will not is
reported and passed over), and every output plays in the one shape and
ring geometry the first was given, so the target each session negotiated
holds whichever plays. A switch opens the new PCM first and refuses,
with the old one still playing, a device that will not open (`ACCESS`
for a refused node, `NOTSUPPORTED` otherwise) or will not take that
shape and ring (`NOTSUPPORTED`). Only then is the old ring stopped, its
unplayed tail lost, and the mixer's output axis rebased onto the new
ring without touching any device, exactly as recovery rebases it after
`PREPARE`; the new device starts once primed. Streams, their queues and
every connection carry on; a stream whose queue ran out with the old
ring was cut off, not starved, so it is sent no `UNDERFLOW` and keeps
its prebuffer released. Losing the active output, whether a poll or an
ioctl (`ENODEV`) finds it gone, switches to the first other output that
opens, in preference order ("Hotplug" below); losing it with none left
ends the daemon as losing
its one device always has. So does losing every output in turn without
one taking a frame, which would otherwise switch between them forever
with the supervisor never told. Every switch, asked for or forced, is
logged naming both outputs. After a switch from a playing device the new
one starts on a full ring as ever, or, once what the streams had left
has stopped growing for one 100 ms idle wake, on that: a client between
writes keeps it growing, and a finished tail starts that much late
rather than never. An underrun since, or the start, ends that allowance;
a second switch before the new device starts keeps it. A stream whose
queue ran out with the old ring and that never writes again stays
running, and owed no `UNDERFLOW`, until it is corked, drained or
deleted: dropping it would send a second `STARTED` when it did write.

**Hotplug.** The daemon reads `/proc/asound/pcm` again about once a
second, between passes and before any request is read, so no request
resolved in a pass sees the set change under it, and a
`SET_DEFAULT_SINK` reaches the router by sink index, not place;
meanwhile `td-seatd watch` has given a new card's playback node to audio
(§K.5). Each output newly listed, keyed and named as at start (a name
another output holds gains `.<card>`; one that still collides is not
offered, nor any past 64), is offered under the next sink index, never
one used before in the daemon's life, at the level and mute its key left
with, and announced as a sink new event; it follows the outputs already
offered, so discovery order is order of arrival. Each output no longer
listed is dropped, its level and mute remembered by key (the latest 64
keys), and announced as a sink remove event. A card plugged back in
under another number is a new output under its old key; when the playing
output is gone and its card is back so in the same table, the new output
takes its name and level. A new output never takes over. An output is
listed from the table, before its node is necessarily audio's: a choice
naming it in that window, until `td-seatd watch`'s next tick, is refused
as `ACCESS`, and the human chooses again. The human's choices, each
`SET_DEFAULT_SINK` including one naming the output that plays, form a
preference list of keys, most recent first (the latest 64). A fallback
tries those present in that order, then the rest in discovery order.
Going down the list, the first chosen output present that is newly
listed, or awaiting a retry, is switched to as if asked, logging that a
chosen output came back, unless one chosen more recently plays; a chosen
output listed but neither, such as one whose device failed, is passed
over. A return refused as `ACCESS`, a node not yet handed to audio, is
tried again at each rescan while the output stays listed; any other
refusal waits for it to be plugged in again. The playing output no
longer listed is lost: the daemon switches to the next in preference
order that opens, announcing the switch, then drops it; none opening
ends the daemon, including when the only other is one whose node is not
yet audio's, and the supervisor's restart finds it then. Such a move
does not count toward the limit on fallbacks without a frame, and an
output the table drops resets that count, since the table, not a failing
device, says the output went; without that, a headset unplugged and
replugged while nothing plays would run the limit down. A table with no
ordinary playback PCM left lists none, so every output is gone, and a
named `--card`/`--device` no longer listed leads no longer. A table that
cannot be read or parsed, or a card whose id cannot be read, keeps the
outputs as they were, said once until it reads again. The preference
list and every level are kept across restarts (below).

**Kept across restarts.** What the human sets on the outputs, the
preference list and each output's level and mute by key, is kept in
`/var/lib/td-audio/state` (`--state` names another file). The file is
versioned (`td-audio-state 1`, a line per choice, most recent first,
then a line per level: a tab-separated key, protocol volume and 0 or 1),
since the current and the previous deployment share `/var`; it holds at
most 64 of each, the levels of outputs present first, and each key once.
At start the daemon reads it once: unless `--card`/`--device` names one,
the output chosen most recently of those present is opened first, the
rest following in discovery order, each output present takes its key's
level, and the others' levels wait for their return. A file that is not
exactly this version's shape (a later version, a key that is no
output's, a volume above unity, a key twice, more than the caps, more
than 16 KiB, not a plain file: it is opened without following a symlink
or waiting on a FIFO) is ignored, said once, and the defaults apply.
Only a choice, a level or a mute that changes counts as a change. About
two seconds after the last change, so a slider dragged is one write, or
ten seconds after the first change still unwritten, however often others
follow, the audio thread hands a whole snapshot to a helper thread
through a one-slot channel (offering the same snapshot again next pass
while the helper still writes), and the helper writes it to `state.new`,
syncs it, renames it over `state` and syncs the directory, so a crash
leaves the old file or the new one. td-svc stops the daemon with
`SIGTERM`, which ends it at once as a crash does, so a stop, a restart
or a power-off loses at most that window; only the daemon's own end,
every output gone, hands over what is unwritten and waits for the write.
A failed write is said once until one succeeds, a missing directory is
said at start, and the daemon plays on either way. `native-boot-system`
proves a level kept: its install boot's four volume-down keys leave the
virtio output at 80%, and its audit boot, four boots later on the same
volume, requires its own four keys to read 75% down to 60%.

The `native-boot-audio` integration step boots the stock desktop on KVM
with two td-vmm virtio playback devices. On ttyS0 the primary account
requires outputs 0 and 1 to be `soundcard-0` (active) and `soundcard-1-0`.
It starts `td-audio play 4000` and selects output 1 a second later. The
player must send and drain all 192,000 frames with one start and zero
underflows and overflows. Each device records a separate 48 kHz stereo
S16 WAV. The 440 Hz tone must occupy 300–1600 ms on the first output and
2300–3800 ms on the second, with a combined span of 3650–4000 ms. Those
bounds allow queued frames on the old device to be discarded at the
switch. Both WAV files must contain valid lengths at the final report.

The `native-boot-audio-hotplug` integration step starts the same desktop
with only the fixed card visible. Attaching the second card through the
PCIe slot must add output 1 without changing the active device. The primary
account selects it and sets its volume to 80%. Removing it must leave the
fixed card active and able to play all 72,000 frames of a 1500 ms tone.
On reinsertion the daemon must give the returning card a fresh index (2),
restore it as the user's choice at 80%, and play all 96,000 frames of a
2000 ms tone. Both players must drain with one start and zero overflows
and underflows. The fixed and returning captures must contain 1350–1500
and 1850–2000 ms respectively of the 440 Hz tone. The returning peak must
be within 3% of the fixed peak times the cubic volume gain (0.512).

**OSS emulation is refused, and the reason matters.** It survives in
`linux-7.3.1` (`CONFIG_SND_PCM_OSS`, `sound/core/oss/pcm_oss.c`,
including `SNDCTL_DSP_GETODELAY`) and would be genuinely smaller — plain
`write(2)` plus six int-argument ioctls. But it buys that size by
enabling a deprecated in-kernel emulation layer, including
`SND_PCM_OSS_PLUGINS`, as attack surface; by taking the one path here
with a real deprecation horizon across td's kernel bumps; and by getting
worse timing and format control in exchange. **Choosing a deprecated
compatibility shim to make an unsafe roster smaller is precisely the bad
trade the maintainer's premise forbids.** Nine pinned requests in a
pattern td has now built four times is not a cost worth that.

### K.5 The daemon, its uid, and the tests

`td-audio` is a new dependency-free crate and **unsafe surface #13**
(this section and §I's rung 25 both said `#11`, which was `td-profiler`
already; `td-portal` has since taken `#12`):
`ioctl(2)` with the pinned PCM roster, `poll(2)`, and `getsockopt(2)`
restricted to `SOL_SOCKET`/`SO_PEERCRED` with a pinned 12-byte
`[i32; 3]`. The landed multicall provides the server, deterministic ALSA
and WAV tone paths, WAV verification, device enumeration and a live-socket
probe, plus the control personalities `status`, `outputs`, `output`,
`volume`, `mute`, `mic`, `apps`, `app`, `watch` and `play`. Those are ordinary
Pulse clients of the daemon's own socket, so policy tooling costs no
second protocol, and they are controllers only when run as a controller
uid. They print one `key value` fact per line, with daemon text stripped
of what a terminal acts on, and exit 0 on success, 1 when the daemon
refuses or cannot be reached, and 2 on a usage error. Levels are whole
percents of `PA_VOLUME_NORM`, clamped to 0–100, and a `+5%` or `-5%`
step starts from the level just read. `app NAME` addresses the
application its streams name, or `client-N` for a client that named
itself nothing or a name of that form; on a player's streams that is the
human's level for it, so it needs one of them to be playing, and a
stream that ended meanwhile is passed over. `output NAME` switches the
output that plays (§K.4) by sink name, or by number for a name that
starts with `-`, and prints the one the daemon then names its default; a
refused switch leaves the old one playing. `play MILLISECONDS` is the
one that needs no controller, only an account that may play, which the
compositor's may not: it plays the fixture tone as an application's
stream at unity, sending whole frames and only what the daemon asks for,
drains it, and prints its sink-input index, the frames it sent and how
often it started, underflowed and overflowed; a stream the daemon kills
ends it with exit 1. It is how a test hears the whole path, switches
included, from a client's side. Each command but `watch`'s wait for
events has one five-second deadline, which a daemon that drips bytes
cannot stretch; `play`'s adds twice the tone's length.
The protocol codec they share with the daemon, the pstream framing, the
tagstruct reader and writer and the captured command table, is the
separate safe, std-only `td-pulse` crate, which forbids `unsafe` and
which the td-audio recipe compiles to an rlib before linking the daemon
against it; surface #13 stays in td-audio. td-pulse also holds the
blocking control client the personalities, and later the compositor and
the mixer panel, are built on, and the one playback stream a connection
of it may play. Its `apps` module is what a controller shows and groups
of a stream listing, the same for the CLI and, later, the panel:
`shown`, the characters a name may show to a controller, which the
daemon also filters its replies with; the application a stream belongs
to, its `application.name` as a token or `client-N`; and an
application's level, its loudest stream's, muted only when every stream
is. The client owns no socket: the caller hands it a transport, and the
one each controller hands it is td-pulse's `socket` module, a connected
Unix stream with a deadline over whole requests. That module is the
crate's only file that names an OS facility, and only the stream, its
path, its io traits and errors and a monotonic clock; the rest stays
bytes in and bytes out. Every request it sends is pinned to a packet
captured from libpulse for the same question, a stream's create, drain
and delete to paplay's, 16.1's where libpulse 17.0 sends the same bytes
and 17.0's own otherwise; the handshake differs from the captured one
only in asking for no shared memory and sending a zero cookie. It parses
a reply at version 35 only and refuses, without panicking, an older
server, a frame over the control bound, audio data once it outgrows any
control frame, an event before it subscribed, a stream's grant before it
plays one or for a channel it does not play, an answer to a tag not in
flight, a wait that consumes two control frames' worth of bytes without
its answer, and any entry that breaks its schema. After any failure but
a refusal the connection is broken, since its framing or tags are no
longer known.

The sound panel, `td-mixer`, is one more controller over td-pulse, with
no rights the CLI lacks: a td-ui window listing the playing output's
level first, then the microphone mute when the daemon shows one (§K.4),
then every output, the playing one marked, then each application's
level, named and grouped by `apps` as the CLI lists them. It is keyboard
first: Up/Down or Tab move, Left/Right step the focused level on the 5%
grid the volume keys use, setting the level and then unmuting it as they
do, `m` mutes it, Return makes an output the one that plays; on the
microphone row, which has no level, `m` and Return toggle its mute and a
step does nothing; a held key repeats only a step. A press focuses a row or
chooses an output, and on the slider drags the level of the row it began
on, the drag ending if that row goes. The window never waits on the
daemon. A control thread applies the panel's actions in order over one
kept connection, a batch and the read after it under one two-second
deadline, and once on a fresh connection when a kept one a restarted
daemon broke fails; each refused action is said by name. A watch thread
subscribes, lifting the deadline only once the daemon has answered, asks
for a read on subscribing and on each event, and reconnects with the
compositor's one-to-thirty-second backoff; while the daemon was last
unavailable, the control thread also reads again every two seconds
unasked, and a refused read, an account that is no controller, is said
as the reason. An action shows at once; each snapshot, which carries
changes made elsewhere too, replaces what the panel shows, with the
actions it has not yet answered shown over it, so an older answer never
undoes a newer action. Of the actions waiting, a newer level, mute or
choice of output replaces the older one for the same thing in its place,
so a drag or a held key sends where it ended and a level stays before
the unmute that follows it. While a choice of output is unanswered, the
playing output's level and mute do not move: the level shown is still
the output's being left. Its scripted tests pin the reads and their
bounds, the order of a batch, every refusal said with the read after it,
the one reconnect, the retry while unavailable, and a level changed
elsewhere reaching the panel; its headless render tests pin the rows,
the keys, the pointer, the focus and scroll across snapshots, and the
actions in flight.

**It runs as a dedicated `audio` uid, not as uid 1000 — CONFIRMED by the
maintainer**, which §O listed as the one privilege question the two
design passes disagreed on. This is the one place the maintainer's "if it
requires a nobody user, so be it" instinct pays, and it is a deliberate
departure from the ecosystem default. The
daemon parses an adversarial binary protocol from jailed clients all day
— the highest-exposure parser in the session after the compositor — and
unlike `td-busd` it needs nothing a separate uid withholds: its socket
lives at `/run/td-audio/native` (created and assigned by `td-seatd`
beside its existing `/run/user/1000` duty) rather than inside the 0700
runtime directory, and v1 needs no `/proc` lineage. Keeping `/dev/snd`
owned by `audio` rather than by the seat user also *enforces* mediation:
no uid-1000 process, jailed or not, can open the PCM behind the daemon's
back, which is what makes the daemon's policy the actual policy. A
compromise yields audio — playback disruption, and capture once capture
exists — and not the user's files, sockets or session.

**Three consequences of that separate uid were not specified, and
reviews found all three. They are the cost side of the decision, not
arguments against it.**

*The dedicated account, devices and service are landed.*
`system-x86-64.rs` now declares locked `audio` uid/gid 994 beside the
existing system identities, and the seat unit passes that exact identity
to `td-seatd`. The assigner creates `/run/td-audio` as mode 0755 owned by
`audio`, reads the result back, and keeps the uid/gid distinct from the
graphical account. The account has a non-login `/bin/false` shell.
Its home is the same volatile `/run/td-audio` directory; image
generation does not create, chown, or probe a persistent `/var`-backed
audio home. The one thing it keeps is what the human sets on the outputs
(§K.4, "Kept across restarts"): before each start `td-seatd exec-audio`,
still root, makes `/var/lib/td-audio` mode 0700 for the account, or puts
its owner and mode back, beneath root's 0755 `/var/lib`, refusing a name
that is not a directory, a symlink included; on any failure it says so
and starts the daemon, which then plays and keeps nothing. That makes
`/var/lib/td-audio` the audio account's one persistent, writable place:
a compromised daemon could fill `/var` through it or keep data there
across reboots, which before it could do only in tmpfs; its own file is
bounded at 16 KiB when read, but nothing quotas the directory.
It recognizes only `/dev/snd/pcmC<card>D<device>p`, caps the scan at 64
entries, and assigns those playback nodes mode 0600 to `audio`, and
likewise each card's control node `/dev/snd/controlC<card>`, capped at
ALSA's 32 cards, for the card's mixer (§K.4); capture, timer, sequencer
and unknown nodes retain their existing ownership. The locked
account remains refused by `td-login exec-as`. A separate exact
`exec-service-as` path admits only the service-only passwd marker and is
the daemon unit's credential transition, rather than `su`, a passwordless
account, or a general `User=` directive in td-svc. The unit requires seat
setup. On every start, `td-seatd exec-audio` repeats the bounded playback
scan and assignment before literally executing the service credential
transition and `td-audio serve`; this covers sound nodes that enumerate
after the seat oneshot without giving the daemon root. A playback node
that appears while the daemon runs, such as a USB DAC plugged in later,
is given the same assignment within about one 250 ms poll by the
`[seat-watch]`
root daemon (`td-compositor/DESIGN.md`, "Playback nodes"), and the
daemon's next rescan, about a second later, offers it (§K.4,
"Hotplug"). Its readiness probe
connects to that running instance's socket under the same service identity.
With no non-loopback playback PCM, device selection fails and the service
remains in supervised restart rather than exposing a silent fake sink;
because Firefox's audio grant is mandatory, its launch then fails closed
until usable hardware appears. Supporting a physical machine still requires
the explicit device and firmware matrix below.

*The socket's permissions have to be stated, because the obvious two
choices are each wrong.* If `/run/td-audio` is private to `audio` (0700),
then uid-1000 `td-jail` cannot even `stat` the socket it is supposed to
bind-mount into the sandbox, so the launch fails before the app runs. If
it is world-traversable, every local process reaches the daemon, which
for a single-user machine is *nearly* fine and is exactly the kind of
"nearly" this document refuses elsewhere. The specification: the
**directory is traversable (0755, owned by `audio`) and the socket is
0666**, with authorization done by the daemon on `SO_PEERCRED` — accept
the human UID and the audio UID as controllers, the immutable assigned
Firefox UID as a player and the compositor's UID, which the unit names,
in the output role, refuse everything else — rather than by mode
bits. That puts the decision in code that can say why it refused, which
is the same reason `td-busd` authenticates rather than relying on a 0700
directory. And `td-seatd` **creates the directory only**; it cannot
create a listening socket and exit, because a listening socket dies with
the process that holds it unless it is passed on, and nothing here passes
descriptors between units. The daemon binds its own socket.

*A dedicated uid cannot ask the portal for microphone consent.* The
portal authenticates its caller (§D), and the caller would be `td-audio`
— not the app whose capture request prompted it — so the prompt would
say "td-audio wants your microphone", which is both useless to the user
and unauthenticatable by the broker, since the audio uid has no access to
the uid-1000 bus in the first place. Capture therefore needs an
**authenticated relay**: the Pulse peer's identity is established at
connect time from `SO_PEERCRED` and the jail registry (the same lineage
answer §D gives), `td-audio` records it against the stream, and the
consent request is carried to the portal *on behalf of that app id*
through a channel the portal trusts. Designing that channel is the real
content of the microphone work, and it is why §K.5 stubs capture rather
than deferring it as a small remainder — the stub is honest and the
missing piece is an identity path, not an ALSA one.

(The competing view is that a session service should be uid 1000 like
`dbus-broker` and PipeWire are. That argument is sound for `td-busd`,
where the runtime directory and `AUTH EXTERNAL` both require it; it does
not transfer here, because nothing about `td-audio` needs the user's
identity. This is the one privilege question in the design where the two
passes disagreed, and it is a decision worth confirming.)

Mixing: a single-stream v1 is defensible but a daily driver wants
"browser plus notification", so mix from the start — per-stream queue and
clock, conversion to one internal rate and format, saturating summation,
fair wakeup and backpressure, per-stream volume, and inclusion in the
latency and drain accounting. Fix the device at 48 kHz stereo `S16_LE`
and mix internally at `f32`. The pinned Firefox Web Audio path requests
48 kHz stereo `FLOAT32_LE` even after reading that sink description, so
the landed protocol boundary accepts exactly same-rate/stereo `S16_LE`
and `FLOAT32_LE`, converts the latter sample-by-sample with saturation in
one reusable wire-frame-bounded scratch per connection, accounts grants
and indexes in the client's negotiated frame size, and refuses partial
frames or any other rate/channel/format. Output volume
and device selection are session policy, not portal permissions; the
portal becomes relevant only for capture.

The shared mixer admits at most 128 streams and reserves no more than 64 MiB
across all queue limits. One connection has a separate 32-stream and 16 MiB
reservation ceiling, so idle maximum-length streams cannot take every peer's
queue budget without writing a byte.
The event loop admits at most 32 complete protocol frames from one client and
256 across all clients per pass, rotating the first client between passes.
The 32-client table admits at most four connections from one kernel peer pid.
When globally full, one listener pass may evict the oldest context with no
stream, subscription, incomplete or ready input, pending global work, or
pending output; further connections in that pass are refused. This admits a
newcomer behind idle contexts without letting one listener wake churn the
table or discard a live control observer. An incomplete frame has its own
five-second monotonic deadline. Complete excess frames remain bounded in the
decoder and force an immediate next pass.

Each session refuses output before its framed buffer would exceed 1 MiB;
global sink-input replies and subscription fan-out use that same door. The
daemon retains at most 16 attacker-triggered diagnostics and writes them only
after the device loop stops. Per-connection channels, process-global
sink-input ids, mixer stream ids, and client ids stop before reserved wire
values rather than wrapping onto stale identities. Timing and pending
`UNDERFLOW` delivery share at most 1024 records per stream, so a stream that
resumes across a peer's output gap does not claim its earlier device-buffered
run has played or grow a second queue behind a stalled client.
Admission gives each peer a role from its kernel uid. The daemon's own
uid and the seat user are controllers, one ordinary same-user Pulse
authorization domain: a controller may enumerate any connection's sink
input and apply the supported volume or mute controls. An application
account, today only the browser's ledger uid, is a player, and a browser
account that ever named a controller uid is still a player. The
compositor's account, for the volume keys and the bar, is admitted only
because the unit's `td-audio serve` argv names it with `--output-uid`,
in the narrower output role: it sees and sets the output's real level
and mute and hears the output's events, while every other connection's
streams are to it as to a player, and the lists and stream creation are
commands it does not have, so it plays nothing under a name of its own. Another
connection's sink input is absent to a player: inspecting it, setting its
volume or muting it answers `NOENTITY`, as for an index nobody holds, and
no server-wide subscription event reaches a player, a disconnect's removal
included; its own streams' events arrive through its own session. The
daemon never exposes another stream's samples and v1 exposes no capture
source. A player can still tell that other connections and audio exist,
among other ways from the shared sink's running state and its own stream's
device latency, from gaps in the process-global sink-input and client
numbering, and from the daemon-wide stream, queue-reservation and client
limits it meets; none of these names a stream, its client or its content.
Roles do not reserve capacity: players can fill the client table and the
stream and queue budgets against a later controller, or against the
compositor, whose volume keys then show no audio, as any admitted peer
could before roles existed. td-agent's unconfined workspace runs as the
human (WORKLOADS.md) and is therefore a controller.
A controller lists every connection's streams and every connection, with
`GET_SINK_INPUT_INFO_LIST`, `GET_CLIENT_INFO_LIST` and `GET_CLIENT_INFO`,
captured from the pinned runtime's libpulse 17.0 and parsed back by its own
`pactl`. A player's are the commands this server does not have, so its view
is unchanged. A player's application is named from its uid's policy row,
not from the `application.name` it sends. Text a controller is shown is
stripped of control characters, bidirectional overrides and isolates,
zero-width characters and line separators, and cut to 96 bytes on a
character boundary, so a full table of 128 streams at the protocol's
longest names lists in one control frame, the most td-pulse's decoder
accepts; an assembled reply that would not fit one answers `TOOLARGE`. A
controller's volume or mute on a controller's stream lands in that stream.
On a player's stream it sets the human's level for the player's
application instead: a gain and mute the daemon keeps, multiplied after the
application's own volume, applied to every stream of the application as
it is created and across reconnects, so nothing the application does
undoes it. A controller sees that level for the application's streams,
not the application's own volume or mute, which stays the application's
to report, and every controller hears a change to it. The player sees its
own volume and hears nothing, because nothing changed in its view. The
level is reached through one of the application's streams, so a
controller cannot set or read it while the application plays nothing. It
lives only as long as the daemon: a restart, a lost device's included,
starts every application at unity again, until persistence lands.
A controller also sets the output's level and mute with `SET_SINK_VOLUME`
and `SET_SINK_MUTE`, captured in both selector forms from the pinned
runtime's libpulse 17.0, sees them in sink info, and every controller and
the compositor, the writer included, hears one sink change event for a write that changed
something and none for one that did not, even when the writer is dropped
in the same pass. A setter naming the sink both ways or neither, or
carrying a level vector that is empty, wider than stereo or holds an
invalid volume, is `INVALID` and changes nothing. The level multiplies
the summed mix before saturation, so a stream's effective gain is its own
times the output's; mute is a flag beside the level, and a change reaches
the device from the next mixed period. A player's sink write is refused with
`NOTIMPLEMENTED` before its arguments are read, its sink info always
reports unity and unmuted, and no sink event reaches it, so its view of
the output is the one the captured fixtures describe. A protocol volume
is an amplitude by the cube of its fraction of unity, libpulse's own
`pa_sw_volume_to_linear` and the inverse of what Firefox's backend
applies before sending, and nothing is amplified above unity. A sink
named by its decimal index, in plain digits with no sign or space,
resolves as the index: `pactl` sends `pactl get-sink-volume 0` as the
name `"0"`.
A controller or the compositor is shown every output (§K.4) as its own
sink, indexed from zero in that order at start and each output added
later under the next index (§K.4, "Hotplug"): the active one in the mixer's
state, the others `SUSPENDED`, each with its own level and mute, and the
active one as the server's default sink; `@DEFAULT_SINK@` and `td-audio`
name the active one. A controller is told every stream plays on the
active output, in stream info and in the reply to its own create; its
create may name that output, and naming another is `NOTSUPPORTED`, since
this server places every stream on the one that plays. Each output keeps
its level across switches, and the
mix plays at the active one's. A player is shown the one sink it always
was, index 0 named `td-audio` at unity, whichever output plays, and hears
nothing of a switch. A controller switches with `SET_DEFAULT_SINK`,
captured from the pinned `pactl` naming the output by name and by number;
a NULL name is `INVALID` (upstream reads it as "the automatic default";
td has no automatic choice to return to after a switch, so it refuses
rather than guess), one no output has is `NOENTITY`, and the active one,
or one another controller switched to in the same pass, is answered
without reopening it, recorded as the human's choice all the same.
The router finds the output by sink index, and one no longer there would
be `NOENTITY`; as rescans run before requests are read, that is a guard. The
compositor and a player are answered
`NOTIMPLEMENTED`. A switch, asked for or forced by a loss, is a server
change event, a sink change event for each of the two outputs and a
sink-input change event for every stream, to whoever hears them. The
compositor hears only the sink events, and reads the default sink again
on each. Commands pipelined after a switch are answered after
it, so a server info asked behind it names the new default.
A final readable AF_UNIX queue is consumed before a simultaneous hangup;
losing the last output queues `PLAYBACK_STREAM_KILLED` for one
nonblocking attempt and
then closes, so a backpressured client may observe EOF instead of that
best-effort event.

**No microphone in v1**: empty source list, `CREATE_RECORD_STREAM`
refused with a real Pulse error, `/dev/snd` never bound into a jail, and
the limitation reported explicitly when Firefox asks. This is a
deliberate divergence from upstream, where granting the Pulse socket
implicitly grants capture. When capture lands, `td-audio` mediates it
itself: map `SO_PEERCRED` to the registered jail lineage and app id, ask
`td-portal` for consent, delay the Pulse reply until consent or timeout,
record a session or persistent decision, show a compositor-owned
recording indicator, and support revocation by corking the stream.

Kernel and QEMU: `intel-hda` with playback-only `hda-output` as the first target
(mature, and it resembles real x86 hardware, where `virtio-sound` tests
only a virtual transport), with the `CONFIG_SND*` pins in §0. Real
machines need an explicit device matrix — USB audio, and SOF/SoundWire
with firmware on newer laptops — never inferred from QEMU success.

Testing, headlessly, at four levels: golden tagstruct and pstream
vectors plus a malformed-packet corpus; an in-memory `AudioSink`
replacing ALSA, asserting exact decoded PCM, drain timing, underflow and
mixing; `CONFIG_SND_ALOOP` in the guest, playing to the loopback
playback side and reading the capture side, which exercises the real
ALSA UAPI without speakers (the daemon requires an explicit card/device
selection for this exact test PCM rather than making it the ordinary default);
and QEMU's `-audiodev wav` backend on the
host, playing a deterministic tone through HDA with only QEMU's emulated
gain/mute mixer disabled, terminating so the WAV header
finalises, then asserting rate, duration, non-silence, bounded internal quiet,
the median overlapping-window zero-crossing frequency, and high fixed-window
correlation with a sine in the narrow expected physical-output band. The
fourth level is now rung 27h's Firefox Web Audio proof, which since the
audio-control rung is judged at the 80% output the compositor's volume
keys leave, within 8% of the unity tone scaled by 0.8³; the loopback level
remains lower-level ALSA coverage.
`CONFIG_SND_DUMMY` proves only that writes
were accepted and is an error-path tool, not the oracle.

**Size: 10,000–20,000 production lines**, plus a comparable test and
fixture corpus. The two passes estimated 5.5–8k and 17–28k; the gap is
almost entirely whether the server converts and mixes or fixes one
format and serves one stream. A Firefox-only prototype can sit at the
bottom of that range by accepting cubeb's one native float shape and
converting it to the fixed sink without a general resampler — but it
would be tuned to one client's trace and not a sound server. Budget the
middle.

---

## L. Privilege separation and the threat model

| component | uid | why |
|---|---|---|
| `td-svc` | root | the supervisor |
| `td-seatd` | root, oneshot, and the `[seat-watch]` daemon (`td-seatd watch`) | assigns `/dev/fb0`, the DRM card it selects when present, and `/dev/input/event*`, at boot and, through `watch`, each event node that appears later; makes human `/run/user/1000`, compositor `/run/td-compositor/1000`, and audio `/run/td-audio`; assigns only `/dev/snd/pcmC*D*p` playback nodes and `/dev/snd/controlC*` card control nodes to `audio`, at boot, at each audio start and, through `watch`, each that appears later |
| `td-compositor` | 993 (`tdc1000`) | owns display/input devices and the private root authority endpoint |
| `td-busd` | 992 (`tdb1000`) | protected runtime and explicit kernel-UID admission |
| `td-portal` | 991 (`tdp1000`) | owns the credential store and reads a fixed read-only Downloads view |
| `td-jail` (stage 0/1) | 1000 | fully unprivileged — resolve, register, unshare. It writes only under `~/.td/app` (§B.4), where `td-firstboot` may already have placed a first configuration as the user's own files; packages are read-only store paths (§B.1) |
| `td-authd` | root | fixed human terminal and task-manager launcher; §L.1 elevation remains unimplemented |
| `td-jail` | 1000 | it *is* the boundary; it holds nothing |
| `td-audio` | **`audio`** | §K.5 — dedicated audio uid |
| the app | 1000, identity-mapped | upstream's model; see below |

The personal notebook reserves UID/GID 989 (`tdv1000`) separately from
both the human and the existing portal. The principal table admits optional
`notebook OWNER UID` tab-separated rows after sessions and before
applications. Notebook UIDs occupy the service range, must not alias any
other principal, and remain reserved after removal.
`principals-notebooks.tsv` keeps the complete retained reservation set; the
original `principals.tsv` keeps its legacy session/application rows so a
previous deployment can still boot. New readers merge both under the existing
lock, publish and sync the complete record first, then the legacy projection.
An interrupted second publication is repaired without losing reservations.
The shipped preceding deployment assigns no account or group to 989; older
readers do not enforce notebook reservations against newly tailored images.
The account has `/bin/false`, `!td-service`, no supplementary groups, and a
mode-0700 home at `/var/lib/td/notebooks/1000`. Firstboot prepares and syncs
this storage only after reservation enrollment. td-authd starts the fixed
vault service and human notebook window on separate inherited socketpairs.
Physical secure attention selects token operations; account ownership alone
never admits a vault client. See td-secret/PORTABLE.md and td-pass/DESIGN.md.

The broker runs separately from the human account. Its lineage walk
reads non-ptrace-gated PID/PPID/start-time fields and retained pidfds,
without opening a peer's root or application files. The mapped EXTERNAL
claim is only an authentication spelling; authorization retains the
external kernel UID and proven lineage. A broker compromise still
controls bus routing. UID 992 does not grant access to the human's private
files or credential store. Publicly readable content in immutable `/td/store`
remains accessible; its immutability prevents modification. The portal owns
the credential store and has a read-only mapped Downloads grant, with no
access to the remaining private human home.

Firefox runs under external service UID 65536, and td's own browser,
`web` (td-web/DESIGN.md §3), under 65540, `tda65540`. Each is the
workload account ledger's application row of its name, which firstboot
seeds with these carried rows; no passwd or group entry names an
application account, or a sandbox's or workspace's (`tdw<uid>`), and
td-login resolves either form from the ledger alone. The source-built
mail and news applications run as `tda65537` and `tda65538`, inside
td-jail, each with its own private home, runtime, cgroup and fetch service.
Claude Code's 65539 remains reserved (§W.9). The declarations name each
installed application and the ledger its account. A Flathub application the image does not
carry a row for gets one when td-software first installs it: td-authd
has td-firstboot allocate the lowest free application uid past the
carried block (from 66560) and prepare
its home, cgroup and runtime directory (td-authd/DESIGN.md, "Workload
account ledger"); its removal keeps the row. Root-configured units invoke
`td-authd application-start`, which checks the enrolled account reservation
and this policy, then uses td-login's checked credential drop. Every application uses `exec-service-as` and its application session
cgroup. No caller may choose an executable or UID through that operation.
There is no public launch listener; the launcher card starts the declared
unit through the compositor's typed request.

The jail maps each external UID to 1000 inside its private namespace.
The broker checks AUTH EXTERNAL against that kernel mapping and permits
registration only for the immutable name and exact grants assigned to the
external UID. The human UID cannot register an application. An unconfined human
connection has no application identity. An application UID outside a
registered jail has registration authority without a portal app identity.
Lineage still fixes the instance. All application homes and runtimes are
separate from the human's UID domain.

For applications assigned service UIDs, firstboot migrates legacy state into mode-0700
`/var/lib/td/applications/APP_UID`, creates the corresponding service
runtime and cgroup, and removes the old application directory. At each
launch td-authd publishes, for the account's rows of the root-only
workload grant table, idmapped views of the human's directories below
`/var/lib/td/grant-views/APP_UID` and lists them in the account's
manifest; the table seeds Firefox's and mail's writable Downloads, and
each of mail and news's own human-editable configuration directory
(td-authd/DESIGN.md, "Workload grant table"). These idmapped mounts
preserve mode-0600 files and map new writes back to human ownership.
They are nosuid,nodev,noexec; they grant no other human directory. Jail
resolution binds only the views the manifest lists, verifies their exact
source mount identity, which it derives from the mount covering the
human's home and the directory's path below it, and rejects nested
mounts outside that listed source or aliases to protected state. The
portal retains its separate read-only mapped Downloads view. It also has
one writable view, `/var/td-portal-files/1000/Opened`, of Firefox's private
mode-0700 `Opened` directory under Firefox's application home, mapping
Firefox's UID/GID to the portal's: what the portal writes there is
Firefox's on disk, which Firefox reads through its read-only `~/Opened`
grant at `/home/td/Opened`, and no human or other application identity can
read it (td-authd/DESIGN.md, "Portal handoff"). Grant preparation
and jail admission resolve the primary UID 1000 through the same bounded,
root-owned account database reader, deriving `/var/home/NAME` from its
validated name and canonical home. This lookup changes no application
assignment or grant; its exact admission rules are in `td-authd/DESIGN.md`.

Compositor public Wayland and audio admission consume the same immutable
application table; audio admits only its Firefox assignment. Human
control/readiness sockets and the private portal
Wayland listener keep their separate admission rules. Mail and news, which
run as the login user, use the human's fetch daemon. A service-account
application takes the fetch socket only from its own runtime directory,
so web has a fetch daemon at its application UID and private runtime path,
`/run/user/65540/td-fetch/socket`, and shares no connection with the
human's.
The detailed account, migration, mount and launch contract is in
`td-authd/DESIGN.md`. FIDO release and consent remain separate prerequisites.

**The claim.** Absent a kernel, namespace, seccomp, jail or
session-daemon vulnerability, a compromised flatpak app cannot read or
write outside its own `~/.td/app/<name>` and declared grants; cannot see host
processes, `/td/store`, the real `/etc`, the framebuffer, input nodes or
`/dev/snd`; cannot reach the compositor's private portal socket or other
clients' surfaces; cannot use the denied syscalls or gain privilege
through setuid or capabilities (`NO_NEW_PRIVS` plus empty caps, both read
back); cannot speak to non-portal bus names; and cannot record audio. td
does **not** claim that same-uid *unjailed* processes are isolated from
each other; that a kernel bug in the allowed syscall surface cannot void
the jail; that network traffic or
network-namespace metadata is mediated when `shared=network` is granted;
that a malicious publisher is contained beyond the jail; or anything about
side channels, resource exhaustion, or the profile-data persistence in §B.

That shared namespace includes abstract AF_UNIX names and makes td's
interfaces, routes, socket rows and other network state visible through the
jail's fresh `/proc/net`. The td-busd and compositor-private-portal endpoints
use filesystem socket names, so their unmounted paths remain unreachable.
Other td services, including IP listeners, may be reachable through the
shared-network grant and continue to rely on their own authentication. Moving
session authority to an abstract listener would place it inside this grant and
must revisit that claim before landing.

**Nor that an app without `shared=network` cannot reach the network.**
`.OpenURI` hands an `http`/`https` URL to the browser with no dialog
(§E), so a URL is an egress channel and its query string is the payload.
Upstream has the same shape and this is recorded rather than fixed:
closing it means either prompting for every URI — which trains the
click-through §L.1's threat table exists to avoid — or refusing an
application the one thing users most expect it to do. What the claim
list must not do is imply a network boundary that `.OpenURI` walks
around.

---

The source-built `td-taskmgr` is a system inspection tool, launched by the
fixed private authority request 07 as the human user after credential and
session-cgroup validation. The image ships its complete recipe output,
including its debug companion, and a `/bin/td-taskmgr` link. It retains
the system PID view outside application namespaces. It receives no root
credentials, capability grant or authority channel; process controls use
ordinary kernel permission checks. The compositor exposes its Task Manager
card only in authority mode. This does not add an elevation operation.
td-editor and td-photo are launched by fixed requests 08 and 09 under the
same checks, starting in the account home rather than at `/`, each with its
own card in authority mode; td-review by request 0a, the same way, with
its fixed `--choose-repo` so the human picks the repository (see
td-authd/DESIGN.md); td-dua by request 0b, the same way, scanning the
account home; td-agent by request 0c, the same way, with its runtime
directory and the image's td-jail and td-txt named in its environment,
running its tools through the workspace kind (§C); td-software by
request 22, under the same checks but from `/` as the task manager is,
with the compositor's control socket named in its environment
(td-software/DESIGN.md); and td-mixer, the sound panel (§K.5), by request
30, the task manager's shape: no argument, the display alone added, from
`/`. It is an ordinary controller of td-audio's socket, which admits the
human's uid as one already, so its SOUND card and the bar's audio field
add ways to start, not a new reach.

### L.1 Elevation — consent without a secret

**Not part of the application layer**, and specified here because this is
where the question was decided. `td-authd` is a system component; whoever
owns `td-svc` and `td-compositor` builds it. Applications are among its
*non*-users deliberately — but the reason has to be stated precisely,
because a draft said "launching or updating one changes no machine state
that needs authority" while §W.2 said applying an application update
needs exactly the authority `td-authd` has. **LAUNCHING** one changes no
machine state, which is the claim that matters here: it is what keeps
the prompt rare, and rarity is most of what makes consent mean anything
(§L.1's own fatigue row). **INSTALLING OR UPDATING** one writes a system
location, and when the deferred tier of §W.2 arrives it arrives as an
enumerated operation in the table below, beside `deploy-publish`. Today
neither exists, which is why the tension went unnoticed: an application
update IS a deployment, and deployments are already in the table.

Ordinary elevation requires **protected consent without an account
password** (`AGENTS.md` principle 7). Changes to unlock credentials and
recovery policy additionally require fresh hardware-backed PIN verification
under [td-install/ENCRYPTION.md](td-install/ENCRYPTION.md), and for login
keys under [td-login/TOKEN-LOGIN.md](td-login/TOKEN-LOGIN.md). A password
and a consent prompt answer different questions. A password asks *does this
person know the secret* — which malware holding the person's session can
also answer, having watched them type it. A consent prompt on a path
software cannot reach asks *is a human deliberately approving THIS
operation right now* — which malware cannot answer at all. UAC is the
shape; its secure desktop is the part that matters.

**Scope, decided by the maintainer and load-bearing for everything
below: physical access to a booted, unlocked machine is NOT in the threat
model.** An attacker at the keyboard can elevate, and that is accepted
rather than solved. What this defends against is **software in the
session** — a rogue or escaped application acting without the operator.
That is what makes the cheaper primary mechanism the right one rather
than a compromise.

#### The prerequisite, without which none of it works

The compositor runs at dedicated UID 993, the portal at UID 991, the
broker at UID 992 and applications at distinct assigned external UIDs.
The root authority pins the compositor's kernel sender over its private
channel. Unprivileged human-UID processes cannot ptrace that service or
read its input/display devices. Presented request binding and
token-mediated consent remain prerequisites for elevation.

> **`td-compositor` must NOT share a uid with anything an application can
> become.** That means per-app UIDs (§L) *and* the compositor at its
> own uid. A hard prerequisite, not a refinement: elevation must not ship
> before it.

Two mechanisms then carry the channel, and both are needed. The
compositor↔`td-authd` link is a **socketpair created by root `td-svc` at
startup** and handed to each side at spawn — authority by possession of a
descriptor no other process can obtain. And each side **pins its peer
with a pidfd** rather than trusting a reusable pid. A dedicated uid alone
would not survive the missing descriptor; the descriptor alone would not
survive same-uid `ptrace`.

**Descriptor delivery is available through td-svc's `pair-exec`**, a
second literal daemon argv in one non-console unit. Its coordinator
creates a private socketpair and gives each peer its own endpoint on fd 0
after the supervisor establishes cgroup placement, process recording and
its waiter. Teardown retains pinned cgroup controls and waits for the old
subtree to empty before restarting; see `td-svc/DESIGN.md` §4. Identity
changes use td-login's literal `exec-service-as` path with a dedicated
service account. The uid-1000 login path is ineligible: it moves into the
application session cgroup, outside the paired service's leaf. This does not
provide arbitrary fd-number assignment or named socket activation.

The compositor client and root terminal-launch authority run as a paired
image service. The client pins the root sender before
starting workers, then owns the endpoint in a bounded serial worker; input
queues only a terminal launch. The root launcher verifies the enrolled session
and starts the human terminal through td-login. Neither exposes a consent,
secret-release or elevation API. A separate `channel-check` diagnostic
proves only transport.
`SO_PEERCRED` on the delivered socketpair identifies its creator, not the
eventual holder of the opposite endpoint. The transport instead pins a live
kernel-supplied `SCM_PIDFD` and checks `SCM_CREDENTIALS` on every receive;
another sender, even a child inheriting the stream after the greeting, is
refused. Trusted startup must complete the greeting before any fork, worker
startup, or descriptor delegation: the first sender is pinned, and the
transport alone cannot recover the intended peer after early delegation. The
root creator and configured sender uid are separate checks. See
`td-authd/DESIGN.md` for framing, deadlines, descriptor ownership and proof.
This enables ordinary terminal launches, with no consent path.

#### Device ownership and secure-path prerequisites

1. **Device access belongs to the compositor.** `td-seatd` assigns mode-0600
   `/dev/fb0`, the DRM card it selects when the machine has one, and
   `/dev/input/event*` to UID/GID 993, and its `watch` daemon gives each
   event node that appears later the same assignment
   (td-compositor/DESIGN.md, "Input hotplug"); a late node is root-owned
   until then. The human identity has no supplementary membership in the
   compositor group. A required boot probe runs as UID 1000, verifies the
   assigned metadata, and requires `EACCES` when opening each node. Missing
   devices or an unexpectedly successful open fail the probe and deployment
   health. The boot oracle separately requires
   `TD-COMPOSITOR-DEVICES-PRIVATE`. Deployment reboot discards pre-cutover
   open descriptors. This requires no `EVIOCGRAB`; processes at the
   compositor's own UID are inside the same trust boundary.
2. **`.Screenshot` and `capture_output` remain planned.** Every future
   capture path must exclude trusted prompt pixels by construction. Ordinary
   scene rendering excludes the private painter; display rendering uses it.
3. **`TIOCSTI`/`TIOCLINUX` are not the input-injection defence.** They
   are terminal injection, denied inside the *application* filter, and
   say nothing about `/dev/uinput`, virtual-keyboard or input-method
   protocols, emulated devices, or a compromise of any other uid-1000
   session component.

**Trusted input therefore needs its own roster** — an enumerated list of
every way an event can enter the compositor, everything not on it denied.

One entry is a genuine conflict inside this document. **§S deliberately
specifies synthetic input injection** on the private compositor socket so
an agent can drive the desktop; if that can reach a prompt, the prompt
authenticates a program. So **injected events are tagged at their source
and are never accepted as consent** — the prompt reads only events the
compositor took from evdev. Stated the useful way round: *the agent may
operate the machine, and may not authorise a change to it.*

#### Shape

```
requester ──request──▶ td-authd (root)
                          │  identity from SO_PEERCRED + lineage (§D),
                          │  never from anything the caller claims
                          ▼
                    td-compositor ── prompt on the secure path
                          │          exclusive input for its lifetime
                          ▼
                    human approves ─── physical secure-attention chord,
                          │            operation-specific confirmation
                          ▼
                 td-authd PERFORMS the named operation itself
```

The trusted-main remote administrative path is specified in
`td-update/ADMIN.md`. Its separately enrolled SSH key grants fixed-policy
updates and reboot without a compositor or fresh physical consent. This is
an explicit exception to properties 3, 5 and 6 below, which continue to
apply to local interactive elevation. Root SSH and arbitrary privileged
commands remain refused. The root admin service builds as its separate
service identity, and installs only that job's validated result.

#### Six properties, each load-bearing

1. **Enumerated operations, never a shell.** A fixed table of named
   operations with typed argument schemas — `deploy-publish`,
   `deploy-rollback`, `set-hostname` — *performed by `td-authd` itself*.
   It never returns a privileged handle, never spawns a process the
   requester controls, and there is no `elevate <argv>`. This is the
   biggest divergence from UAC and the one that matters most: UAC
   elevates a *process*, so every bug in it is a bug at high integrity,
   and its auto-elevating signed binaries have been the source of bypass
   after bypass. An operation table is reviewable the way `UNSAFE.md`'s
   rosters are.
2. **Identity comes from the kernel** — `SO_PEERCRED` plus §D's lineage
   walk, `Unknown` denied. A rogue application cannot present itself as
   another *process*, because the pid is the kernel's answer rather than
   its own. The stock broker also binds the application name to the
   external UID and immutable grants, so another application cannot
   supply a different name for the prompt. A compromised launcher retains
   its own application's identity; it gains no different assignment.
3. **Consent is bound to the request, and binding is not just hashing.**
   One operation, one requester, one argument set, once. No remembered
   answers, no "don't ask again", no grace window. Hashing an argument
   does not bind the object it names — a requester can swap a symlink
   between approval and use — so security-relevant objects are **opened
   before the prompt and carried as pinned descriptors**, the prompt
   displays their canonical resolved meaning, and the operation acts on
   the descriptor rather than re-resolving the path. **A descriptor pins
   an INODE and not its contents**, which is the correction review made
   to that sentence: a regular file stays writable through any other
   descriptor, and a directory fd says nothing at all about what is
   under it, so a requester could still change what it got approved for
   between the prompt and the operation. What closes it is that
   `td-authd`'s arguments are **content-addressed store paths**, which
   are immutable by construction and are the thing the operator was shown
   — a hash, not a location. Any future operation whose argument is a
   mutable object must carry a digest computed over the same descriptor
   and re-verified at use, or it does not belong in the table. The one
   operation whose target is resolved after approval, `admin-update`,
   carries no argument object at all: two typed flags choose a job of
   the admin service, whose target is fixed by installed policy (a
   signed release under the machine's publisher trust, or upstream
   main that must extend the last one built), never by the requester,
   and the prompt says so (`td-update/ADMIN.md`, "Local consent"). The
   nonce is **consumed atomically before the operation starts**, so a
   retry is unambiguously a new request.
4. **Authorization is separate from consent.** The table says what may be
   elevated; it does not say who may approve it. `SO_PEERCRED`
   identifies the requesting process and protected input supplies consent;
   neither grants the approving principal permission to publish a deployment.
   So `td-authd` carries an **operation-to-principal policy**, consulted
   *before* any prompt is shown, living with system configuration rather
   than in any user's home. **td is not single-user**: a family machine's
   accounts do not all get to publish a deployment, and that asymmetry is
   why elevation exists on such a machine at all. The single-operator
   case is that table with one row, not a different design.
5. **The prompt is the compositor's, exclusively.** Not a client surface.
   For its lifetime the compositor takes exclusive input, draws above
   everything, and delivers those events to no client.
6. **Fail closed.** No seat, no compositor, a remote or headless session,
   a `td-authd` that cannot reach the secure path — each is a refusal
   with a named diagnostic, never a fallback to a weaker check. A
   mechanism that degrades to a password under pressure is a password
   mechanism.

#### What proves a human is present

The paired stock compositor reserves **Ctrl+Alt+Esc**, and
**Ctrl+Alt+Delete** beside it, for an opaque,
compositor-owned screen. The evdev adapter enters it before client,
launcher or help bindings; it withdraws keyboard/pointer focus and
grabs. It shows a menu of one-letter operations and approves only what
`td-compositor/DESIGN.md`, "Physical secure attention", specifies for
each. Direct development mode leaves the chord alone.

Escape requests cancellation and displays `RELEASE KEYS AND BUTTONS` while
known held input drains. Device loss clears its contribution without itself
cancelling an open screen. The adapter rejects stale kernel events and
quarantines each device's first completed report after cancellation; this
can discard a first fresh report too. Its exact clock/report boundary and
hardware buffering limits are specified in `td-compositor/DESIGN.md`.
Failed transitions retain capture and attempt a full private repaint.
Ordinary rendering excludes private pixels; a future capture must use that
path. Only display rendering includes the trusted screen.

The following ordinary-consent mechanism remains planned. Secret-store
release and writes additionally require the enrolled FIDO2 assertion in
§W.4; keyboard consent cannot replace that assertion. Disk/session unlock
and protector changes follow `td-install/ENCRYPTION.md`.

**The primary mechanism is a compositor-reserved key combination**, not a
security key — the classic secure attention key, chosen over hardware for
convenience rather than settled for: a token the operator must find and
touch for every system change is a token they will leave plugged in.

1. A requester asks `td-authd` for an operation.
2. The compositor posts an unobtrusive notice naming the requester and
   the operation. The notice grants nothing.
3. The operator presses the **reserved combination**, which the
   compositor never delivers to any client and no client may bind.
4. The compositor switches to the prompt, holding input exclusively.

That gives a **user-invoked path to a known-genuine prompt**, which
Windows' secure desktop lacks. A fake prompt can be drawn at any time but
cannot receive the reserved combination, so an imitation harvests
nothing.

**Approval is Enter, by the repository owner's choice.** The prompt
asks for nothing a fake prompt could not also ask for: Enter, pressed
first and after a short settle ("The v1 operations", Consent). What
stands between a rogue application and consent is the reserved
combination the person presses themselves and the selection letter after
it; a reflexive Enter that lands on a real prompt the person opened
approves it.

**A security key remains optional and stronger**: a full assertion over a
domain-separated, versioned, length-prefixed canonical encoding of the
complete request. It is not *authentication* by itself unless UV is
enrolled — CTAP2 user presence proves possession; `clientPin` or an
on-authenticator biometric additionally verifies the user. Hardware-backed
PINs are permitted by principle 7; disk unlock and protector changes require
the PIN policy in `td-install/ENCRYPTION.md`. A PIN-less key means *whoever
holds the key may elevate*, consistent with physical access being out of
scope. The compositor's input path
covers evdev, while security keys accept commands over hidraw. Firefox's
direct USB FIDO access permits concurrent opens and commands on keys
visible to it, including keys used for td authentication. td-owned
workers serialize with one another through a root-private advisory lock.
Use a separate key for td authentication and connect it only when needed
if browser access to that key is undesirable ("Using a website passkey in Firefox").

**Current credential consent is specified in §W.4.** Physical selection,
immutable presentation and a token assertion now mediate credential writes,
enrollment and release. The broader operation vocabulary here remains a
target; the compositor's Enter confirmation is live for
`deploy-rollback`, `set-hostname` and `deploy-publish`, the elevations
production performs (L3 to L5 below).
The kernel now carries USB PCI xHCI, generic HID,
USB HID and hidraw. The root-only worker implements the narrow CTAP HID
transport described in `td-secret/DESIGN.md`; it does not grant consent.
USB keyboard interfaces follow the compositor's seat-assigned roster, at
startup and through hotplug, including the separate OTP interface of a
composite token, which secure attention never selects or confirms with
(`td-compositor/DESIGN.md`, "Physical secure attention"). Physical input
hardware remains trusted; keyboard events never prove a FIDO assertion.

#### The v1 operations

It says what the first operations are and why; the elevation
increments below (L1 to L7) build them, and each part stays a target
until the increment named for it lands with its evidence. So far the
consent descriptions (L1), the compositor's Enter confirmation
(L2), `deploy-rollback` with the principal table (L3), `set-hostname`
with its intake and backoff (L4) and `deploy-publish` with the update
queue's backoff (L5) exist. Time management shares the protected settings
queue and has its own `manage-time` grant, as extra volumes have
`manage-volumes`. The protocol,
encodings and write rules are in
`td-authd/DESIGN.md`, "Elevation operations"; which key presses
confirm is in `td-compositor/DESIGN.md`, "Elevation consent".

| operation | how it arrives | arguments, as shown | what root performs |
|---|---|---|---|
| `deploy-rollback` | the attention menu's `B`; there is no requester process | the full current and previous deployment IDs, which root reads from the `boot/current` and `boot/previous` selectors under the read-only `/run/td-volume/td` | `/bin/td-boot on-volume rollback /run/td-update CURRENT PREVIOUS` |
| `set-hostname` | a typed public intake modelled on the update queue, with a notice; the attention menu's `H` selects it | the new name, a `Hostname` parsed by the shared `td-firstboot/src/hostname.rs`, beside the old name | root writes `/var/lib/td/hostname` canonically |
| `deploy-publish` | the update queue (request 19), with a notice, and the menu's `I` | the full deployment ID of a locally built system | `/bin/td-update apply-operation ID` |
| `replace-publisher` | `td-admin trust-publisher` queues a typed settings request; H selects it | the complete public-root SHA-256; future-release authority and version-history reset | `/bin/td-admin accept-publisher SHA256` |
| `manage-time` | `td-time` queues a typed settings request; the menu's `H` selects it | exact UTC timestamp, timezone identifier, or automatic on/off | `/bin/td-time apply ACTION VALUE` |
| `manage-volumes` | `td-disks` queues a typed settings request; the menu's `H` selects it | the volume's name, filesystem UUID and kind, and whether its programs may run | `/bin/td-disks apply add\|remove ...` |
| `admin-update` | `td-admin update` or `update-from-source`, run locally, queues a typed settings request; the menu's `H` selects it. The menu's `U` starts trusted main's, without reboot, with no request or prompt | signed release or trusted main, and whether it restarts | `/bin/td-admin submit update\|update-from-source [--no-reboot]` |

**`deploy-rollback`.** The person opens secure attention and presses
`B`; nothing outside the compositor asks, so there is no requester to
rate-limit. The prompt shows both IDs in full and that the change takes
effect at the next restart. The guarantee is that the rollback acts only
on the exact pair shown: if an update or another rollback has moved
either selector since, it refuses rather than undoing that change
unseen. `td-authd/DESIGN.md` states how. On an enrolled machine
`previous` carries the login-tier marker even if it predates enrollment,
since enrollment requires the marker of both selectors and td's update
consent keeps a deployment that cannot read the record out of both
afterwards (`td-login/TOKEN-LOGIN.md`, "Deployments").

**`set-hostname`.** `td-authd request-hostname NAME` queues one request
on a root intake. The client tells its caller, and the attention menu's
row tells the person, that a hostname change waits; that notice grants
nothing. The prompt shows the old name beside the new one. After consent
`/etc/hostname`, a link to the written file, reads the new name at once.
The kernel name, `/etc/hosts` (td-netd writes it from its boot-time
`loopback` and `up` runs, and its daemon again only when the kernel name
changes) and every application jail (td-jail copies the
kernel name) keep the old name until the next boot, whose `hostname`
unit activates the new one and reports `TD-HOSTNAME-READY NAME`. Until
that restart `/etc/hostname` and the kernel name disagree, and the
prompt says a restart completes the change.

**Consent.** The same for every v1 operation: Ctrl+Alt+Esc, the menu's
letter, the request's rows, then Enter. The one exception is the menu's
`U`, principle 7's fourth: its single press starts `admin-update`'s
trusted-main job without reboot, and no rows or Enter follow
(`td-update/ADMIN.md`, "The attention menu's U"). The first counted key press after
the prompt is on glass decides: Enter at least 500 ms after presentation,
with no Ctrl, Alt or Super held, approves; any other key, or an Enter
inside those 500 ms, ends the request as Escape does. Only a fresh
physical press from a keyboard secure attention reads counts; a press
before the prompt is on glass, a key held from before it, a repeat and
any injected input never approve; modifiers alone and the brightness
keys are not counted, every other key is. Presses are taken in the
order they are read, except that another keyboard's key other than
Enter, stamped before an approving Enter and read before the commit (or
a login step's successor), still ends the request
(`td-compositor/DESIGN.md`, "Elevation consent"). A queued request's
retries are bounded by its intake's backoff.

What this gives up is any defence against a habituated or primed Enter
on a prompt the person opened: a fixed key cannot tell a reflex from a
decision, and the settle only stops an Enter already in flight when the
prompt appears. What remains is that the person must invoke the
reserved combination and choose the operation's letter, that the
prompt shows the exact request root will perform, and that nothing but
a fresh press on a readable keyboard approves. The first-key rule keeps
a security key's OTP interface from approving even where the compositor
fails to exclude it (`td-compositor/DESIGN.md`, "A security key's own
keyboard"): it types modhex letters before its Enter, so its first
letter ends the request. That exclusion now carries more weight: a
missed device whose static-password slot was reprogrammed to type a bare
Enter would approve a prompt the person opened. What such a device
keeps besides is selecting `B`, `H` or `I`, all modhex, and `U`, which
has no prompt: on the menu every letter, digit, `-` or space it does not
bind ends the lifetime unchosen, and `U` counts only half a second after
the menu is on glass, so a missed device starts an update only when the
first character it types is `u` and arrives that late, as a public ID
or static password beginning with it would. Consent is the
same with or without an enrolled login key: a login-key assertion over
the request is deferred, and nothing here claims one.

**Backoff.** Every intake a requester can queue on rate-limits
unapproved requests with a backoff that survives a new generation and a
reboot: the hostname intake from L4 and the update queue from L5
(`td-authd/DESIGN.md`, "Elevation operations").
`deploy-rollback` has no requester and needs none.

**Principal table.** Before any prompt, td-authd consults a root-owned,
immutable file in the deployment image, `/etc/td-elevation.tsv`, mode
0444 like `/etc/td-principals.tsv`. A missing, malformed or unreadable
table, or no row granting the operation to the session owner and, for a
queued request, to its requester, refuses with a named diagnostic
(property 4). Its v1 row is "UID 1000 may perform every v1 operation":
`deploy-rollback` from L3, `set-hostname` from L4 and `deploy-publish`,
today's update installation, from L5, followed by `manage-time`,
`enroll-admin-key`, `manage-volumes`, `replace-publisher` and
`admin-update`. Each authorizes one reviewed setting or, for
`admin-update`, one fixed admin service job, never arbitrary root
execution; `td-time/DESIGN.md` defines clock and RTC policy and
`td-disks/DESIGN.md` which volumes mount. A machine with other rows
builds them into its own image; no user's home or setting adds one.

**Live installation.** Trusted boot media uses the isolated installer's
final review to confirm erase or preserve mode. It does not open secure
attention. Root still validates the source, admits only the wizard's
UID 990 and retains the exact plan and exclusive disk claim; the wizard
and ordinary input are trusted here. This exception grants no installed
application an elevation path (`td-install/INSTALLER.md`).

**Recovery.** When consent is unavailable (no seat, a compositor that
cannot reach the secure path, a refusing table) the operations refuse;
nothing falls back. No running td system grants root: no login reaches
root, a failed boot offers no console shell ("Administration today"
below), and the live medium's session is as unprivileged as any other.
What remains is td-boot's automatic rollback, which consumes a boot
attempt before kexec and returns to `previous` when a deployment's
attempts are exhausted (`td-install/DESIGN.md`), or physical access. At
the machine, an external recovery environment that can mount the volume,
such as another operating system the firmware starts, repairs it; so
does td's own kernel started with load options edited at the firmware,
since a later `init=` or `rdinit=` overrides td's built-in command line
and both initramfs carry `/bin/sh`. Either opens an unencrypted volume.
An encrypted volume opens only with its recovery key: edited load
options change what a device-bound protector measures, so it does not
release (`td-install/ENCRYPTION.md`). `td-login/TOKEN-LOGIN.md`'s
"Recovery" names the login-state repairs made that way. A backoff file
root cannot use blocks updates and renames until it is repaired the same
way (`td-authd/DESIGN.md`, "Elevation operations", Backoff).

**Update installation and login-key disclosures take Enter.** Since L5
`I` selects a queued update, `deploy-publish` in the principal table,
and Enter on the fully presented prompt, under Consent's first-key rule,
installs it (`td-compositor/DESIGN.md`, "Elevation consent"). The
login-key disclosures, enrollment's and the one-key and remove-every-key
removal disclosures (`td-login/TOKEN-LOGIN.md`, increment 5's A4), take
the same Enter on the operation's first step, live since that
increment's A5 admits a write. The live medium's whole-disk
installation, which `I` selects on a live boot, keeps its own fresh
Enter: it runs on the live medium, before any installed principal
exists, so there is no principal table to consult.

#### Threats a consent dialog invites

| threat | answer |
|---|---|
| **Prompt fatigue** — a rogue app requests repeatedly until the user approves to stop it | Rate-limit every intake a requester can queue on, with a durable backoff and a denial count ("The v1 operations", Backoff); and above all keep the legitimate prompt RARE, which is why application launch never routes through it |
| **Confused timing** — a request fired as the user reaches to approve another | Requests QUEUE rather than stack, the prompt names the requester, and a new request cannot replace a displayed one. A prompt appears only after the person's own reserved combination and letter, and the 500 ms settle discards an Enter already in flight; a reflex Enter after that approves ("The v1 operations", Consent) |
| **Fake prompt to train the habit** | An imitation cannot receive the keystroke while the real prompt holds input, and the real prompt opens only from the reserved combination. A habit of pressing Enter is not answered: approval is Enter by choice ("The v1 operations", Consent). NOT answered by "a touch goes to the token regardless of what is on screen" — that same fact is the hidraw race above |
| **Input-focus theft** | Exclusive input for the prompt's lifetime; no client receives those events at all |
| **Elevate-a-shell** | Structurally impossible — no operation returns a process, and the table is enumerated |
| **Replay of a captured approval** | The assertion covers requester, operation, pinned arguments and a nonce, **length-prefixed rather than concatenated** (or `("a","bc")` and `("ab","c")` collide), and the nonce is consumed before the operation starts |
| **The requester lies about what it is** | It never says which PROCESS it is — that is `SO_PEERCRED` plus lineage. It does say which APPLICATION, and §D binds that name to the assigned external UID and immutable grants. A draft wrote this row the other way round, claiming an escaped app is "promoted to `Unconfined`" where the prompt can only say "a process"; under §E's own definition that is wrong, because an escapee is still a descendant of a live registered stage-2 pid and resolves `Jailed` — the filter denies `unshare`, `setns` and `clone(CLONE_NEWUSER)`, and killing PID 1 of a pid namespace kills the namespace. The exposure is the id, not the lineage |
| **Walk-up attacker at an unlocked session** | **Out of scope by decision.** A password model would resist it and this one does not; that is the accepted trade. A screen lock is where to address it, and it belongs to the session rather than to elevation |
| **Prompt spam from an unidentifiable requester** | **Partly unanswerable as specified.** Rate-limiting assumes a stable requester identity, and `Unconfined` code can fork a fresh process per request. Rate-limit the jailed case per app id; for `Unconfined` the limit can only be global, which degrades into denying elevation to everyone while an attacker spams. The v1 intakes are already global: each queues one request at a time and keeps one backoff for the whole intake, whoever asks |

The session lock the walk-up row calls for is specified, as a target, in
`td-login/TOKEN-LOGIN.md`.

#### What this design excludes and costs

**Deliberately NOT in this design**: a `sudo`-equivalent running an
arbitrary command; remembered or timed authority; per-application
allow-lists that pre-approve anything; auto-elevation by signature or
path; account-password recovery; and a policy language — the operation
table is code, reviewed as code. Hardware PIN and recovery policy belong to
`td-install/ENCRYPTION.md` and, for login keys, `td-login/TOKEN-LOGIN.md`;
the application-secret policy remains in §W.4.

**Cost, honestly.** The credential operation adds a root authority, typed
request intake and hardware transport to the trust surface. It grants only
the credential operation specified in §W.4; broader elevation remains
unimplemented and supplies no account-password prompt.

#### Administration today, and retiring the escape hatch

**What administers a td machine today.** No td-login front end can
raise privilege: `creds::may_switch` refuses a caller that is not root
in all four uid columns (`td-login/THREAT-MODEL.md` §4), so each is a
root-only privilege drop, and since L6 there is no `su`. Root-run
boot-health probes, thirteen `/etc/bootsuccess` legs, the
`TD-LOGIN-RUN-OK` one among them, and the network self-test drop to the
primary account through `exec-primary`. Since L7 root has no login at
all: its password field is `!`, which every td-login path refuses, and
neither SSH form admits root (`td-login/TOKEN-LOGIN.md`, "SSH"). Root
runs only what td-svc and the image start as root.

Nor does a failed boot open a root shell. When `switch_root` refuses
the new root, or `/etc/inittab` is unreadable or yields no jobs, td-init
reports the cause on the console and PID 1 returns, which panics the
kernel (`Outcome` in `td-init/src/main.rs`), as the deployment
initramfs's own refusals do. td's `panic=-1` reboots at once: a pending
deployment spends a boot attempt and is rolled back when they are gone,
and an acknowledged one, which has no countdown, reboots until it is
repaired from outside (`td-install/ENCRYPTION.md`'s account of the same
loop). A live medium has no countdown either, so a broken one reboots
until it is replaced. Only a later `panic=0` on the command line would
leave the panic on screen.

Administration is the session owner's three consent operations: since L3
`deploy-rollback` returns the machine to its previous deployment, since
L4 `set-hostname` renames it, and since L5 `deploy-publish` installs a
locally built update. Each is one enumerated operation that root
performs after its Enter, and none raises privilege beyond it
("The v1 operations"). When consent is unavailable, recovery is the
automatic rollback or physical access ("The v1 operations", Recovery).
The server profile (`server-x86-64`, td-svc/DESIGN.md §10, "Profiles")
runs no td-authd and offers none of these operations: it is administered
by building a new image and replacing the machine, and its unattended
recovery is that same automatic rollback. Its SSH login is the
unprivileged primary account, with the keys its persistent volume was
provisioned with and, in the ordinary form, the account's own.

**Retiring the escape hatch.** The escape hatch was root's remaining
administrative surface: the `su` applet, root's empty shadow field, root
SSH, and td-init's console shells. L6 removed the first and L7 the rest.
Both steps landed only after `deploy-rollback` was live (L3), so no
build is left without an administrative path.

1. **L6 deletes the `su` applet** and its `/bin/su` link; it has
   landed. Its probes moved to `td-login exec-primary -- /bin/sh -c
   '…'`, which differs from a non-login `su` in three ways
   (`td-login/THREAT-MODEL.md` §5): the environment holds only the five
   identity variables, where `su` kept the caller's and overwrote five;
   the working directory is `/`; and `SHELL` is the account's shell. A
   recipe unit test,
   `every_primary_probe_reads_only_what_it_assigns_or_its_identity`,
   holds each moved probe body to reading only `HOME`, `USER`,
   `LOGNAME`, `PATH` or a variable a bare top-level statement of the
   body assigned first, flags any read of `$SHELL`, whose value
   changed, and fails any body using a shell construct it does not
   model, a nested shell among them unless it is handed exactly `-c`
   and a literal script that expands nothing and passes the same scan.
2. **L7 locks root**; it has landed. Root's password field is `!`, which
   every td-login path refuses, and the SSH server denies root
   (`td-login/TOKEN-LOGIN.md`, "SSH"). td-init's two console shells, the rescue shell PID 1
   started when an applet returned and the built-in inittab's respawned
   console shell, are gone: each failure now fails the boot (above).
   Boot-health probes run as root under td-svc and need no root login.
   L7 deleted the `TD-OPENSSH-ADMIN-ROUNDTRIP` leg, which tested a path
   that no longer exists, and put the refusal evidence,
   `TD-ROOT-SSH-REFUSED` and `TD-SU-ABSENT`, in the same stock-image
   `/etc/bootsuccess` run under the autotest token, which
   `native-boot-system` and `native-install-system` drive;
   `td-login/THREAT-MODEL.md` §8 states each marker's conditions. The
   root key the refusal fixture seeds (`stage_root_ssh_refusal_fixture`
   in `qemu_boot.rs`, and `td-install-qemu-test`'s
   `seed_system_autotest` for an installed volume) stays in the
   persistent authorization file as that evidence. Nothing else uses
   it; a later test that needs root in the guest uses a root-owned
   fixture unit in the test-only system image, as `qemu-login-system`
   does, whose fixture likewise finds a root key it appends refused in
   both forms. The stock image has no root login at all.

**The rollback window.** Root login is never re-enabled on an L7 or
newer deployment, and that is the whole of the claim. While a deployment
older than L7 is `previous`, rolling back to it, by `deploy-rollback` or
by the automatic rollback, restores what it carried: root's empty shadow
field and `PermitRootLogin prohibit-password`, so any root key in the
persistent `/var/lib/td/ssh/authorized_keys` admits root over SSH again;
td-init's console rescue shells; and, from a deployment older than L6,
`/bin/su`, with which the automatically logged-in console account
becomes root with no key at all. The window closes when a second L7 or
newer publish displaces that `previous`, so a machine updated from such
a deployment publishes again promptly. Operators remove root keys from
that file before upgrading; afterwards no td deployment lets anyone edit
it, and only physical access can ("Recovery" above). At every boot
firstboot reports how many keys the file holds and warns on the console
while it holds any.

`td-login/TOKEN-LOGIN.md`'s increment 5, which activates login-key
enrollment, followed L7 and has landed: its A5 admits enrollment,
addition and removal from the attention screen's `K`.

#### Elevation increments

The workstream's commits, in landing order. Each is one landing, and
none repairs an earlier one. Each amends the documents whose current
statements it changes, including those named here. L0 to L7 have
landed.

- **L0**, documents only: this specification. Nothing ships.
- **L1**, the consent codec, inert: consent tags 11 (`deploy-rollback`)
  and 12 (`set-hostname`) (`td-authd/DESIGN.md`, "Elevation
  operations"). It amends
  `td-secret/DESIGN.md` (tags its workers reject), whose shared codec
  then decodes both tags. After L0.
- **L2**, the compositor's elevation confirmation, inert: freshness
  rules generalised from physical installation confirmation, and the
  menu letter `B`, which production refuses until L3
  (`td-compositor/DESIGN.md`, "Elevation consent"). After L1.
- **L3**, `deploy-rollback` live: the principal table and its UID-1000
  row, request `1d`, nonce and key, presentation `13` then commit `14`,
  the menu's `B` row, the compositor's reading of `9d` and the success
  screen,
  the spawn with td-boot's new CURRENT and PREVIOUS operands, a QEMU
  phase that approves on the presented prompt, and integration
  evidence. It
  amends `UNSAFE.md` §16, whose confinement-pinned fixed child argv the
  td-boot spawn joins, and `td-secret/DESIGN.md` (`login_tier.rs`'s
  selector reader in td-authd). After L2.
- **L4**, `set-hostname` through its typed intake, request `1e`, the
  menu letter `H` with its row, `9e` and its success screen, and the
  intake's backoff, with the next boot's
  `TD-HOSTNAME-READY` as its oracle. It amends `UNSAFE.md` §16 (the
  intake is a further `secret_sys.rs` transport consumer),
  `td-secret/DESIGN.md`'s consumers of that transport, and
  `td-install/INSTALLER.md`'s hostname contract. After L3.
- **L5**, update installation moves to the elevation confirmation,
  atomically, gains the update queue's backoff and becomes
  `deploy-publish` in the principal table; the live disk installation
  keeps Enter. It amends td-authd's "Consent for a locally built system"
  and the disk intake's "as for an update", the compositor's "Physical
  installation confirmation", `td-install/DESIGN.md`'s "Privileged
  local installation mechanism", `td-login/THREAT-MODEL.md` §3,
  `td-secret/DESIGN.md`'s tag-5 note, and `td-update/DESIGN.md` with its
  `qemu-update` oracle. After L3.
- **L6**, the `su` applet deleted and its probes moved to
  `exec-primary`, with the probe-variable test and integration evidence.
  It amends `td-login/THREAT-MODEL.md`'s introduction, §1's A3 and
  fixture paragraph, §3's forced-path `su` column and its consequences,
  its enrolled-machine paragraph and applet roster,
  §4, §5's non-login `su` paragraph and §8; `UNSAFE.md` §4;
  `td-svc/DESIGN.md`'s handed-off leaders; `td-install/INSTALLER.md`'s
  boot-health probes; §D's "eighth `su` block" and this section's
  account of today; and `AGENTS.md`'s principle 7 paragraph. After L3.
- **L7**, root locked, root SSH refused in both forms and td-init's
  console shells retired, with the roundtrip's deletion, the refusal
  evidence and the rollback window above. It amends the principle 7
  paragraph of `AGENTS.md`, `td-login/THREAT-MODEL.md` §1, §3 and §8,
  `td-login/TOKEN-LOGIN.md`'s "SSH", "Cutover", "Recovery" and its
  other statements of L7 as pending, this section's account of today
  and Recovery, `td-install/INSTALLER.md`'s SSH policy and recovery
  paragraphs, `td-install/ENCRYPTION.md`'s item 9, its live-medium
  repairs and its upgrade oracle, `td-svc/DESIGN.md`'s table with no
  units, `UNSAFE.md` §3's cttyhack paragraph, `td-vm/DESIGN.md`, §W.7
  and `README.md`. After L3 and L6.

## M. Hardware rendering — not painting into the corner

td will never need Mesa: the runtime brings the client GL stack. td's
side decomposes into (1) a DRM/KMS output backend — atomic modeset, dumb
buffers, page-flip vsync — still software-rendered but with real display
control; (2) `zwp_linux_dmabuf_v1` import for direct scanout of an
eligible fullscreen surface; and (3) GPU composition, which needs a
userspace driver stack td will not write and which steps 1 and 2 are
chosen so as never to require.

But "the seam is small" is only true for direct scanout. On a tiled
desktop, surfaces overlap, KMS has a bounded number of planes, and a
plane may not scale or crop a given format — so somebody composites.
And a client cannot be told through `zwp_linux_dmabuf_v1` that its buffer
is acceptable *only while fullscreen*: once a format and modifier are
advertised, they must be handled in ordinary placement. **Therefore do
not advertise dmabuf until a reliable linear-mapping CPU composition
fallback exists.**

**The honest toll is `mmap`.** The current stack's no-mmap property —
client pixels copied out of pools with `FileExt::read_exact_at`, the
device written with `seek`+`write_all` — does not survive KMS. A dumb
buffer has no `write(2)` path; pixels enter through `mmap` of the card
fd, and any dmabuf that must be CPU-read is `mmap` plus
`DMA_BUF_IOCTL_SYNC`. So the GPU path's first landing carries an
`UNSAFE.md` amendment of a genuinely **new class**: not another
syscall-instruction one-shot but a *lifetime-carrying mapping*, which the
roster's current phrasing does not cover. That anticipation is now
written down: `UNSAFE.md` §6's mapping-class subsection budgets a
mapped-region abstraction with a pinned length, a `Drop`-based unmap, a
lent slice rather than an escaping pointer, and confinement tests in the
`BorrowedFd` guard style, so the future author amends a plan instead of
bending around a rule. Refusing `mmap` forever is the one way td could
actually paint itself into this corner.

What to change now, while it is cheap — and nothing more:

| today | change |
|---|---|
| a surface owns copied XRGB pixels | store a buffer abstraction; copied pixels become one variant (`ShmSnapshot`) beside a future `Dmabuf { planes, fourcc, modifier, fences }` |
| **every buffer is released immediately** | introduce buffer leases and completion. This is the decision most likely to force invasive change: a dmabuf may not be released at commit — only when GPU work finishes or its scanout is replaced and the page-flip event arrives |
| the renderer writes around `/dev/fb0` assumptions | put scanout behind an `OutputBackend` with `dimensions`/`supported_formats`/`begin_frame(damage)`/`present`/`poll_events`; define `paint` as *submit* (fbdev completes synchronously, KMS completes at flip) so no caller assumes pixels are on glass when it returns |
| resource caps counted in CPU bytes | account per buffer type and per outstanding lifetime |
| dmabuf "refused" | say "not advertised in the software phase" — refused until KMS, not refused as identity |
| one implicit output | give output an id, dimensions, scale and transform even with one at scale 1 |
| `/dev/dri` simply absent | an explicit `devices=dri` policy branch, parsed and refused (§C) |
| software env vars | keep them strictly per runtime-major and removable, never compiled in |

**What has landed against that table**, kept here rather than by
rewriting the rows, so the table stays the plan it was and this stays the
state. Row 1: `td-compositor/src/buffer.rs` holds a `SurfaceBuffer` whose one
variant is `ShmSnapshot`; linear CPU bytes and opacity are questions asked of
the buffer rather than fields read off it, and `ShmSnapshot::new` holds the
packing, non-zero-dimension and format invariants the renderer and that
opacity rule rely on — the format one because a third `wl_shm` value would
blend where the old renderer drew opaque, a changed appearance with no
error anywhere. The reach of
that is exact and smaller than it sounds: adding a variant is a compile
error at each accessor, not at each caller. Row 4 is the seam that makes a
CALLER change, and it has landed too.

Row 4, in its UNIT half. Nothing counts a surface's bytes. `Surface::charge`
answers a `BufferCharge`, and the scene's surface total, its
inactive-subsurface reservations, the per-client cursor allowance and the
per-client copied-buffer ceiling each hold one and are each checked against a
ceiling fed one — the four sites a second kind breaks. The readiness
evidence's resource high-waters are split out of a charge rather than
denominated in one. It carries two quantities per kind — `host_bytes` held and
`held` buffers — per buffer type AND per outstanding lifetime, and the second
is not derivable from the first.

The row's other half, a CAP per outstanding lifetime, has not landed and is
row 2's. Holdings are counted and reported; no ceiling bounds them. Today
every copy is released at commit, so holdings track live surfaces and
`MAX_OBJECTS` already bounds those: a cap loose enough to change nothing
could not be tested, and one tight enough to fire would be new policy
refusing clients that work now. The resource that will need bounding is an
outstanding lease, which row 2 introduces — and a kind carrying a lifetime
cost adds a field `fits` must name, so row 2 cannot skip the decision
silently.

The property that makes it a caller change: no ceiling compares a total.
Each names its limit per kind as a `BufferCeiling` literal, and `fits`
destructures both sides without `..`. Adding a `Dmabuf`'s fields breaks eight
places inside `buffer.rs`; answering them there requires a `device_bytes`
limit, which then breaks all four ceiling sites until each says what it
allows of the new resource. Checked on a scratch copy, not asserted. A
ceiling that summed host and device bytes would add different things; one
that kept counting only host bytes would be unbounded in the resource that
ran out, and neither is a decision an accessor can make for it.
`Surface::resident_bytes` is deleted rather than left beside the charge,
since a number meaning "bytes" is what this row replaces.

Row 3: `td-compositor/src/output.rs` holds `OutputBackend`, implemented by
fbdev's `Framebuffer` and by the KMS swap chain in `drm.rs`. Its required
methods are `output`, `supported_formats`, `begin_frame(damage)`, `present`,
`frame_presented` and `recover_stalled_frame`, and it provides two more:
`dimensions`, a view of `output` since row 6, and `paint`, which is defined
as submit.
It returns a `Submission`, so no caller can read a return as pixels on glass;
fbdev answers `Presented` and the KMS backend answers `Queued`. The
whole-output repair a tiling command reaches for is now `Damage::Whole` passed
in rather than a reach into fbdev's shadow copy, which is the same request
stated in terms a backend without a shadow copy can honour. Formats are
answered as a `Fourcc` newtype, which is what actually keeps the DRM namespace
apart from `wl_shm`'s — an alias would have left both as `u32` and prevented
nothing.

The KMS backend has landed behind `run --card`, and completions are
DELIVERED rather than polled: a thread blocks on a duplicate of the card
descriptor and hands each one to the runtime, which holds one flip in flight
and owes any paint requested meanwhile. A watchdog recovers a flip that never
completes by modeset. Presentation-dependent evidence has moved to
completion. Application readiness, cursor evidence and the trusted prompt's
receipt each wait for the paint epoch that shows them to be on glass, and
frame callbacks are answered when their commit's paint lands, so a client
that changes the screen is paced by it rather than by its own commits. The earlier blocker, that
a completion could not be matched to
its frame, was removed by the page-flip landing: both `Submission` and
`OutputEvent` carry a `FrameId`, and it is the `u64` the flip ioctl already
round-trips through the kernel. `td-compositor/DESIGN.md` carries the design.

Row 6: `Output` names the screen — an `OutputId`, the scanout dimensions, an
`OutputScale` and an `OutputTransform` — and a backend answers it rather than
inheriting a default. The wire carries the SCANOUT size, and so does
everything else in td: nothing consumes a logical size yet, because doing so
needs a renderer that scales and rotates. Naming the two apart is what this
row buys; moving callers to the logical one is the KMS landing's.
`td-compositor/DESIGN.md` carries why each caller reads what it reads.

Row 1's DISCOVERY half has landed, and it is worth being exact about which
half. `td-compositor/src/drm.rs` opens a card node, asks which driver is behind
it, enumerates connectors, encoders and CRTCs, and chooses the connector to
drive, the mode to ask for, and a CRTC that can drive it. That half's kernel
ABI was four value-pinned `ioctl` requests and their `#[repr(C)]` structs, in
`sys.rs` with the rest of the crate's syscalls; what is in `drm.rs` is policy,
which is what makes the selection testable against recorded connector shapes
rather than against a card. `UNSAFE.md` §6 carries the amendment and the
current count.

Nothing in it modesets, and the confinement test named `MODE_SETCRTC`,
`MODE_ADDFB2`, `MODE_PAGE_FLIP` and `MODE_ATOMIC` as ABSENT so the backend
added each by amendment rather than arriving with a module that already had
them. THREE of those four have since been admitted: the modeset half below
takes `SETCRTC` and `ADDFB2`, and the page-flip half after it takes
`PAGE_FLIP`. The stand-in for "not ours" moved each time, because a test naming
an admitted request as absent asserts nothing while still passing; it is
`SETPLANE` and `ATOMIC` today. Read those, not this sentence, for what the test
pins.

Row 1's MAPPING half has landed: the swap chain's two buffers are dumb
buffers at the chosen mode's size, mapped through `mmap`, which is a rostered,
confined surface with a region type owning its unmap — `UNSAFE.md` §6 records
what landed against the shape budgeted there in advance. The QEMU boot check
asserts that the stride frames are rendered at covers the output's width.

Row 1's MODESET half has landed. The backend takes DRM mastership, registers
both buffers with `ADDFB2`, drives the discovered connector from its CRTC with
`SETCRTC` onto the first, and then reads the CRTC BACK with `GETCRTC` —
because `SETCRTC` answering success is a weaker claim than the CRTC showing
what was asked for, and a driver that kept the previous framebuffer would
answer success while displaying the old picture. Reading it back is the
strongest statement about what is on a screen that a headless process can
make.

The routing that restore puts back is READ rather than assumed. No ioctl
reports a CRTC's connector set, so the backend walks the reverse mapping —
connector to encoder to CRTC — under the mastership it just took. An earlier
revision substituted the connector it was about to drive, which is the same set
only when one sink is connected; two reviewers caught it, and on a two-monitor
card it would have restored the wrong one and left the other dark.

When a start fails after the modeset, everything is restored in an order the
types carry: the CRTC is restored, then mastership is released, then the
framebuffers are unregistered. Only `SETCRTC` is flagged `DRM_MASTER`;
`ADDFB2` and `RMFB` need no master, and `RMFB` on a live framebuffer does not
fail — the kernel disables the CRTCs using it, as the DRM ABI requires. What
the order buys is that the restore, a `SETCRTC`, still has mastership when it
runs, and that the screen is not blanked and then repainted on the way out. A
running backend lives until the process exits, where `drm_lastclose` restores
the fbdev client.

Row 1's PAGE-FLIP half has landed after it. The row is NOT complete: it is
specified as "atomic modeset, dumb buffers, page-flip vsync", and what landed
is the LEGACY `SETCRTC`-plus-`PAGE_FLIP` pair. `MODE_ATOMIC` is still absent
and is what replaces both once more than one plane is in play. The KMS
backend sets a mode onto the first of two dumb buffers, then queues each frame
with `MODE_PAGE_FLIP` and learns of its completion on the card descriptor.
That is what makes a sequence of pictures a display rather than one modeset.

The identity problem this section recorded as the blocker turned out not to
need solving so much as noticing. Row 3 said a completion could not be matched
to its frame "through an identity neither `Submission` nor `OutputEvent`
carries" — but `DRM_IOCTL_MODE_PAGE_FLIP` takes a `u64 user_data` and the
kernel copies it verbatim into the completion event, so the correlation channel
is the ABI's. `FrameId` is that `u64` as a type, and both variants carry one.
The runtime accepts only the completion of the frame in flight, or the late
one of a frame the watchdog recovered, and the compositor prints its boot flip
marker only after it accepted one, so the marker is the round-trip rather than
a constant. Frames are numbered from 2, so a kernel echoing a zeroed
`user_data` has nothing accepted.

The delivery path is the other half. A compositor cannot wait for its own
flip, because a flip arrives asynchronously and draining only from a repaint
means an idle screen never observes one — the client waits for a frame
callback that waits for a completion that waits for a repaint that waits for
the client. The card descriptor has to join the event loop, and it has: the
KMS backend reads completions on a thread of its own, as row 3 records.

The image runs the KMS backend on td-seatd's selected card, with the fbdev backend as
its fallback only on a machine without a card. Driving the card takes the
screen from the fbdev console, and the mechanism is the modeset, not the
mastership: once the compositor's framebuffer is on the primary plane, the
console's damage stops reaching the screen, because the kernel skips every
plane whose current framebuffer is not the one being damaged. So the VT
console is not visible while the compositor runs. That loss is accepted: the
serial greeter remains the recovery console, and `drm_lastclose` gives the
screen back to fbcon when the compositor exits.

Opening a PRIMARY node makes the opener master whenever `dev->master` is NULL,
which is exactly the state fbcon leaves it in, so the `open` is the
acquisition. `open_card` drops it at once, and the backend takes it back with
`SET_MASTER` — permitted to the non-root compositor account only because its
descriptor was master at open — and holds it for its life.

The same correction applies to how the connector is read. `count_modes = 0` is
the kernel's FORCE-PROBE request, which its own header says "can be slow,
might cause flickering and the ioctl will block"; the counting form the UAPI
documents is `count_modes = 1` with room for one mode, and that is what this
now sends.

Discovery therefore reads the mode list the kernel already had — on a td
image, the one fbcon's probe produced at boot — and never forces a probe. A
connector reporting no modes fails the compositor's start rather than falling
back, since the card exists.

Two things discovery does not settle on its own, recorded because assuming
otherwise is the expensive mistake. The card node is `root:root` mode 0600
under devtmpfs, and td has no udev, so `td-seatd` assigns it to the
compositor's own account, beside `/dev/fb0` and `/dev/input`. It is a row in
the list of nodes seatd assigns rather than a new mechanism, and it is
optional so that a machine without a card still boots. The compositor opens
the card as that account, so its boot marker proves the grant on every boot
check. And
`possible_crtcs` is a bitmask over INDEXES into the resources' CRTC list, not
over CRTC ids; reading it as ids is the classic way to modeset onto a pipe an
encoder cannot drive, and it is silent, because ids are small integers too. A test pins the
distinction on a list whose ids and indexes deliberately disagree.

Row 2 has NOT landed: there are no leases and no completion, and td still
gives a buffer back the moment it stops needing the bytes — because it copied
them, because it declined to keep them, because a newer commit replaced them,
or because the surface or subsurface went away. td does already hold one
uncopied: a synchronized subsurface's buffer waits from its own commit until
td applies, replaces or discards it, so a client's buffer already crosses that
gap without anything calling it a lease. `td-compositor/DESIGN.md`'s
subsurface section is the one place the ends of that hold are listed. What has
landed is the half of row 2 that can be done while td still decides the moment
itself — one function, `give_back_buffer`, in place of eight sites that each
decided separately, so the dmabuf answer has somewhere to go instead of eight
somewheres. Closing it also closed two paths that WOULD have dropped a
client's buffer without giving it back — neither was reachable, and they were
worth closing now because after dmabuf a dropped buffer stops being a protocol
discourtesy and becomes retained GPU memory. `td-compositor/DESIGN.md` carries
the serial check those sites shared, the three paths that deliberately release
nothing, and why one of the two closed paths is testable and the other is not.

Three seams are already right and must stay: `Scene::render` is pure
bytes-in-bytes-out and needs nothing; `framebuffer.rs` is already the
only module that touches the device; and `server.rs::copy_buffer` is the
single buffer-ingestion point — do not let a second pixel path grow
elsewhere.

The seccomp filter needs **no change**, and that is an underappreciated
payoff of the deny-list decision: `ioctl` is allowed except the two
terminal requests, so DRM and dmabuf ioctls already flow. Record it as a
constraint — no future tightening may blanket-deny ioctl ranges without
checking DRM. Request-level DRM allowlisting in classic cBPF would be
brittle across driver versions; render-node visibility is the stronger
boundary. The jail will also need read-only `/sys/class/drm` and
`/sys/dev/char/<maj:min>` views for Mesa's device discovery — make that
list a data table now so adding them is a row.

Kernel: `DRM`, `DRM_VIRTIO_GPU`, `DRM_VIRTIO_GPU_KMS` and
`DRM_FBDEV_EMULATION` are already pinned, the 7.3.1 virtio-gpu driver
advertises `DRIVER_RENDER`/`MODESET`/`ATOMIC`, and there is no separate
`CONFIG_VIRGL` symbol — the capability is dormant only because QEMU runs
without VirGL. **Step 1 needs zero new kernel symbols.**

---

## O. Settled questions

Eighteen questions were put to the maintainer and answered; the ones
whose answers are not already a section of their own:

| question | answer |
|---|---|
| curated set or open Flathub | **curated, built by recipes** — §B.3.1 may seed one reviewed app/runtime pair from exact signed Flathub commits, but there is no open repository or target-side install and runtime EOL/update policy still follow the pin |
| performance gates | no metric targets yet; **QEMU is the only target until daily-usable** |
| filesystem-grant strictness | **per-package permission config**, Flatseal-shaped |
| microphone | **stub the interface now**, implement later |
| `.desktop` `Exec=` | **worth doing** — the bounded safe subset (§A) |
| accessibility | **wanted**, and for a reason that reshapes it: *"especially as it becomes important for ai agents to read the screen"* (§S) |
| `machine-id` | **mint per-app values** |
| timezone | **must be addressed** — a per-user `TZ=` reading the runtime's own zoneinfo is zero td code and the difference between a quirk and a daily irritant. Answered as recorded, with the environment variable dropped: rung 12j binds the runtime's own zone at `/etc/localtime`, which glibc reads when `TZ` is unset, so nothing has to be told anything and an app that sets `TZ` still wins (§G) |
| architecture scope | **keep the path to other architectures open**; every UAPI layout here is x86-64-specific and marked so |

## P. Resource caps

Decision 15 is the one with a concrete, checkable answer, and half of it
already exists in td.

**Use `RLIMIT_DATA`, not `RLIMIT_AS`** — td already made this call and
wrote down why (`builder/src/sys.rs`). The reason needs stating more
carefully than that comment does, because Linux 4.7 changed what
`RLIMIT_DATA` covers and the loose version of the argument is no longer
true.

Since 4.7 `RLIMIT_DATA` bounds `brk` **and private writable mappings —
file-backed ones included**, not only anonymous, which a first draft of
this paragraph got half right. So it is not the brk-only limit the older
folklore describes and it does count a runtime's heap arenas. What it
still does not count is address space reserved **without write
permission** — the `PROT_NONE` reservation a runtime makes up front and
then `mprotect`s piecewise as it grows — which is exactly the pattern
that makes `RLIMIT_AS` unusable. It also does not count **shared**
mappings, which is the exclusion that matters most here: Firefox's
memfd-backed shm pools are shared, so the pixels a browser holds are
outside this limit entirely. That is another reason the cgroup is the
real bound and this is the backstop.
So the conclusion survives and the margin is narrower than "it ignores
virtual reservations" suggests: `RLIMIT_DATA` tracks memory a process has
actually made writable, `RLIMIT_AS` tracks every mapping including
reservations that will never be touched, and Firefox reserves liberally.
An `RLIMIT_AS` cap tight enough to matter kills it for reasons unrelated
to memory used. `td-jail` instead sets both halves of `RLIMIT_DATA` to the
authenticated `memory-max` value exactly. It is a per-process backstop to the
aggregate cgroup ceiling, not a separately tuned policy number.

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
that is one-way for a stronger reason than the draft gave: it is not
`NO_NEW_PRIVS` (which is about privilege gain through `exec` and has
nothing to say about limits) but that raising a HARD limit requires
`CAP_SYS_RESOURCE` in the **initial** user namespace — `capable()`
rather than `ns_capable()` — so it holds even for a process that owns
every capability in a namespace of its own, which is exactly what a
jailed app can arrange. Setting it needs no syscall of its own
(`CommandExt` cannot do it, but `setrlimit` is reachable through safe
`std`… it is not, in fact — `std` exposes no rlimit API at all, so this
is a **prlimit64(2) amendment** to surface #9 that the earlier draft did
not account for, and it should be landed with the caps rather than
discovered at implementation time).

**The aggregate bound needs cgroup v2**, which is why §0 pins the memory,
PID, fair-scheduler, and CFS-bandwidth controller symbols rather than
deferring them. The shape:

- `td-svc` (root) creates the session's cgroup subtree at boot and
  **delegates** it, which is the same thing systemd's `user@.service`
  does and the only way an unprivileged `td-jail` may create children in
  it. The delegation set is **three files, not one**: the directory,
  `cgroup.procs`, AND `cgroup.subtree_control`. The third is the one an
  earlier draft omitted and it is load-bearing — without ownership of
  `cgroup.subtree_control` the delegate cannot enable the `cpu`, `memory`,
  and `pids` controllers for the cgroups it creates, so their leaf controls
  never come into existence and every write below fails
  `ENOENT`. (`cgroup.threads` completes the conventional set and is
  harmless to include.) The failure mode is worth stating because it is
  not "permission denied" but "the file is not there", which reads like
  a kernel-config problem and is not one.
  Delegation is not an isolation boundary against a trusted, unconfined
  process with the same uid: such a process has the same authority to change
  child controls. The confined application cannot do that because cgroupfs is
  masked inside its mount namespace; td's other uid-1000 session components
  are therefore part of the trusted session boundary.
- **Two cgroup-v2 rules make that delegation fail if it is a bare
  `chown`, and both reviewers found it independently.** Controllers are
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
  source/destination common ancestor and uid 1000 owns the required control files.
  Activated app accounts select `td-app-APP_UID/session` instead, sandbox
  and workspace accounts `td-workload-UID/session`, and the
  Flathub runtime account (UID 998) `td-runtimes/session`. Firstboot
  prepares the installed assignments' sibling delegations after td-svc's root
  controller setup, then their private `/run/user/APP_UID` directories. The
  pre-session, ownership and refusal rules are in `td-authd/DESIGN.md` under
  Application runtime preparation. Stock application accounts consume this
  preparation together with root launch, grants and private fetch services.
- `td-jail` creates one cgroup per instance, writes `memory.max`,
  `memory.high`, `pids.max`, and `cpu.max` from the resolved permission policy,
  then moves stage 2 into it *before* spawning the app, so every descendant is
  inside by construction. Permission format 2 carries the explicit CPU quota
  and period; format 1 inherits the reviewed `100000 100000` baseline.
  The bounds mirror the pinned kernel and there is no `max` spelling.
- Before creating the leaf, stage 1 starts a cleanup bootstrap with cwd `/` and
  retains a close-on-exec keepalive pipe. The bootstrap enters and proves a new
  session before spawning the watcher; the watcher enters and proves its own
  new session before sending readiness. A stale terminal-member snapshot may
  still kill stage 1 and the bootstrap, but cannot name the later-born watcher.
  Normal exit collects diagnostics, releases the leaf to that watcher, and
  closes the pipe; signal or abort closes it implicitly. All three paths
  therefore use the same bounded drain and removal without consuming the
  bounded active scan. `setsid(2)` is surface #9's fourteenth syscall;
  controller operations remain ordinary safe filesystem I/O.
  Failure to drain within ten seconds makes even a clean entry status a launch
  failure; td does not report success while charged descendants remain live.
- `memory.swap.max` is written equal to `memory.max` and read back. The
  desktop swaps to zram (`td-init/src/zramswap.rs`), whose compressed pool
  is charged to no cgroup, so reclaim at the ceiling would otherwise move
  the application's pages there and keep the cgroup under `memory.max`
  while the machine's memory went on filling, the kernel's own default
  being `max`. With the bound, an application may swap as much as its
  memory ceiling and no more; past that, reclaim fails and the group OOM
  kill below ends it.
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
- **`memory.oom.group=1` is not optional, and leaving it out was the
  gap a review found.** `memory.max` on its own does not bound *the
  application*; it bounds the cgroup, and the memcg OOM killer's default
  is to pick a single process. For Firefox that is one content process —
  so the browser loses a tab, keeps running, allocates again, and the
  cycle repeats: exactly the "eating all my RAM" behaviour the premise
  named, now with tab loss added. `oom.group=1` makes the kill atomic
  over the whole cgroup, which for a jailed app is the whole app. The
  other half of the same point: an allocation can simply **fail** at the
  ceiling rather than triggering any kill at all, and a process that
  handles `ENOMEM` badly hangs instead of dying. So `memory.high` is
  what keeps the machine usable and `oom.group` is what makes the
  failure clean; neither substitutes for the other.
- Read `memory.events`, `memory.peak`, and the bandwidth rows from `cpu.stat`
  back for diagnostics: an app killed for memory or throttled for CPU should
  say so rather than looking like an unexplained failure or slowdown.
- On the desktop, td-svc's early OOM killer (`td-svc/DESIGN.md` §12) may
  end an instance whole through its leaf's `cgroup.kill` when the machine,
  not the app, runs short. `memory.events` does not record that kill; the
  watcher's log (`/var/log/svc/oom-watch.log`) and the console do. An app
  throttled at its own `memory.high` on a machine with memory to spare is
  not a trigger, so "slow, not dead" still holds for the app alone.

The landed hierarchy leaves PID 1 and system services at the hierarchy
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
and device grants (decision 9). Omission means 1 GiB high, 1.25 GiB max, 1024
tasks, and one fair-scheduler CPU rather than unlimited — *unlimited* is the
setting that produced the complaint.

---

## R. What to build first, and the experiments that decide the rest

**The security platform is model-independent, and it is the majority of
the work**: the kernel pins, `td-jail` and the per-architecture seccomp
framework, subuid allocation and a stable identity registry, `td-busd`,
`td-portal` and scoped file grants, `td-audio` with the microphone stub,
cgroup resource caps, the Wayland protocol ladder, the
virtio-gpu/dmabuf path, the permission schema and spec compiler, per-app
machine-ids, timezone policy, the bounded `Exec=` parser, and §S's
accessibility work. Months of work with **zero decision risk**. Build
that. Do not build a general OSTree/OpenPGP stack or a 200-package desktop
graph; §B.3.1's bounded exact-commit importer is the deliberately smaller
exception.

**The sharpest formulation of the whole question, and the rule to
follow:** *the package provenance decision need not be irreversible; the
application identity, confinement and state contract must be.* Commit to
the second now; defer the first per application.

The experiments that settle what is left, none longer than a week:

| # | experiment | settles |
|---|---|---|
| **E1 — package half answered (§B.3.1)** | inspect the signed Firefox 154.0 and Freedesktop 25.08 deploy commits without executing the app; map their exact `files/` trees to `/app` and `/usr` | the deploy hierarchy is the right package/runtime split and has no special or setid files. Publisher estimates total 993.7 MB deployed and 382.7 MB downloaded; the bounded importer records exact authenticated graph totals separately. Execution waits on the dynamic-runtime/jail, bus and Wayland stop line rather than using host `bwrap` as a substitute for td-jail |
| **E1b — COMPLETE** | fetch, materialize and admit the same exact signed Flathub commits through a bounded control-plane importer | The pinned import was retired at §W.9's cutover; its reader, materializer and validator run in td-app. Exact-ref admission, commit/root/file authentication, bounded graph acquisition, offline cache re-authentication and repair, transactional cache publication, transactional `files/` reconstruction, typed recipe pins, automatic warming and marked recursive store admission are landed and exercised against both pins. Flathub publishes no stable deploy tarball, so an ambient `flatpak` recipe and a locally hosted export are both refused. §B.3.1 is the importer contract; dynamic runtime validation and jail integration are the next application increments |
| **E2 — COMPLETE** | filter globals from GTK 4.22.1; exercise forced Cairo; compile in exact Freedesktop SDK 25.08 and run against the exact pinned Platform; run pinned Firefox 154.0 on no-dmabuf Weston and test its nested user namespace and `about:support` sandbox report | data-device is the GTK first-window blocker while subcompositor is class U; forced Cairo, pinned llvmpipe, and pinned Firefox all attach shm without dmabuf; stock Firefox denies nested user namespaces yet retains effective content sandbox level 6, selecting one standard td filter. The pinned Freedesktop runtime contains GTK 3 rather than GTK 4, so a future GTK 4 runtime selection repeats that identified part of the matrix |
| **E3** | a Meson-world pilot — recipes for `pkgconf`, Ninja, Meson, a native CPython, then GLib and a Wayland-only `gtk3-demo` | td's *actual* per-package source cost, the number with the widest error bars. Near `cmake-x86-64`'s cost (a recipe since deleted) and the source track is real; a multi-week fight per package and the hybrid is permanent posture |
| **E4 — COMPLETE** | the §0 cgroup pins plus live active membership and exact controller readback for Firefox gating the QEMU oracle; lower-level regressions retain the fixture's `memory.high=48M`, `memory.max=64M`, `pids.max=32`, and `cpu.max=50000 100000` case | §P's mechanism works on the target kernel, while the smaller exact fixture policy remains pinned below it |
| **E5** | `glxinfo` inside a jail on virtio-gpu QEMU with the runtime's GL extension mounted | §M's first step |
| **E6** | `RLIMIT_AS=2G` on Firefox; record the crash | closes the rlimits-versus-cgroups argument with data |

**Points of no return.** Landing a general GVariant/OSTree/OpenPGP tower is one
— sunk cost will argue for keeping it. E1 has now run and selects only the
bounded exact-commit importer in §B.3.1, not that tower. Landing
LLVM-with-Clang, Node and WASI toolchain recipes is the
other, and pays off only if source Firefox is genuinely pursued. Refusing a
target-side OSTree client remains the *reversible* commitment: if td later
wants target-side installs, the client can be built then, against a platform
that already runs the applications.

## S. Accessibility, and AI agents as a first-class consumer

Model-independent, and worth building early — decision 13 asked for it,
and source-building changes nothing about it.

1. **The a11y bus and registry.** Toolkits discover accessibility by
   calling `org.a11y.Bus.GetAddress` on the session bus, then speak
   AT-SPI on a second bus mediated by a registry daemon. This work sits
   **on top of `td-busd`, which does not exist yet either** — an earlier
   draft said "`td-busd` already exists", which is wrong in a document
   whose first line is that nothing here is built; it is milestone 13.
   And a **second bus is a second transport**, not a policy on the first:
   AT-SPI's address is handed out by `org.a11y.Bus.GetAddress` and the
   traffic goes somewhere else entirely, so this is another listener,
   another accept path, and another set of connections to authenticate.
   Serving that plus a bounded `org.a11y.atspi.Registry` — app
   registration, event routing, and the activation that starts the
   registry when the first client asks — is a `td-busd`-class landing of
   order 3–8 kloc, after which `GTK_A11Y=none` comes off and **Firefox's
   mature AT-SPI implementation lights up**, handing an agent roles,
   names, values, text runs and actions.
   Two limits on "every foreign app", since the earlier wording implied
   more than the mechanism delivers: the bus makes accessibility
   *possible*, and an actual consumer — the thing that reads the tree and
   presents it — is still td's to write (item 2 is the near-term
   substitute); and toolkit support is not universal, since Qt and Electron
   applications vary in how completely they implement AT-SPI, so what
   lights up is GTK and Firefox rather than everything. The client side
   ships inside the runtime in both models; only the bus side, and the
   consumer, are td's to build.
2. **A td automation protocol on the private compositor socket**, beside
   `td_portal_manager_v1` and privileged the same way — by path
   visibility. Enumerate toplevels (app id, title, geometry), capture
   (when the planned Screenshot path lands), inject synthetic keyboard and
   pointer events (the compositor owns input), and read td-native text
   directly. This is the 80% an agent needs *today*, since current
   agents work from screenshots plus input injection, and it is a few
   thousand lines on machinery that exists. It is also precisely what
   AT-SPI lacks on Wayland: input injection and trustworthy window
   identity.
3. **Track, do not invent, the ecosystem's next protocol.** GNOME's
   Newton experiment is the maintainer's instinct exactly — applications
   *push* accessibility trees to the compositor over a Wayland protocol
   — built on AccessKit, whose Unix adapter currently speaks AT-SPI.
   Newton is a prototype with an undefined protocol, not a foundation to
   bet on; but it is good evidence the compositor-level instinct is
   right for the future, and td's automation protocol should borrow
   AccessKit's vocabulary so convergence stays possible.

Guard rails for the agent interface, because it is an input-injection
capability by construction: capability-scoped semantic query and action,
explicit human authorization, redaction of password and private nodes,
visible-surface and focus constraints, rate limits and audit events, and
**separate, higher authority for raw pointer and keyboard injection**
than for reading.

---

## V. Splitting the work

### V.0 Two things land before anyone starts

**E1's package half has run and E1b has a selected contract** (§B.3.1 and
§R). The execution half stays behind the documented dynamic-runtime, bus and
Wayland stop line. If that later run finds something generated at install time,
an undocumented environment variable or a portal required before first paint,
that is the finding; the package inspection is not allowed to predeclare the
execution result.

**The new-crate de-collision.** Adding a crate used to touch three
central tables, and every one was a line four agents would edit at once.
Two are gone; the third is a standing instruction:

1. `builder/src/affected.rs` — **LANDED**: `DEPENDENCY_FREE_LOCKS` and
   `CARGO_TEST_CMDS` were two hand-written copies of one crate set, each
   carrying a hardcoded array length, so every pair of agents conflicted
   on the row AND on the count. Both are now derived from the tree: a
   crate joins the gate by existing as a `td-*/Cargo.toml` at the repo
   root, and declares any non-default gating in its own
   `[package.metadata.td-gate]`. Deriving the lengths alone would have
   removed the count and kept the row; self-registration removes both.
   Selection is derived too, not just the roster: a path inside a
   discovered crate reaches the preflight that compiles it, so a branch
   adding only a new crate does not skip its own lock guard, tests and
   lints. The last copy is gone too: `builder/src/gate_defs/325-cargo-test.rs`
   spelled the set out four times over — a lock check, a clippy line, a
   test line and a closing sentence per crate — and was three crates
   stale (`td-jail`, `td-portal`, `td-profiler`). Its body now takes the
   same derivation `td-builder gate-crates` prints, so both tiers read
   one roster and "adding a crate edits nothing central" is true of the
   whole tree. A crate whose in-sandbox suite differs from the host
   preflight's declares `gate-test-args` beside `test-args`. td-review
   and td-vm use this split for their host integration tests;
   their two legs are pinned apart by a test.
2. `Cargo.toml`'s `exclude` — **LANDED**, and by deletion rather than the
   reformat this section asked for. Every standalone crate already
   carried its own empty `[workspace]` table, which is what actually
   stops cargo's upward walk, so the list was doing nothing: `td-portal`
   and `td-login` were absent from it and built correctly anyway.
   Removing it leaves the workspace member set byte-identical and leaves
   no line to collide on, which one entry per line would only have
   narrowed.
3. `recipes/src/recipes/system-x86-64.rs` is over 7000 lines and everything
   touches it. Do not touch it during development: each component gets
   its own `td-<name>-test.rs` recipe and is tested without the image,
   and image wiring is one small serialized landing per component at the
   end.

### V.1 The four agents

| agent | branch | owns exclusively | never touches |
|---|---|---|---|
| **A** | `td-jail-rolling` | `recipes/src/recipes/linux-x86-64.rs`; `td-jail/**` and its recipes | td-compositor, td-audio |
| **B** | `td-busd-rolling`, and `ui-rolling` for compositor work | `td-busd/**` and its recipes; the portal personality and the Wayland protocol gap inside `td-compositor/**` | td-jail, td-audio |
| **C** | `td-audio-rolling`, `td-identity-rolling` | `td-audio/**` and its recipes; the uid-allocation registry; the `td-login exec-as` subcommand (landed) | td-compositor, td-jail, td-busd |
| **D** | `td-pkg-rolling` | every seed recipe, one file per application; the package format and spec compiler | everything above |

A's kernel commit is the only true blocking edge, and it is small.

### V.2 The shared files

| file | rule |
|---|---|
| `builder/src/affected.rs`, `Cargo.toml` | **serialize** until V.0 lands — they are the same landing anyway |
| `recipes/src/recipes/system-x86-64.rs` | do not touch during development; one serialized wiring landing per component at the end |
| the roster in `UNSAFE.md` | one at a time, in roster order (#9 A, #10 B, #11 C), each appending its own section. The roster entry is the conflict; the body is not |
| `recipes/src/shared.rs` | append only |
| `recipes/src/source_pins.rs` | D only, per seed. Alphabetical keys *spread* insertions rather than preventing collisions — mitigation, not a mechanism |
| this document | **each agent amends its own section**, and only from rung 0 onward. While it is being written it is single-owned, which is what lets one increment change a conclusion and its premise together |

"Serialize" is a real cost rather than a solution: it is a process
instruction where the other rows get a mechanism, and it means three
agents wait. That is why V.0 is a prerequisite and not a nice-to-have.

### V.3 The compositor is already contended

`td-compositor` has a live `ui-rolling` workstream, and §E's portal
personality and §F's protocol gap both land inside it. B therefore
inherits a queue rather than a clear file. Host mode (§X) relieves this
for A and D — their work no longer waits on the portal — but it does so
by adding the forwarding backend to `td-busd/**`, which is B's. The
relief is real and it is bought from the bottleneck.

### V.4 What a workstream owes before it lands

Each of the four owes, on its own branch: a `td-<name>-test.rs` recipe
that exercises the component without the image; its `UNSAFE.md` section
with a value-pinned roster and confinement tests, where it has a surface;
the ladder markers it claims; and the three code reviews `AGENTS.md`
requires. Image wiring is separate and last.

## W. Updates

**The update model is source-distribution shaped**, and it is the one
td's architecture was already built for:

```
td update     git pull in the td checkout — recipes, pins, versions
td upgrade    run the machinery: build a new system image, and/or
              build the newest version of an application into it
```

**`td upgrade` requires elevation (§L.1); `td update` does not.** Pulling
a checkout changes what the machine *could* build and nothing about what
it runs, so it needs no authority. Building and deploying an image is the
archetypal machine-changing act, and on a multi-user machine it is
exactly the operation not every account may perform — so it is an
enumerated `td-authd` operation, `deploy-publish`, with the built
deployment pinned as a descriptor rather than a path.

This is Gentoo's `--sync`/`-u world` and Nix's channel/rebuild, not
Debian's fetch-a-package. It fits because **td ships no package format at
all** — the recipe graph *is* the distribution.

### W.1 What must be decided now, because it is expensive to change

**1. Packages are plain directories, not one image per package.** The
alternative — a verified EROFS per package, loop-mounted read-only the
way `root.erofs` already is — reuses a mechanism td has, but an image is
opaque: no file-level sharing between versions, and every update ships
the whole package. Directories keep sharing available, which is most of
what OSTree's efficiency actually was.

**2. Cut packages at stability boundaries.** The unit of transfer is the
package, so what is packaged together is re-shipped together. The
runtime/application split is the first cut and the most valuable; the
second is separating **large, rarely-changing data** — locales, ICU
tables, fonts, timezone data — from code that changes monthly. Shipping
an 800 MB runtime because a 200 MB application had a point release is the
failure this prevents, and re-cutting packages later means redoing every
recipe.

**3. The update unit is the package, never the image** — as a *design*
rule, even though today's delivery violates it (below). Nothing in the
launch path may assume that updating an application is a system
deployment.

### W.2 System updates today, and applications inside them

**What exists, and it is the hard half.** A deployment is a bundle —
`{bzImage, initramfs.cpio, root.erofs, manifest}` — whose id is
`sha256(manifest)`, with the manifest carrying a SHA-256 per payload;
download admission authenticates a separate signed release index
(td-install/DESIGN.md §6). On the machine,
`td-boot publish` verifies and materializes it into
`td/deployments/<id>/`; `td/boot/current` and `td/boot/previous` are
symlinks naming two of them. At boot, `td-boot` prefers `current`, falls
back to `previous`, and requires every payload to match its manifest —
integrity, not authorship. A boot-attempt counter is decremented before trying,
`td-boot success` confirms a deployment that came up, and exhaustion
falls back. `/var` is a Btrfs subvolume minted once per machine by
`td-firstboot`, so it survives every deployment.

**Optional image delivery** is `td-net release`, specified in
`net/RELEASES.md`: signed indexes, a static object repository, streaming
acquisition and an offline verifier. It reconstructs the existing deployment
bundle and does not itself install it. It is independent of application
package delivery. The existing installer and boot transaction still own
publication and rollback.

**The consequence, stated as a table because it is the specification of
the work that is deferred:**

| | system update | application update — **today** | application update — **the goal** |
|---|---|---|---|
| unit | a deployment bundle | *the same bundle* | one package |
| carries | kernel, initramfs, `root.erofs` | everything, including every other application | one application, or one runtime |
| applied by | `td-boot publish` + reboot | `td-boot publish` + **reboot** | a pointer flip, no reboot |
| verified by | manifest payload hashes | the same manifest | a content hash against the recipe graph |
| rollback | `previous` selector, attempt counter | `previous` — so an application rollback is a **system** rollback, and can undo an unrelated security fix | repoint; state in `$HOME` untouched |
| covered by the attempt counter | yes | **not application execution** — `bootsuccess` requires the terminal but not Firefox. Firefox has a separate readiness-gated evidence unit for QEMU, so broken application code or mutable per-app state cannot drive the counter down. Firefox's name resolves through the immutable application registry; the compositor receives the exact selected name as a service argument. The builder-authenticated launcher table is emitted but remains future table-driven discovery work | n/a |
| frequency | td's cadence | td's cadence | upstream's, which for a browser is far higher |

A browser is the fastest-moving thing on the machine and it now moves at
the slowest cadence on it. That is the cost of having no other delivery,
taken knowingly.

**What the deferred column needs** is a writable package root and a
pointer — every hard part (content hashes from the recipe graph,
generations, `rename`-into-place, extraction) is specified here and
exercised daily by host mode. What it does *not* have is the **authority**
to write a system location on a running machine, which is `td-authd`'s
(§L.1 says so too, now that both sections agree) and is the honest gap:
"no new trust machinery" would be too strong.

**And that writable root has to appear AT `/td/store`**, which bounds
what the mechanism can be. A package's `PT_INTERP`, `RPATH` and the
spec's runtime path are absolute store paths, so a tree unpacked
somewhere else — `/var`, a home directory, anywhere — is a tree whose
binaries look for libraries that are not where they are. The deferred
tier is therefore a writable store presented at that path (an overlay,
or a writable mount the image's read-only one is a lower layer of), and
never a second location with a second name. Recording it because
"packages move to `/var` where Btrfs can reflink them" is the natural
next thought after §W.3 and it does not work.

**Retention differs between the tiers, deliberately.** The root image
retains two and boots one — a machine cannot half-run two kernels, so a
deployment is atomic and `previous` exists for rollback rather than for
choice. Applications, once they have a tier of their own, keep several
versions with a pointer selecting one. **The system runs one thing at a
time; applications run many.**

### W.3 Deduplication, and what it does not solve

If packages are built locally rather than downloaded, the delta
machinery a repository needs is unnecessary. That is right, and the
reason is worth getting right too, because a draft said "the filesystem
deduplicates what they share" and Btrfs does no such thing on its own:
nothing merges the extents of a freshly compiled file, and inline
deduplication is not a feature Btrfs has. **Content addressing is what
deduplicates** — an unchanged recipe output has the same hash, so the
store already holds it and it is not rebuilt or re-stored at all, which
is one copy rather than two merged after the fact. `FICLONE` matters
where the builder COPIES a store path into a tree, which it must ask for
explicitly and which `/var` being Btrfs makes cheap; it is stronger than
a hardlink there, since reflinked files stay independent for writes.

Two things it does not merge. Deduplicating *storage* does nothing for
*build time*, which is the cost a source-built runtime actually has. And
it does nothing for the **reboot**, which is a property of where the
package lives rather than of how many copies of it exist.

### W.4 The credential manager

The personal password notebook td-pass and its portable protector workstream
are specified by `td-pass/DESIGN.md` and `td-secret/PORTABLE.md`. They extend td-secret with a dedicated service backend. The portal may
request only a remembered mail credential through root mediation; it receives
no vault keys, browsing capability or unlock authority.

Unenrolled stores use the increment-(a) backend: one per-user store at
`/var/lib/td/secrets/<uid>` beside the machine identity. `td-firstboot`
creates the master for an empty store; it inserts no credential. The
mode-0700 directory and mode-0600 files belong to the session's
dedicated portal UID (991 for human UID 1000); credentials use
ChaCha20-Poly1305 and per-application HKDF keys. Firstboot transfers
existing stores before human sessions, with a restartable root-owned
intermediate leaf; logical UID and credential bytes remain unchanged.
The file-backed master remains an interim backend: an offline disk
reader can recover it. This backend provides no TPM protection,
authenticated session lock or token recovery. Application registration binds the installed name and its assigned UID to
proven jail lineage. An unconfined human connection has no application identity.

**Applications receive credentials, not encryption keys.** td owns the
`td.Secret1` interface on the activated `org.freedesktop.portal.Desktop`
service at `/org/freedesktop/portal/desktop`. `Retrieve(s name)` returns a
read-only descriptor containing that credential and a one-use receipt token.
The portal obtains `td.AppId` and `UnixUserID` from the broker for the unique
sender; the call has no application-identity argument. Unconfined, unknown,
wrong-uid and expired identities are refused. No application sees the store,
a master key, or a derived key. The upstream
`org.freedesktop.portal.Secret` keyring-key protocol remains unexported:
returning a credential through it would violate its contract.

`td-mail` defaults to `secret = "td-pass"`, whose exact account, configured
server URL and username select a remembered notebook binding. Its packaged
`/app/bin/td-secret get-mail` helper receives the descriptor, acknowledges
its receipt, and writes the credential to td-mail's captured stdout pipe.
Legacy `secret = "portal"` still selects the token-store credential by account
name. Neither client needs a cryptography dependency. The portal logs receipt
only after the same broker-authenticated connection acknowledges its one-use
token. The unenrolled QEMU boot requires the exact supervised
`portal: TD-NOTEBOOK-WITHHELD app=mail name=main` refusal. This marker proves
that an authenticated request released nothing, not why the notebook was
unavailable. A receipt is liveness evidence, not authorization or cryptographic
proof of a client's read. The shipped helper and live transfer tests establish
read-before-acknowledgement ordering.

The provisioned configuration lives in the human's `~/.config/td-mail`,
mounted read/write into its jail. td-mail can set the placeholder up itself. For an account whose server is an RFC 2606
example name, td-mail still asks the portal for the credential, so the
unenrolled boot's refusal above is unchanged, but never contacts the
server. Its window says so, and `s` opens a two-field form (server host
or `https://` discovery URL, then address); the same form is offered
when a connection fails for a reason other than the portal, so a typing
mistake is corrected the same way. td-mail replaces exactly the server
and address lines of that `[account.NAME]` section, and only while the
file still holds the server and address td-mail is running with; it
parses the new text whole before writing it to a sibling and renaming
it into place. A legacy `[jmap]` section, a duplicated key, an inline
table and an offline session are refused, and the window says why. A
`password_command` that cannot run because the jail has no shell is not
a reason for the form: the server was never asked, so the window offers
none and says to replace that line with `secret = "td-pass"` by hand. The password
is never typed into td-mail.

An account may instead name `password_file`, a file td-mail reads itself,
with no shell. It is the owner's choice to step outside the store, not a store
that serves an application: the password rests unencrypted, with no token,
consent or portal receipt. The account's unjailed processes and SSH sessions
can read it, even while td-pass is locked; a jailed application without this
mount cannot. Nothing binds it to a server: a changed `well_known_url` or an
entry in the setup form sends it to the new server at once, where td-pass would
ask for a new approval. `secret = "td-pass"` is the source that guards these.
A relative name resolves against the configuration's directory, because the
jail mounts `~/.config/td-mail` at another path; beyond the application's own
state it holds only Downloads, which Firefox shares. `~` is not expanded and a
relative name may not climb out of that directory, so the key means one file in
and out of the jail. td-mail refuses anything but a regular file its owner
alone can reach, of at most 64 KiB, and names the path and never the bytes. A
file it cannot use is, like the missing shell, not a reason for the form: the
window says where td lets the file be.

When the portal refuses the credential,
the window shows the td-pass unlock and binding steps for notebook accounts,
or the legacy store enrollment and write steps for portal accounts, with the
refusal reason. `a` connects again; neither flow names a root path.

Firstboot creates an empty portal-owned credential store for explicit token
enrollment and writes a missing mail configuration in the human home. It
preserves existing configuration and provisions no placeholder credential.
It neither imports nor removes files from retired private app config paths.

**One-operation writer.** `td-secret set [--recovery] <application>/<name>`
reads 1..4096 exact bytes from redirected stdin and sends one immutable
sealed descriptor to the root authority. The listener admits only the human
session UID and pins the actual sender on every fragment. It fixes the
active application assignment. Physical Ctrl+Alt+Esc followed by W selects
the queued request, then root captures its immutable bytes. The complete target
and token role are presented before one fresh assertion; the matching commit
permits one atomic encrypted-record replacement. An existing session release
cannot authorize a write. Cancellation preserves that release; generation
teardown still clears it. The former root-console `set --uid` bypass is
removed. Firstboot initializes only the empty unenrolled store.

**Hardware enrollment and session release.** Physical Ctrl+Alt+Esc opens
the trusted screen, and its V the credential store's screen. There E
selects enrollment with a second recovery token; X explicitly selects
unrecoverability. Keep both tokens ready before a
two-token enrollment. Each creation and proof step has a complete immutable
prompt, including the remaining overall time when shown, before device I/O.
The operation has one 120-second deadline, not a renewed per-step allowance.
The exact PCR profile is SHA-256 PCR 7; measurements must be nonzero. This
checks recorded platform state, not coverage of a particular boot chain.
The stock direct-kernel QEMU path has no measured-deployment policy and
remains unenrolled. Real-device timing is not established by VM fixtures.

Enrollment rotates and atomically publishes the master and all credentials
with primary/recovery metadata and the matching TPM-bound key. An existing
TPM-only store can migrate directly from its locked state; its old master
is unsealed only in the private worker. Token-enrolled stores cannot be
replaced by enrollment. Before enrollment and after any reported failure,
the compositor queries admitted read-only store state. An uncertain reply
never triggers automatic replay. A published token store remains locked
and requires a fresh unlock operation, including after successful enrollment.

On that screen U selects the primary token; T selects the enrolled recovery
token. Release
verifies a fresh assertion bound to the immutable displayed operation before
TPM unseal and volatile publication. Escape cancels before the private
execution decision; after that decision, completion can race cancellation.
Closing the authority generation reaps its worker before removing the runtime
key. Startup removes old releases before opening input or accepting clients.

Firstboot never releases a key, including for legacy TPM-only stores. It
isolates ownership before application-home provisioning and leaves sealed
stores locked without placeholder writes or token I/O. File and TPM-only
stores are migration inputs only: the portal refuses their credentials.
The console `seal` and `release` commands are removed in this cutover.
A refused ownership migration quarantines an admitted leaf as root-only;
failure before quarantine is diagnosed as unconfirmed isolation. Other
services can continue under the rules in `td-secret/DESIGN.md`.

There is no password, file-key or TPM-only fallback after token enrollment.
Old snapshots may retain prior file keys and credentials. Neither token
recovery nor the read-only status query recovers a lost TPM seed or a changed
PCR policy. The TPM device stays root-owned; the portal receives only the
volatile release, and applications receive only their credential bytes.
`td-secret/DESIGN.md` specifies the memory, physical-bus, rollback and update
boundaries and the separate pinned-emulator oracles.

The secure-attention prerequisites reserve distinct compositor, broker
and portal identities in immutable `/etc/td-principals.tsv`; application
identities are the workload account ledger's rows, and the image's table
holds none. Firstboot checks those reservations against
all account databases and persists their union in
`/var/lib/td/principals.tsv`, retaining retired assignments so updates
cannot reuse their UIDs. The image consumes the compositor assignment at
UID/GID 993, broker assignment at UID/GID 992, and portal assignment at
UID/GID 991. The application accounts, private state, cgroups, socket
authorization and fetch services consume their assignments atomically.
`td-authd/DESIGN.md` specifies the canonical table, account classes, and
durable ledger. The root-configured `td-authd application-start`
prerequisite can consume an activated application account through
td-login and requires its assigned cgroup before executing the fixed
application command. It has no public request endpoint. Stock
application units consume those accounts and require successful firstboot.
Foreign grant-bearing units also require successful root filesystem
preparation.

The paired compositor's physical attention screen selects enrollment and
unlock operations. Secret operations require a complete,
immutable prompt confirmed presented before token acquisition; a queued
frame is not a presentation receipt. Bind the FIDO2 challenge to a fresh
nonce and a domain-separated, versioned, length-prefixed encoding of the
requester, operation and descriptor-pinned arguments. td-owned workers
serialize their requests. Firefox can independently solicit a touch from
a shared key as described in "Using a website passkey in Firefox".
Possession plus user presence is the requested secret-store
policy: a token left available to a walk-up attacker remains usable by
that attacker. This is distinct from the hardware PIN disk/session policy
in `td-install/ENCRYPTION.md`.

The optional `qemu-secret-system --tpm` oracle boots a test-only system
variant through signed selection and verified kexec, using stock firstboot,
service supervision and jailed mail for enrollment, credential replacement,
cold second-token recovery and relocking. The test selector also measures the verified deployment and exact boot
arguments in PCR 11; the second kernel independently verifies that value.
Enrollment still uses synthetic PCR 7, and authenticated firmware entry and
update-safe release are not yet provided. The synthetic extension and
UHID devices remain absent from the shipping system; see
`td-secret/DESIGN.md` for the exact proof and limits.
Its `--powercuts` mode kills QEMU with a submitted write awaiting consent and
after an acknowledged replacement, then requires cold locked startup,
no ready request, fresh recovery consent and the correct old/new credential.
The first cut follows the authority admission receipt; the public client
prints attention instructions only after root validates the queued request.
The host backing storage and TPM emulator stay alive; this is guest-crash
evidence at those boundaries, not a host-power-loss or torn-sector model.

The store, TPM protector, FIDO2 enrollment/release and typed one-operation
writer are connected. The stock direct-kernel VM remains unenrolled;
software and emulator checks do not certify a physical platform's PCR
measurement chain or token timing. No path adds a remote server,
synchronization service or password fallback. `td-secret/DESIGN.md`
specifies the exact format, boundaries and verification limits.

### W.5 td-editor: a td-owned editor for mail and text

**Why.** `td-mail` composes in `$EDITOR`; the image shipped no editor, and
the jail's `/app` cannot see one that is not packaged with the application.
An editor is also the first td program that must render text in a
Wayland window from a source other than a terminal.

**Shape.** A dependency-free Rust crate, `td-editor`, built as a static
target recipe from the checkout with `td-ui` and `td-compositor` staged
beside it (the td-taskmgr shape, since it links the toolkit as a second
crate) and packaged into the `mail` application's store closure as
`/app/bin/td-editor` with `EDITOR=/app/bin/td-editor` in the manifest
environment. It is a native Wayland client: the mail jail already carries
`sockets=wayland`, so the editor opens its own toplevel beside the mail
window, and td-mail reaps it in the background while its own window
continues, as it does for any editor. The static runtime has no shell, so
td-mail executed a plain-word editor command directly and kept `sh -c`
only for shell text, until "Reworked" below. Landed; the in-jail
acceptance test in `td-editor/DESIGN.md` is not.

**Rendering.** Section 3 of `td-term/DESIGN.md` pins a Unifont PSF2
face and a pure renderer over it; td-term draws with it, and in td-ui's
pinned outline face fitted to its cells where the image has it. The editor
borrows the face exactly: the PSF2 reader and pinned face are shared source the
compositor embeds and `td-ui`, the shared UI toolkit (`td-ui/DESIGN.md`),
mounts once for every program that depends on it by path — the editor first
(the way `engine/src/permissions.rs` is shared with td-jail) — and paints
with td-ui's raster, the editor's bounded glyph painter moved into the
toolkit, so every td-ui consumer renders the same cells with one
painter. The one face besides Unifont is td-ui's pinned outline face,
fitted to those cells for live windows (td-ui/DESIGN.md, "The grid fit");
the compositor keeps its own painters over the bitmap face (the attention
sheet among them), the terminal's cell renderer moved into td-ui with
td-term as `vt_render`, over both faces, td-ui's raster is the one every
other toolkit consumer shares, and td-portal's private copy
goes when its chooser moves to td-ui.

**Behaviour, in landing order.** (1) A buffer model and an Emacs keymap
as pure data with tests: movement (`C-a`, `C-e`, `C-f`, `C-b`, `M-f`,
`M-b`, `C-n`, `C-p`, `C-v`, `M-v`), mark and region (`C-SPC`, `C-w`,
`M-w`, `C-y`), kill line (`C-k`), undo (`C-/`), incremental search
(`C-s`, `C-r`), save and quit (`C-x C-s`, `C-x C-c`), and `M-q`
fill-paragraph. (2) The Wayland client: toplevel, keyboard with the
compositor's keymap, frame submission through the shared renderer, and
the resize contract td-term already meets. (3) auto-fill-mode: wrapping
at a configured column while typing, on by default for a mail draft.
(4) flyspell-mode: a pinned, reviewed word list (a source pin like every
other input) and the underline rendition on misspelled words, with
`M-$` correction. (5) Mouse selection through `wl_pointer`, and the
clipboard through `wl_data_device`, which td-compositor already serves
to td-term. (6) Packaging into the `mail` closure as `/app/bin/td-editor`
with `EDITOR` in the manifest environment. Landed.

**Non-goals.** Syntax highlighting, multiple windows, a terminal mode.
The terminal fallback for a headless session is a later increment; the
mail composition path is the one the editor exists for.

**Reworked: composing in place.** td-mail no longer runs an editor
child: it composes in td-editor's document view embedded in its own
window (§W.8, "Composing in place"), so the `mail` package ships no
`/app/bin/td-editor` and sets no `EDITOR`, and the in-jail `$EDITOR`
acceptance test is moot. td-editor stays a shipped recipe and a
library crate, and the system image links it at `/bin/td-editor` as a
system-tree program run from the terminal, like td-photo; the `$EDITOR`
contract in `td-editor/DESIGN.md` stands for callers outside this tree.

### W.6 Opening links and attachments from a jailed terminal application

**Diagnosis.** `td-news` and `td-mail` open links, from a link list,
a key or a Control-press on one, through td-ui's opener
(td-ui/DESIGN.md, "Following links"): the configured browser command,
else `$BROWSER`, else `xdg-open`, run directly without a shell;
td-news's HTML digest goes the same way as a `file://` URL
(`open::file`). td-mail opens saved attachments
through `$OPENER` or `xdg-open`; it ran its editor through `sh -c` too,
until W.5 (a
plain-word editor command then ran directly, until composing moved
into its window, §W.5 "Reworked"). Before the plan below, none of
those existed inside the jail: the `mail` and `news` packages are
static binaries on the data-only `static-runtime`, so
`PATH=/app/bin:/usr/bin` held only the packaged programs, there is no
`sh`, no `xdg-open`, `$BROWSER` was unset, and the host's Firefox
launcher was a path the jail does not see. Outside the jail the image has no
`xdg-open` either, so the unjailed behaviour was already "no browser
opener available". The portal is the designed answer (§E, row 4):
`.OpenURI` hands `http` and `https` to the browser and refuses `file`.
Composing mail had the same shape until td-editor (W.5) shipped inside
the `mail` closure at `/app/bin/td-editor`, and has none now that
td-mail composes in its own window; links and attachments are what
remain.

**Plan.** (1) **LANDED.** td-portal serves
`org.freedesktop.portal.OpenURI.OpenURI` for `http` and `https` as §E's
row 4 now specifies. The plan first said to launch the browser through
its `/bin` entry and have that second Firefox hand the URL to the
running one; the uid-991 portal cannot launch Firefox (only
Firefox's assigned UID can, through root's `td-authd
application-start`), and a second jail per click would only forward
the URL anyway. The portal therefore calls the running Firefox's
remote-control `OpenURL` itself, after the broker authenticates the
holder, and the §B.2 suffix grant lets Firefox hold that
profile-suffixed name. (2) **LANDED.**
`td-open LINK` is a td-owned static program, dependency-free Rust that
mounts td-busd's message codec and client opening (and, since (3),
td-secret's descriptor module), built by its own recipe and copied with
its debug companion into both the `mail` and `news` closures at
`/app/bin/td-open`; both manifests set `BROWSER=/app/bin/td-open`. It
authenticates to the session bus as the application's UID, calls
`OpenURI` with its own `handle_token`, waits up to 30 seconds for that
Request's `Response`, and exits 0 only for response 0. `td-open --with
firefox|web LINK` also sets the request's `td.handler` option, so a
caller may ask for td-web link by link (§E row 4); `--with web` with a
file is refused before any request, since td-web opens no file. The mail
manifest also sets `OTHER_BROWSER=/app/bin/td-open --with web`, the
browser td-mail opens a page's link in with Shift held, so Return opens
it in Firefox and Shift+Return in td-web unless td-mail's `browser` and
`other_browser` say otherwise. The applications
carry no D-Bus code, and neither needs a bus name: a portal call is the
default grant. td-ui's opener discards the helper's stderr and reports
only that it started, so a link that does not open is diagnosed from
the portal's `TD-PORTAL-OPEN-URI` journal line, which names the caller,
scheme, response and outcome. A browser command in an application's
own configuration still takes precedence over `$BROWSER`. (3)
Attachments: saving goes to the writable `Downloads` grant the mail
manifest carries, which is the directory Firefox already shares. Opening
an attachment, or td-news's digest, needs `OpenURI.OpenFile`. **The
portal side LANDED** (§E row 4) as a copy rather than a grant: the
descriptor's bytes go into a directory only the portal writes and only
Firefox reads, so no application gains a filesystem grant and Firefox
never opens a path an application can still change. **The helper side
LANDED** too: `td-open` takes an absolute path or a local `file://` URL
(empty or `localhost` authority, percent-decoded) besides a link, opens
the file read-only in the application's own view, requires a regular
file, negotiates descriptor passing with the bus and sends
`OpenFile("", h 0, {handle_token})` with that one descriptor (UNSAFE.md
§23). The mail manifest also names it as `$OPENER`, which td-mail runs
with a saved attachment's path; td-news's digest reaches it as the
`file://` URL td-ui's opener passes to `$BROWSER`. (4) The
application-side change in the two crates: prefer `$BROWSER` when set
before probing `xdg-open`, so the manifest environment is enough and no
`sh -c` is involved. Both programs' links do, through td-ui's opener,
so with (1) and (2) a link from td-news or td-mail opens in the running
Firefox, and with (3) td-mail's attachments and td-news's digest open
there as read-only copies.

### W.7 Relaunching a shipped application

Mail and news launcher cards ask root to start their declared td-svc units,
which execute `td-authd application-start` as described in §L. There are no
`/bin/mail` or `/bin/news` shell entry points. Windows are independent of a
terminal and close when their application exits. The units retain
`restart=never`; a failed client is not restarted automatically. The
launcher can start it again after it exits.

An ordinary boot opens neither window. The units and workspace switches
around them name `/run/td-applications-on-demand`; only an oracle starts
them at boot to collect its evidence. Logs belong to the application
accounts, under `/var/lib/td/applications/65537/.td/app/mail/state/td-mail/`
and `/var/lib/td/applications/65538/.td/app/news/cache/td-news/`.
Configuration remains editable in the human's `.config/td-mail` and
`.config/td-news`, exposed only through the matching explicit grant.

### W.8 td-mail and td-news: the two applications as td code

**Decision.** `tmc` and `tn` come into this repository as `td-mail` and
`td-news`: root crates that DEVELOPMENT.md's discovery rule gates as
dependency-free, built as td-firstboot, td-sh and td-util are built, by
rustc on a local source and linked static, and shipped through the same
`mail` and `news` packages, units and provisioning as
today. What goes with that: the two GitHub pins and their archive
hashes, the `tn-source` and `tmc-source` seed rows, the two feed-index
rows, the two vendor closures the Cargo runner builds, and
`recipes/locks/tn` and `recipes/locks/tmc`; both trees are
declaration-pinned by `seed/local-source-roster.txt` and re-derived live
from the checkout instead, cheaply. The two repositories are frozen
after the import with a pointer here, and their `td` branches deleted
once nothing pins them.

**Std only is the condition, not the aim.** The gate asserts every
`td-*` root crate's lock dependency-free (`builder/src/affected.rs`), so
the crates cannot land at the root until they are. Today `tn` is 5,100
lines with ten direct dependencies and a 142-crate closure; `tmc` is
18,500 lines, ten and 135. Where the weight is, by the crates only each
dependency brings: `ureq`, the HTTPS client, 42 to 44 exclusive and 87
to 95 in all, including the closure's only C and hand-written assembly
(`ring`) and the ICU tables `url` pulls in; `html2text` 23, a whole
HTML5 parser; `chrono` 19 (tn only); `toml` 6; `tempfile` 4 exclusive
but 46 to 54 in the lock, as a dev dependency; `regex` 4 (tmc only);
`serde` and `serde_json` shared; `redb` and `libc` one each. Outside
tests the two carry five and six `unwrap`s and six and nine `unsafe`
blocks, every one of them terminal handling.

**What each becomes.** HTTPS: the fetch service below. JSON: a copy of
the engine's `json.rs`, which parses and serializes. TOML: a parser for
the flat subset the two configurations use. HTML: one td-owned renderer
both crates carry, block elements to lines, links as their text and URL,
entities decoded, tables and nested lists rendered plainly; that is the
one quality trade, and it can grow. Dates: a civil-date formatter over
`SystemTime`, with no zone data, which is what the jail shows now in
effect. Cache: files under the cache directory, one per item keyed by
hash, and one state file, in place of `redb`. Terminal: the surface
td-sh records in UNSAFE.md, raw mode, window size, a readable poll and
signal dispositions over opaque termios bytes, copied into each crate, as
td's then one-package locks required, and recorded twice. Patterns: td-txt's
engine where tmc's rules take user-written expressions, so that
configuration contract does not narrow. Base64 by hand; `tempfile`
replaced by a unique name under the std temporary directory. The
`unwrap`s go in the import's rule pass.

**The fetch service.** The one thing std cannot do is TLS. AGENTS.md
principle 2 lets td write the primitives under it (`td-primitives`); the
protocol engine stays rustls's for now, as a choice rather than a rule.
AGENTS.md foresees the control-plane programs rebuilt as
target recipes once the target toolchain exists, and the td-net tier is
the one tier with an external closure; it already carries a bounded
HTTPS client, `net/src/http.rs`, ureq over rustls, `td-primitives` and
webpki-roots, plus td-inflate for content decoding. So:

1. `td-fetchd`, an applet of the td-net multicall, built as a target
   recipe through the Cargo runner from the checkout's `net/`, `engine/`,
   `td-fs/`, `td-calendar/` and `td-primitives/` trees and the committed
   lock's vendor closure: the
   first target-built control-plane program, and the one target network
   client. The human `[fetchd]` remains at `/run/user/1000/td-fetch/socket`.
   Mail and news have `[mail-fetch]` and `[news-fetch]` at
   `/run/user/65537/td-fetch/socket` and `/run/user/65538/td-fetch/socket`.
   Each runs as its application's account; its directory is mode 0700
   and socket mode 0600. The application requires that service and takes
   only its own runtime's socket. The jail mounts the directory, so
   reconnection after a restart reaches the new socket. These daemons run
   on every boot after firstboot, beside their jails in the account's
   session cgroup; the jail's resource cap does not count its fetch daemon.
   They share no credentials or connections with the human service, the
   portal, each other or `web`'s `[web-fetch]` (td-web/DESIGN.md §3),
   which serves twelve counted requests at once (`--workers 12`, item 3):
   td-web's four navigations and eight subresource fetches, stopped ones
   included, so a navigation never waits behind a page's sheets or
   pictures; a page's pictures take at most six of the eight subresource
   fetches, sheets' included in the count, so the next page's sheets
   keep two (td-web/DESIGN.md §10, "Slots").
2. The grant is `sockets=fetch`, beside `sockets=wayland`. §C's mount
   plan step 12 binds the `td-fetch` directory into the jail's runtime
   directory when it is granted, read-only like the bus and as a
   directory like Pulse's runtime, so the socket a restarted service
   makes is the one a running jail connects to; the stage-2 readback's
   name roster admits it and requires the socket under it; no
   environment variable is added, the path under
   `XDG_RUNTIME_DIR` being the contract. `mail` and `news` take the
   grant and lose `shared=network`, so their jails get the isolated
   namespace with loopback alone and the resolver is no longer bound.
   The CA bundle still is: td-jail binds it into every jail's
   `/etc/ssl/certs`, where a jail without the network has nothing to
   verify with it; unbinding it from such jails is a td-jail change for
   a later landing. Firefox keeps `shared=network`; it has its own TLS.
3. One request per Unix connection, a text header block and then the body.
   The client writes `td-fetch 1`, `method GET` or `POST`, `url …`, zero
   or more `header name: value` lines with the name in lower case,
   `limit N` for the most response bytes it will take, `redirects N`
   for the most redirects it will have followed for it, `body N`, a
   blank line, and N bytes. The service replies `td-fetch 1`,
   `status 200`, `header` lines, `body N`, a blank line and N bytes, or
   `td-fetch 1`, `error reason`, a blank line. A line is at most 8 KiB
   and a head at most 64 headers, in either direction; an `error` line
   is cut at the bound, not refused. The service refuses any scheme but
   `http` and `https`; a host that names, or resolves to, a loopback,
   unspecified, link-local, broadcast or multicast address, the
   v4-mapped and v4-compatible v6 forms and all of 0.0.0.0/8 included,
   since td's own loopback listeners are inside the shared stack and
   the grant must not reach them; a request body over 32 MiB; a
   response over the client's limit or 64 MiB; a response header over
   the line bound; and `redirects` over five, whatever the method. A
   `POST` asking for one to five is malformed: a redirected body is a
   different request. The address policy is applied in the resolver
   ureq calls before every connection, so it judges the host and port
   ureq itself parsed, for the first hop and for every redirect. It
   follows at most five redirects for `GET`, as many as asked when
   fewer, and none for `POST`; beyond a count of one or more is ureq's
   refusal, handed on as a transport error, and beyond none the `3xx`
   itself. It drops `authorization` and `cookie` on the way as ureq
   does, so a client that carries a credential across a redirect asks
   for none, is handed the `3xx` with its `location`, and follows it
   itself, a relative one joined against the URL it asked for; sends
   `Accept-Encoding: gzip, deflate` for counted requests. td-inflate
   decodes gzip (including concatenated members) and zlib-framed deflate;
   raw deflate, unknown or stacked encodings, corrupt streams and trailing
   data are refused. The client's limit, capped at 64 MiB, bounds decoded
   bytes before each expansion; compressed input has its own 64 MiB cap.
   Decoded replies omit `content-encoding` and the wire `content-length`,
   with `body N` naming the decoded length. Bodyless 204/304 responses keep
   their metadata without decoding. Streaming keeps identity negotiation
   and refuses unsolicited compressed responses before sending a body.
   This is the same in-tree inflater used for source archives and PNG,
   with no new external dependency. The service gives the whole
   exchange with the origin, redirects included, five minutes over
   `http.rs`'s connect deadline: ureq's whole-exchange deadline, which
   starts when the exchange is called and bounds every read and write
   under it. A bounded number of
   connections are served at once, four, or as many as a unit's
   `--workers N` names, at most sixteen; the rest wait.

   A counted request may carry `deadline N`, N milliseconds from 1 to
   300,000, which gives its exchange with the origin, redirects included,
   N in place of the five minutes, by the same whole-exchange deadline;
   a streamed request refuses the line, its bounds being the service's.
   The name lookup stays outside it, the recorded gap below. td-web asks
   it of each subresource hop: for a sheet, what is left of its page's
   wait for its sheets, so a sheet no one will apply holds no worker past
   it; for an inline picture, what is left of its own 30 s
   (`PICTURE_WAIT`) from when it was asked, so a picture whose origin
   never answers holds its worker and slot at most that long. An older
   service refuses the unknown line.

   A counted, non-public request may carry `tls-ca N`, where N is 1 to
   65536, with `redirects 0`. After the blank line it sends N bytes of
   PEM CA certificates, then the declared request body. The service uses
   only those roots for this HTTPS request, with ordinary signature,
   expiration and hostname verification. Empty, invalid or oversized
   bundles fail; HTTP, streaming, public-policy and automatic-redirect
   combinations are refused. The service never reads a caller-named
   certificate path or changes global roots. Reused HTTPS agents are scoped
   to the exact CA bytes (or the public-root choice), address policy, redirect
   limit and whole-exchange budget. An older service refuses the unknown
   field, without fallback.
   td-mail's optional per-account `tls_ca_file` is an absolute path read
   at account connection, bounded to the same size. It supplies these
   bytes only for the origin of the configured `well_known_url`; other
   origins use public roots. The file must be visible to the application
   in its jail. This changes TLS trust, never the destination policy.

   An explicitly configured host service may grant at most 64 canonical
   absolute Unix socket paths with repeated `--allow-unix PATH`. A counted
   request selects one exact path with `unix-socket PATH`, `redirects 0`,
   no `tls-ca`, and the fixed logical origin `http://localhost` without a
   port. Public, streamed and automatic-redirect combinations are refused.
   The service uses its own HTTP parser to check the origin, performs no
   DNS lookup and has no TCP fallback. Before each request and connection
   it checks the same-UID mode-0600 socket in a mode-0700 directory, with
   physical root/current-UID ancestors (writable ancestors must be sticky).
   Root and same-UID namespace writers are trusted. Connecting has a
   deadline through td-fs's bounded connector; pooled blocking Unix I/O
   retains per-exchange read/write deadlines. The exact socket path is
   part of the pool key. Image fetch services grant no paths by default.

   Counted, non-public HTTPS or granted Unix requests can reuse a connection when GET
   explicitly requests zero redirects, or POST carries a nonempty body.
   Every exchange supplies fresh headers and credentials. Each agent is
   exclusively checked out until its bounded response is fully consumed;
   errors or incomplete bodies discard it. A service retains at most four
   idle agents, each with one idle connection, beside its active
   workers. Checkout and return retire agents after four idle seconds,
   sixty seconds of lifetime or sixteen completed exchanges; there is no
   background idle reaper. ureq still keys sockets by origin and applies
   address policy when connecting. Network HTTP, automatic redirects, empty POST,
   public-policy and streamed requests do not reuse pooled connections.
   ureq does not resend a request on a pooled connection, and an empty
   mutation stays off one regardless; a nonempty POST is not replayed
   after its body is sent.

   ureq caps every raw read and write, the TLS handshake's included, by
   what is left of the exchange's deadline, on a reused connection as on
   a new one, so the deadline needs no wrapper. Public roots are ureq's
   webpki-roots configuration, from the package td-net pins exactly,
   over rustls with td's own provider, `td-tls-provider`, and TLS
   1.2/1.3; each agent builds
   its rustls configuration once, so session resumption is scoped to one
   agent. Custom roots replace public roots, each first held to rustls's
   trust-anchor parse, since ureq would skip one it cannot parse.
   Streaming retains its separate process and idle-deadline policy below.
   Blocking DNS remains the recorded gap.

   A request may carry a `stream` line, with no value; without it the
   above is the whole protocol, unchanged. With it, the reply head ends
   in `stream` where it would say `body N`, and the body follows as
   frames, each `chunk N`, a line, and then N bytes, N from 1 to 64 KiB,
   written as soon as the origin's bytes are read; the stream closes with
   an `end` line, or with an `error kind: reason` line, cut at the line
   bound, when the origin breaks off mid-body, a bound is passed or the
   limit is crossed. A refusal or a failure before the origin's head is
   the same `error` head a counted request gets. Every rule above holds
   for a streamed request: the scheme and address policy, the line,
   header and body bounds, the redirect and `POST` rules, identity
   encoding, and the response limit, which bounds the sum of the frames;
   the frame that would cross it is not sent, and the stream ends `error
   refused: response over N bytes`.

   ureq cannot interrupt a read, and an origin can keep one going past
   any deadline: a head or a chunk header a byte at a time. ureq holds a
   chunk size line to its input buffer, but the memory bound below does
   not rest on that. So a streamed request's exchange with its origin
   runs in a process of its own, `td-fetchd origin`, the same binary
   started again under that name, which reads the request on its stdin
   and writes the
   streamed reply on its stdout for the service to relay frame by frame.
   The five minutes are replaced by three bounds. An idle deadline of
   two minutes is on every read and write against the origin, the
   handshake, the head and every redirect included: with no
   whole-exchange deadline set, ureq sets these as the socket's own
   timeouts before each operation, and the process keeps no connection
   for reuse and makes each redirect's connection afresh. A total of
   thirty minutes is kept by the relay, which waits
   on the process in slices of a quarter second and kills it at the
   total whatever it is waiting on; writing the head or a frame to the
   client is held to the total too, so a client that stops reading
   cannot keep the process past it: a write still waiting at the total
   ends the connection, and any last line is written once the process is
   gone. A memory bound of 64 MiB, the request body's cap and room for
   the binary, TLS and the frames, is kept by the process itself, which
   reads its own resident and swapped size every 10 ms and ends with a
   status of its own past it, or as a failure if it cannot read it; the
   relay ends the stream `error refused` naming the bound, and what the
   process can hold is the bound and what it takes in within one look.
   Two minutes is twice `http.rs`'s stall bound because a model's first
   token after a long prompt, or reasoning it does not stream, can be a
   minute of silence from a provider that sends no comment to fill it;
   thirty minutes is six times the counted budget, tens of thousands of
   tokens at a slow provider's rate, and still an end to an origin that
   keeps a stream alive a byte at a time. All three are the service's,
   the same for every request: a client wanting less closes the
   connection, which is how an application interrupts a stream. A client
   says nothing after its request, so between slices the relay reads its
   connection, and a close, even of its writing half only, or a byte out
   of turn ends the stream and kills the process within a quarter
   second, whether or not the origin is sending. Each frame written to
   the client has the client budget to itself, within the total, and the
   client module waits for a streamed head as long as the total and a
   minute more, and for each later frame seven minutes.

   The process dies with the service. Its pipes close when the service
   does, which ends it at its next read of the request or write of a
   frame; a read the origin keeps going would hold it, and td-net
   forbids `unsafe`, so no parent-death signal can be armed: the process
   instead checks, before it reads its request, that its parent is the
   service that named itself on its command line, and looks again every
   10 ms, ending when the service is gone. A name lookup that never
   answers is ended the same ways and by the total.

   A streamed request holds a worker only while its request is read, and
   a refused one while its one-line refusal is written: once it holds
   one of eight places for streams, its worker's place goes back, so
   open streams do not delay counted requests, and a ninth streamed
   request is refused by name until one ends. A place is given back
   after its process has been killed and reaped. Each stream costs a
   process, about 3 MiB resident with two threads before it connects,
   and its exchange's TLS state, beside two threads in the service: one
   relays to the client, and one hands the request over, holding its
   body until the process has it, then reads the process's reply. At
   most six of a stream's frames are in the service at once: four
   waiting, one being read from the process and one being written. A
   client slow to read holds the process back rather than growing the
   service. In all, the service holds at most its workers' count of
   counted requests, four unless its unit names more. `[web-fetch]`
   names twelve, so it holds at most twelve, four navigations and eight
   subresource fetches, each able to hold what any counted request may
   below, a compressed body up to the response cap included; only a
   decoded or identity body is held to td-web's own limit, 16 MiB for a
   navigation, 1 MiB for a sheet and 4 MiB for a picture. The service
   runs outside td-web's jail with no memory cap of its own, so a
   hostile page's eight subresources (twice the four before td-web's
   slots were raised, 2026-12-08) can each hold the three 64 MiB
   buffers below while decoding, 1.5 GiB at most, and a compromised
   td-web asking its own limits twelve such, 2.25 GiB; a cap on the
   unit is to come.
   While decoding, each can hold a compressed body, decoded aggregate and
   one gzip member, each bounded at 64 MiB, plus allocation capacity and
   decoder tables. It also holds eight streams' request bodies
   of up to 32 MiB with their frames; the eight processes hold up to
   their bound each, and what one look lets past it. The client module
   carries `get_stream` and `post_stream`, whose `Stream` hands over a
   frame at a time and holds each frame to 64 KiB, a bound a recipe test
   holds to the service's, and their sum to the limit; neither
   application calls them, and td-agent's model client
   (`td-agent/DESIGN.md` §5) is the first that does, streaming each
   turn through `post_stream`.

   A request may carry a `public` line, with no value, for a URL that
   neither the person nor the application chose: td-agent's `web_fetch`
   (`td-agent/DESIGN.md` §12), whose model picks it, and td-web's
   subresources and redirect hops to another host, a form's POST sent
   again by a `307` or `308` among them, which a page picks
   (`td-web/DESIGN.md` §4); `td-fetch-client`'s `get_public` and
   `post_public` send it, with no redirect followed. Every address the
   resolver returns is then also judged by the egress relay's predicate
   (item 6), against this machine's own addresses and networks read
   once for the request, so a model's URL reaches no LAN host, no
   private, shared or translated address, and no listener on this
   machine's routable address, whatever it names; one refused address
   refuses the request, as in item 6. Without the line nothing changes:
   the grant still reaches a LAN, as `shared=network` did. An older
   service refuses the line as an unknown head key, so a client asking
   for it never gets less. The client module's `get_public` sends it
   with `redirects 0`, its caller judging each `location`;
   `post_public` likewise; and
   `get_public_within` with a `deadline` too.
4. Evidence. The boot VM has no route out, so the evidence is the socket
   and the policy: `[fetch-evidence]` connects as the UI user, asks for
   an unspecified-address URL and expects the exact refusal; inside the jail, the
   stage-2 readback already requires every granted socket to be present
   and mounted read-only, so `TD-MAIL-RUNNING` under the grant proves
   the socket reached the instance; the marker `TD-FETCH-OK` is latched
   as an exact line, a kernel record on its end aside, and required by the
   oracle. Host side, the crate's
   own tests, which the `net-test` preflight runs, serve the applet
   against a std `TcpListener` on loopback under an explicit allow flag
   and pin the framing, the caps, the header rules and the redirects, a
   `deadline` given up at what it asked and `--workers` places taken,
   and, running the built binary as the service with test-only shortened
   bounds that only the allow flag admits, a streamed request's frames
   as they arrive, the idle deadline, the total and the memory bound
   each ending a stream and the origin's connection with it, the limit
   over the frames' sum, an origin's failure mid-body, a client's
   hang-up during the origin's silence and while a write to a client
   that stopped reading waits, such a client held to the total, open
   streams leaving the workers to counted requests and a ninth refused,
   and the origin process ending with a killed service; no recipe check
   builds td-net.
5. What this buys, exactly: the applications hold no socket but a unix
   one, resolve no names, perform no TLS verification, and their closures are
   std; TLS trust, timeouts and body caps live in one reviewed place,
   and a jail that lost its grant loses the network entirely rather than
   its unmounted sockets. What it does not buy: a destination policy. An
   application with the grant reaches any `http` or `https` host the
   machine can, as `shared=network` allowed, less loopback and the link;
   a LAN, and a listener on the machine's own routable address, are among
   what it reaches unless the request says `public` (item 3); and a name
   that answers the resolver one way now and
   another way later is defended only as far as the address it returned
   is the one connected to; and a name lookup is outside every deadline
   of a counted request, since the address-policy resolver looks a name
   up through a blocking call, so
   a resolver that hangs holds a worker until it answers (a streamed
   request's lookup is in its origin process, which the total ends).
   All four are recorded as gaps. §L's claim list gains the sentence:
   `sockets=fetch` mediates the transport, not the destinations. §B.6's
   row "Nothing on the target fetches" and §B.7's "reuse only in the
   control plane" are amended by the landing that ships the applet, in
   that landing.

6. **The egress relay, td-fetchd's destination-carrying sibling.**
   td-agent's workspaces reach the network only through a proxy its
   tool host serves inside the jail, whose connections td-agent judges
   against the workspace's policy and opens through `td-egressd`, an
   applet of the same `td-net` tier (td-agent/DESIGN.md §10). It is
   not a grant: no jail binds its socket, and no package's `sockets=`
   names it. The relay answers td-agent alone, at `td-egress/socket`
   under the launch's runtime directory, beside `td-fetch/socket`,
   with the same 0600 socket in a 0700 directory, the same bind and the
   same end with the launched program; `td-net launch` serves it only
   for td-agent. On td the `egressd` unit serves it as td's account at
   `/run/user/1000/td-egress/socket`, beside the fetch service's, where
   no jail binds it either. Its protocol is one request per connection, a
   `td-egress 1` line and either `probe` or `connect HOST PORT`, a host
   being an IPv4 address, an IPv6 address bare or in brackets, or a DNS
   name of letters, digits and hyphens whose last label is not a number,
   decimal or `0x` hexadecimal (the resolver would read `10.1` or
   `0x7f.1` as an address), and a port one to five digits;
   the answer is `ok` or `error malformed|refused|transport: why`. After
   `ok` the connection carries the destination's bytes both ways until
   either side ends or fails, five minutes pass with no byte moved
   either way, or an hour passes; then both connections are shut whole,
   so a protocol that half-closes one direction and goes on in the
   other is not carried. Each read and each write waits only as long as
   those deadlines allow: a destination or client that stops reading
   while nothing moves the other way is let go at the idle deadline,
   and one that stops reading while the other way keeps moving, at the
   total.

   A name is resolved once, by the relay, within ten seconds, with at
   most 32 lookups under way, those given up on included; every address
   it returns is checked, and one refused address refuses the request,
   so a name that also resolves somewhere private reaches nothing. The
   address connected to is one of those checked, all of them tried
   within thirty seconds. The predicate is its own, stricter than item
   3's. It refuses loopback, 0.0.0.0/8, link-local, broadcast,
   multicast and 240.0.0.0/4, RFC 1918, carrier-grade NAT
   (100.64.0.0/10), 192.0.0.0/24, 198.18.0.0/15 (where local proxies
   map names), the cloud platform endpoint 168.63.129.16; IPv6
   unspecified, unique-local and site-local, NAT64's local-use prefix
   whole; and the IPv4 address carried by an IPv4-mapped, SIIT,
   IPv4-compatible, NAT64 well-known-prefix, 6to4 or Teredo (server and
   client) address. It refuses this machine's own addresses and
   networks too, read on each request without `unsafe`: from
   `/proc/net/fib_trie`, every local route, an AnyIP prefix included,
   and every network routed straight to a link that holds one of them;
   from `/proc/net/if_inet6`, every address; from
   `/proc/net/ipv6_route`, every route with no next hop that holds one
   of those. A network that holds none of the machine's addresses is a
   tunnel's route to the far side, a VPN's split routes included, or a
   route to nowhere, and is not taken; nor is a prefix shorter than /8,
   or /16 for IPv6, which is a tunnel's way to everything even when it
   holds the tunnel's address. Failing to read the lists refuses the
   request.

   Of item 5's gaps, the relay closes the destination policy, which is
   td-agent's, and bounds its name lookups. It does not close the rest:
   a neighbour reached through a gateway, on a network this machine has
   no route of its own to, is reached; so is the LAN through a NAT64
   with a network-specific prefix, whose IPv4 address the relay cannot
   know; and a name is defended against rebinding only as far as the
   address connected to is one checked. The relay sees TLS as
   ciphertext, so td-agent's policy is by host name, and a host that
   fronts other domains carries them. On td the relay is served by
   the `egressd` unit (item 6).

**Sequencing.** (1) The fetch service, proven in the boot with the
current pinned `tn` and `tmc` switched to it: the last pin bump. (2) The
rest of the conversion on the two repositories' `td` branches, checked
offline against the shipped configurations as the refresh fix was
(§W.4's `password_file` stayed until the secret manager's first
increment, which landed while the conversion was in flight; the
import carries the portal as td-mail's own source, below). (3) One
import landing, principle 4: `git subtree add` for
both so history and blame survive; the rename to `td-news` and `td-mail`
in crates, binaries, td-jail's process-token program names and the
configuration directories, `~/.config/td-news` and `~/.config/td-mail`,
nothing persistent existing yet; the recipes moved to `Recipe::mesboot`
local sources; the package tables and `/bin` entries repointed;
td-firstboot's provisioning updated; and every pin, lock, vendor, index
and digest artifact deleted. Then the boot, which the gate does not run
(§H). W.6's `td-open` and W.7's relaunch are unchanged by any of this
and land on the td crates.

**Review of the import.** About 24,000 lines arrive at once, and the
panel reviews diffs, not codebases. The subtree commit lands
byte-identical to the two source commits it names, so a reviewer
verifies identity rather than reads; it carries a waiver naming the
approving human; and every change td's rules require, the `unwrap` pass,
the UNSAFE.md entries, the renames, is an ordinary reviewed commit above
it.

**Landed.** The two trees are `td-mail/` and `td-news/` at the root,
subtree-added from the `td` branches of the two repositories, which are
frozen at the commits the import names. Each is a std-only root crate
under td's deny lints, its shared modules (`json`, `toml`, `html`,
`civil`, `kv`, `term_sys`, `td_fetch`, and `xml`, `regex`, `b64` where
used) landed copied byte for byte between the two and held so by a
recipe test; `json`, `toml`, `html`, `civil`, `kv` and `td_fetch` have
since become the td-json, td-toml, td-html, td-civil, td-kv and
td-fetch-client crates both depend on by path (AGENTS.md principle 2).
td-mail's `regex` module carried a copy of td-txt's engine; it keeps
only its rules-dialect adapter over the td-regex crate, which td-txt
includes by path. Each tree is built by a static Cargo recipe over
the tree interned as its `<crate>-source` seed, its td sibling trees
staged beside it
(`local_source_trees`), with the local-source exclusions specified in
`DEVELOPMENT.md`. Each crate's identity is
declaration-pinned by `seed/local-source-roster.txt` and re-derived live
from the checkout on every run; a change to a retained input moves no
committed row (that is the whole point — see `DEVELOPMENT.md` "Ready").
The pins, seed rows,
feed-index rows and `recipes/locks` closures of `tmc` and `tn` are gone;
the packages, `/bin` entries, units, boot markers and provisioning are
unchanged in shape, with the programs, the process tokens and the
configuration directories renamed. UNSAFE.md §17 and §18 record the
terminal surface, once and once more for the copy. The credential
portal (§W.4), which reached `tmc` as a source patch the recipe
applied, is td-mail's own source from the import: `secret = "portal"`,
the account name as the credential name, the packaged
`/app/bin/td-secret get`; `password_file` is gone from what td-firstboot
provisions. Per-user state the
old names kept (`~/.config/tmc`, `~/.cache/tn`, drafts, the spam model)
is abandoned rather than migrated: there was no release, only
development VMs, and td-firstboot provisions the new directories on the
next boot. The import commit is the frozen trees byte for byte; what its
review found in them is fixed in the commit that follows the rename, and
the trees' home is td from there on.

**Reworked: td-news draws in a td-ui window.** This paragraph is the
record of an increment since superseded: both programs draw in td-ui's
widget window now ("Reworked again", below) and the cell screen it
describes is deleted (`td-ui/DESIGN.md`, increment 13). The terminal was
the shape the two programs arrived in, not a decision about how td shows
them, and it cost each a raw-terminal layer with an `unsafe` surface
(UNSAFE.md §17 and §18), the `devices=tty` grant, a td-term window to
live in and the relaunch problem §W.7 describes. td-ui's cell screen
keeps the shape the views draw in, rows and columns of styled cells, and
presents it as a plain Wayland toplevel, so the views move whole.
td-news goes first: its views paint a `Screen`, its keys arrive
translated from the keyboard's chords, a click is the cell under the
pointer and a wheel frame is rows of travel; its backend thread's
channel is read by the window's poll each turn. Two things change for
the reader with that: the wheel now scrolls the article view, which its
help line always promised and the terminal's mouse-off there prevented;
and the article view's text selection, which that mouse-off existed for,
is gone, since the toolkit's screen has no selection and no clipboard.
Copying article text is a toolkit increment to come, not a reader
change. The terminal layer and `term_sys.rs` are gone, the crate forbids
`unsafe` outright and UNSAFE.md §18 is retired. The crate depends on
td-ui by the one sibling spelling the gate admits, so its recipe is
`Recipe::rust` with `td-ui` and `td-compositor` staged beside it, as
td-taskmgr's is, a static PIE rather than direct rustc's fixed-address
executable; rust-userland-auto-test holds it to that shape. The `news`
package keeps `sockets=wayland;fetch` and drops the terminal grant; the
`[news]` unit launches it `direct` as Firefox is, with no `terminal`
ordering, and is ready when the compositor's layout report names its
toplevel by app id in a record anchored at its every field, so a title
cannot forge one, polled to the unit's timeout as td-term's socket probe
was. td-firstboot's provisioning, the fetch service, the boot marker and
the evidence unit are unchanged. td-mail followed in its own increment
by the same route: its views keep their cursor-and-attribute writer,
`Terminal`, now a render's writer over the window's `Screen` with the
theme's colours as styles and the HTML rendering's SGR sequences read
into cell attributes, so the view files are untouched but for the
mailbox list's account switch, which reopens a lone account, and the
hint and help that say so; its keys, clicks and wheel travel arrive
translated as td-news's do, into the client's own key type; the session
polls the backend's channel, the pending actions and the idle-sync clock
each turn; the draft is retained and the editor spawned as before, a
path §W.5 still owns. The window opens before the account connects, the
session's one connector thread making the connection behind it, the
backend holding every command until the connection is decided and the
mailbox list loading until then, so the credential and discovery round
trips never hold the toplevel the unit's readiness waits for and nothing
is read from the cache that the connection supersedes. The same terminal
text selection goes with it. Its terminal layer and UNSAFE.md §17 are
retired, the `mail` package drops `devices=tty`, and the `[mail]` unit
launches it `direct` with the same anchored layout probe. With both
moved, §W.7's relaunch problem is a launcher request for a window rather
than a pty, and no shipped application needs the terminal grant.

**Reworked again: td-news shows its lists and reads an article in
td-editor's document view.** The cell screen kept the terminal's shape,
a grid of styled cells, and that is the wrong abstraction for a reader:
the feeds and the articles are lists, and an article is a text to read.
td-news now draws in td-ui's widget window (`td-ui/DESIGN.md`, "Widget
window"): every view is an action bar whose labels are the view's keys,
a body and the status row, the body a toolkit `List` for the feeds, for
the articles under a search field and for an article's links, or
td-editor's document pane (`td-editor/DESIGN.md`, "Embedding the
document view"), read-only, for the article, a window of the log and the
help. The pane brings back the text selection the cell screen lost, by
drag, and the arrows, Home and End are its own chords; the reader's
letters, the wheel and the page keys scroll it and the lists by what the
layout shows, so the terminal reader's `page_size` key and its `[theme]`
colours are read as unknown keys and ignored, the window drawing in the
toolkit's palette; its `scrolloff` is read as it was, the rows the lists
keep shown past the selection on each side (`List::reveal_within`,
`td-ui/DESIGN.md`), so what follows the item being read stays in view.
`Ctrl-C` copies the selection to the system clipboard through the
widget window's `Clipboard`
(`td-ui/DESIGN.md`, increment 16): the reader captures the selection
when the pane asks for a copy and offers it while the chord is still
being delivered, since the clipboard takes a selection only at the
press it answers, and the status row says whether it was taken or why
not. The crate depends on `td-editor`
beside `td-ui`, by the same sibling spelling, and its recipe stages the
`td-editor` tree with the two it staged; the package, the unit and its
readiness probe are unchanged. td-mail follows in two increments: its
lists and reading, below, then composing in an editable pane in place of
the `$EDITOR` child. The cell screen and its window are deleted
(`td-ui/DESIGN.md`, increment 13).

**Reworked again: td-mail shows its mailboxes, messages and threads in
lists and reads a message in td-editor's document view.** The client
keeps its view stack, and each view keeps its keys, its backend traffic
and its pending-write bookkeeping; what a view lost is its cell writer,
and what it gained is a scene: the window's title (the header row the
terminal drew), an action bar whose labels are the view's keys, a text
entry while it reads a folder name or a search, a body that is a list of
rows or a text, and the status row. The session lays the scene out in
the widget window each frame, a toolkit `List` for the mailboxes, the
messages, a thread's messages, a move-to-folder picker and a message's
links, and td-editor's read-only document pane for a message, a thread
read whole, the help and the retention and rules previews, reloaded only
when the text it shows or the pane's columns change. The list keeps its
selection in view, a press on a row is the row's key to the view, the
wheel's travel a scroll key per row, and over a text the pane's own
scroll; a view asks for the pane to move with a `Scroll` action, so the
reading keys are the pane's and the arrows, Home and End its caret's,
which brings back selection by drag. A bar label may stand for a
dropdown of the view's keys rather than one key: the mailbox list's
Folder label opens the toolkit's context menu of its folder actions
under the label, New folder and Delete folder with their keys as
shortcuts, the latter disabled while the list has no rows, which has
every key and press while it is open (the row it activates is that key
to the view; Escape or Left, a press outside it, a focus loss or a
resize dismisses it; the wheel scrolls it where the surface shows it
short) and is painted over the frame, and which closes by itself when
the view it was opened for goes under it; the keys themselves, `+` and
`d`, are the view's as before. HTML is rendered to plain text, without
the terminal's rendition sequences. The terminal client's
`scrolloff` and `[theme]` keys are accepted and ignored (td-news reads
its `scrolloff` again; td-mail's lists follow in their own increment);
`mouse = false` still turns the pointer off. The crate depends on
`td-editor` beside `td-ui`, by the same sibling spelling, and its recipe
stages the `td-editor` tree with the two it staged; the package, the
unit and its readiness probe are unchanged. The cell screen and its
window are deleted (`td-ui/DESIGN.md`, increment 13).

**Composing in place: td-mail edits a draft in td-editor's document
view.** `c`, a reply or a forward retains the draft as before, the
`.eml` file under the state directory with its attachment sidecar, and
then opens it in the pane, editable, its paragraphs filled as they are
typed, in place of the `$EDITOR` child. While the draft is edited every
chord is the pane's, in td-editor's default profile: Ctrl-S writes the
pane's text over the retained file and marks the document saved at that
state; Ctrl-W pops a saved draft and asks about an unsaved one, where
`y` saves and pops, `n` pops keeping the file as it was last saved and
Escape returns to the draft; the bar's Save and Close labels are the
same requests, and while the question is up no chord or press reaches
the draft. A save is whole or not at all: a private sibling written and
renamed over the retained file, so a failed write leaves the draft as it
was and a symlink at the path is replaced, not followed; while the
composer holds a draft the file is its own. The window's close with an
unsaved draft puts the same question instead of closing (the widget
window now lets its handler keep the window on a close request,
`td-ui/DESIGN.md`), so nothing typed is lost to the close and a failed
save is seen; nothing here ever deletes a draft. A draft past the pane's
ceiling is retained and not opened, never shortened. Cut, copy and paste
are a kill ring in the process, a selection captured from any of the
pane's documents, a message's read-only view included, and pasted into
the draft. The system clipboard is the widget window's (`td-ui/DESIGN.md`,
increment 16): a copy or a cut is the kill ring's and then offered as
the seat's selection while the chord is still being delivered, so it is
made at the press it answers, and a held key's repeats, which have no
press, ask the clipboard nothing; a paste asks the clipboard for its
text when it offers any, which arrives whole as `Input::Paste` on a
later turn and goes into the draft it was asked for, over its selection,
only while that draft is still the one being edited (closed, under its
save question or replaced, it is dropped with a note), and is the kill
ring's otherwise; a refusal, and a paste the window reports failed or
cancelled, is the status row's note until the next key, a compositor
without a clipboard excepted, the kill ring being the whole of it then.
The
`mail` package ships no editor and its manifest names none (§W.5,
"Reworked"); td-mail's `[ui].editor` key is accepted and ignored, as
`scrolloff` is; and the editor-launch code, its shell-word classifier
and their tests are gone.

**Sending: the draft goes through the JMAP server, not SMTP.** The
message-mode draft was Emacs's to encode and `smtpmail`'s to submit;
without Emacs nothing sent it. td-mail now sends it itself, and the
transport is the one it has: Ctrl-Enter, or the bar's Send, saves the
draft and hands its path to the backend, which reads it back (the
headers to the separator, the text, each MML `<#part>` tag as a file),
matches its From to one of the account's identities (`Identity/get`),
uploads each attachment to the session's `uploadUrl`, and in one
request creates the message as a structured `Email/set` (headers as
fields, the text as a body value, the attachments as blob ids, so the
server assembles the MIME and td-mail carries no encoder) in the
Drafts mailbox and submits it with `EmailSubmission/set`, whose
`onSuccessUpdateEmail` drops `$draft` and moves the copy to Sent (RFC
8621 §7). Every request is a `POST` through the fetch service, so the
jail's `sockets=fetch` grant is the whole of it: no SMTP, no new port,
no second credential, and a server that does not list
`urn:ietf:params:jmap:submission` for the account refuses the send by
name. While the server is answering the draft is held read-only, so
the file sent is the file retired. Sent, the draft and its sidecar move
together to `sent` beside `drafts` under the state directory and the
view closes; refused, the server's copy is removed and the draft is
the pane's again with the reason, and offline the send is refused at
once rather than queued, since the person is waiting on it. A send
whose answer never came is not repeated blind: the next send of that
draft finds the attempt on the server by its Message-ID among the
submissions and the Drafts and Sent copies made since it, and answers
with it when it went (a submission on record, or a copy no longer a
draft where it was made), or removes the copy still a draft and sends
afresh.
The draft is read as the person wrote it, so what a writer puts into
one is bounded: everything a replied or forwarded message supplies
below the separator has each MML tag quoted `<#!` (as Emacs quotes
yanked text), so a message that names a file cannot have it attached
on the next send, and a decoded subject or name is kept to its one
header line. The CLI's `send_draft` is the same path. The
mock server in the crate's tests serves the session's capabilities,
`Identity/get`, the upload, the create and the submission, and the CLI
test drives a draft with an attachment through them and checks what
the server received and where the draft went.

**Attaching: a file chosen in td-ui's finder.** Ctrl-Shift-A, or the
bar's Attach, opens td-ui's shared finder (`td-ui/DESIGN.md`, "Shared
directory finder") over the draft's body, and td-mail lists each folder
itself, so what it offers is what the jail lets it read, its state
directory and the writable `Downloads` grant: no new grant and no portal call,
since the FileChooser portal grants nothing outside an existing grant
either (§E, row 3) and td-mail carries no D-Bus client. The chosen file
is copied into the draft's attachment sidecar by the backend, off the
window's thread, read as the send reads a part and bounded by what the
connected server takes, and its `<#part>` tag goes at the caret's line
in the body, else at the draft's end, so the send reads the copy and the
copy retires with the draft, whose tags are pointed at the sidecar's
place in `sent`, a copy whose tag was taken out removed as unsent.

**Drafts: listed from the state directory.** D on the mailbox list lists
the drafts retained under the state directory and those retired to
`sent` beside them, read by td-mail itself, so it asks no grant beyond
the state directory it already writes. A draft reopens in the pane to
edit, with its sidecar, and sends and attaches as a new one does; a sent
one shows read-only, as it was retired.

**The pane moved into td-ui.** The document pane td-news reads in and
td-mail reads and composes in is td-editor's editing core moved whole
into the toolkit (`td-ui/DESIGN.md`, "Editor core"), unchanged in
behavior, so neither depends on td-editor any more: each names td-ui
alone, its lock lists the crate and the toolkit, and its recipe stages
no editor tree. The td-pass notebook window embeds the same pane.

### W.9 Flathub applications, installed from td-software

**Status: decided by the repository user; landed.** No Flathub byte is
in the image: §B.3.1's pinned path is retired, and where this section and
an earlier one disagree about Firefox's runtime, this one describes the
code.

**Why.** An exact-commit pin assumes its URL is permanent, and Flathub's
is not: it prunes superseded commits within weeks. The Firefox 154 pin
(`86ba63a1…`) returned 404 two months after review, so every fresh
install's update failed at its warm step, and every later bump would rot
the same way, for fresh installs and for every older checkout. A pin
also left the fastest-moving program on the machine moving at the
system's cadence (§W.2). Pinning the bytes is therefore the wrong unit
for Flathub. td pins who may sign them instead.

**What is reviewed, and what is not.** The application's *declaration*
stays in git and ships in the image: the repository (`https://dl.flathub.org/repo`),
the exact app ref (`app/org.mozilla.firefox/x86_64/stable`), the one
runtime ref it accepts (`runtime/org.freedesktop.Platform/x86_64/25.08`),
the entry, td's permission policy, launcher presentation, environment
and the dynamic-library policy, which is keyed by application and
runtime branch, never by commit. The repository, the refs, the entry
and the runtime's td name are declared in `engine/src/flathub_app.rs`,
which td-app reads and the cutover's specs are compiled from: the
repository is one constant, `REPOSITORY`; `FLATHUB_RUNTIMES` declares
each runtime's ref and td name (`freedesktop-platform-25-08`,
`freedesktop-sdk-25-08`), which an application's manifest or a workspace
spec names and, with the application, keys its dynamic-library policy;
and `FLATHUB_SOURCES` declares each
application's app ref, entry and the one declared runtime it accepts.
Flathub's signing key is compiled into td-net
(§B.3.1). The payload bytes are *not* reviewed: whatever commit
the ref names when a machine asks is admitted only if all of these hold:

1. one of its detached signatures verifies under the compiled key, with
   the §B.3.1 verifier, over the exact commit bytes;
2. `xa.ref`, `ostree.ref-binding`, `ostree.collection-binding` and
   `ostree.collection-refs-binding` name exactly the requested ref in
   `org.flathub.Stable`, so a signed commit of another application or
   branch cannot be substituted;
3. its timestamp is not older than the newest commit the store admitting
   it (the runtime store for a runtime ref, the application's cache for
   an app ref) has admitted for that ref, and an equal timestamp admits
   only the same commit, so an old signed commit cannot be replayed as an
   update;
4. the application commit's `xa.metadata` `[Application]` `runtime=`
   names exactly the accepted runtime ref, and the runtime store's
   `current` for that ref passed 1–3;
5. both graphs pass §B.3.1's bounds and both trees the deploy-tree rules
   and the dynamic validator, the checks the image build ran on the
   pinned path: each graph and tree at its own store's check, and the
   validator over the application's tree and the runtime store's
   `current` at the application's.

A refused candidate leaves the current generation in place and is
reported. A new runtime branch (26.08) or a new Flathub subkey is a
reviewed change to the declaration or to `net/src/flathub.rs`; until it
lands, newer commits that need it are refused and the old generation
keeps running. Key revocation is not consulted, and a freeze attack
(serving an old but not older-than-admitted signed commit) is not
detected; the signature, not freshness, is the claim.

**Where the bytes live: the runtime store and the application account's
own home.** A runtime is stored once, in the runtime store
(WORKLOADS.md, "Runtimes"): `/var/lib/td/runtimes/<name>/`, one store
per declared runtime named by its td name
(`/var/lib/td/runtimes/freedesktop-platform-25-08/`), below the home of
the runtime account `td-runtimes`, UID 998, which only the desktop
declares. td-firstboot makes the store root `/var/lib/td/runtimes`,
owned by that account, mode 0755 (td-authd/DESIGN.md, "Application
runtime preparation"); td-app, running as that account, makes each
store, its root, `deploy/` and `generations/` mode 0755, set rather than
created so neither the umask nor an earlier run narrows them, its
`objects/`, `.work`, `lock` and state files private. Every account can
therefore read a runtime's trees, and only the runtime account can write
them: an application's account can no longer write its runtime. Firefox
runs as its own account, `tda65536`, whose home is
`/var/lib/td/applications/65536`. Its cache is
`/var/lib/td/applications/65536/.td/flathub/`, owned by that account,
mode 0700, beside the jail's `.td/app` state, and holds the
application's tree alone. Neither is mounted into a jail: td-jail binds
only the application generation's `files/` at `/app` and the runtime
generation's at `/usr`, read-only. The application cache needs no
access to any human home. The cost that remains is that the
application's own tree is writable by the account the application runs
as; outside the jail only td's own launch and update processes run as
that account, and §B.1's "not writable by the uid that runs it" holds
for the runtime but not for the application's payload. Each has the same
layout:

```text
.td/flathub/ or /var/lib/td/runtimes/<name>/
  lock                        one writer at a time
  objects/<commit>/           §B.3.1 object graph caches, one per commit
  deploy/<commit>/files/      materialized trees: the application's, or the runtime's
  generations/<n>/selection   what the generation selects
  current -> generations/<n>  what td-app ready offers
  previous -> generations/<m> the generation before it
  admitted                    newest admitted timestamp per ref (rule 3)
  checked                     time of the last completed check
  refused                     the last check that did not complete, and why
  .work/                      the ref, commit and commitmeta being checked
  .work/progress              what the writer holding `lock` is doing
```

An application's `selection` is `format=1`, `name=` the declaration,
`checks=` a SHA-256 over rule 5's inputs that no commit carries (the
entry and the dynamic-library policy), then `app=REF<TAB>COMMIT<TAB>TIME`
and `runtime=` in the same row form: the runtime store's `current` it was
validated against, whose tree is the store's. A runtime's is
`format=1`, `name=` the runtime's td name and its `runtime=` row. A
pointer names exactly `generations/<n>` with no leading zero. All three
are parsed by `engine/src/flathub_app.rs`, which uses no other module so
that td-jail can include it, and which compiles the runtime account's
name, UID and store root.

A generation is published by writing it completely, then replacing
`current` with one `rename(2)`; the old `current` becomes `previous`.
Only `current`, `previous` and generations a running launch or an
application's validation holds (see "What a launch holds") are retained:
after every check that passed rules 1–4 (1–3 for a runtime), other
generations, and deploys and object graphs none of them keeps, are
removed, except the commit that check tried, and so is anything else in
the store root. An application's generation keeps only its own commit:
a runtime deploy and object graph an application cache holds from
before the runtime store, when both trees lived there, go at that
cache's next update or removal, or the next revalidation that publishes. A refused candidate
therefore keeps its deploy for the next attempt, and only the latest
refused one survives. A deploy or object graph is renamed aside before it is
deleted, so an interrupted removal never leaves a `files/` that reads
as complete. A deploy of `current` found missing is restored in place,
with no new generation. A crash between replacing `previous` and
`current` leaves both naming the old generation; that costs only the
older rollback.
The deploy trees follow §B.3.1's materialization rules, owned by the
store's account rather than root, directories 0755 and files 0755/0644
from the executable bit.

**Who fetches: `td-app`, a td-net applet.** `td-app runtime update
RUNTIME --force` runs as the runtime account and only as it, with
`HOME` exactly the store root `/var/lib/td/runtimes` and owned by it;
it resolves the runtime's ref through `refs/heads/<ref>` (a mutable
hint, never authority), applies 1–3, acquires and materializes the
commit, and publishes it in that runtime's store. `td-app update NAME
--force` runs as the application's account, never root or the runtime
account, with a `HOME` that account owns; it resolves the app ref the
same way, applies 1–3 and rule 4 against the declared runtime ref, then
takes a shared `flock` on the selection of the runtime store's
`current`, which must be the runtime account's, writable by no one
else, name the declared runtime and have a complete deploy whose
`files/` is the runtime account's and writable by no one else, and
holds it while it validates the application against that tree under
rule 5. The selection's `runtime=` row is that `current`'s. With no
runtime installed the update refuses: root's install runs the runtime's
check first (td-authd/DESIGN.md, "Application cache operation"). Every
update asks: the form without `--force`, which skipped a check made in
the last 24 hours, went with the check beside a launch
(td-software/DESIGN.md §6.4), so `td-app update NAME` alone is refused
as a usage error. `checked` is written only by a check that completed:
a fetch failure or a refused candidate leaves it, so td-software shows
when the application was last checked successfully. Before any tree
is fetched it reads the ref, the commit and its commitmeta and applies
1–4. Rule 3's floor is the newest row for the ref in the store's
`admitted`, `current` or `previous`, so a lost or stale `admitted` never
admits a commit older than one already selected; each store's
`admitted` keeps rows for its own ref alone. A runtime store a machine
first fills at this landing starts with no floor of its own, as a fresh
account's does: the runtime rows an older application cache admitted
are the application account's, which the runtime account cannot read.
It then acquires and materializes the new commit (an existing
`deploy/<commit>/files` is complete, since it appears by one rename; a
deploy without one is cleared first), validates an application under
rule 5, writes `admitted`, and only then publishes. An unchanged check
rewrites `admitted` too. An application whose commit is unchanged but
whose runtime's `current` moved is validated again and published as a
new generation: applications always follow their runtime's `current`.
The materializer and the dynamic validator move from the builder into
td-engine, where td-app runs the implementation the image build ran; td-net
stays free of `unsafe`, so publication uses the account-private lock and
an absence check and plain `rename(2)` under that lock instead of a
no-replace rename.

**What td-app answers and removes (td-software/DESIGN.md §6, increment
1).** Four more verbs run as the account, each refusing root, the
runtime account and a foreign `HOME` as `update` does:

- `td-app status NAME` prints one canonical record, parsed and rendered
  by `flathub_app::Status` (at most 4 KiB): `format=1`, `name=`,
  `kind=flathub`, then `current=` and `previous=` (`none`, or the
  generation and `serves` or `stale`, by `ready`'s test, each followed by
  its `.app=` and `.runtime=` rows: ref, commit, timestamp, and the
  deploy's regular-file bytes or `-` when it is incomplete, the
  runtime's measured in the runtime store), `checked=`
  (`never` or the time), `refused=` (`none`, or the time and a printable
  reason of at most 512 bytes) and `progress=`. Like `ready` it takes no
  lock and writes nothing: `progress=` is `none` unless a shared
  try-lock of `lock`, released at once, finds a writer holding it, and
  then the stage, the ref it works on (`app`, `runtime` or `-`), the
  graph's objects done, known so far and bounded, and its bytes done and
  bounded, as the writer last wrote them to `.work/progress` (`busy` and
  zeros before it has). A record a killed check left is never read as
  running, and the next writer unlinks it once it holds the lock. The
  record is written by rename and not synced, since nothing reads it
  after a crash. A check refreshes it twice a second while it runs and
  at each stage: `resolve`, `fetch`, `materialize`, `validate`,
  `publish`, `collect`, and `revalidate`, `remove` or `delete-data` for
  the verbs below. A pointer that a concurrent check moves between its
  link and its selection is read again, and a deploy collected during
  the size walk reports `-`. A check that fails once it holds the lock
  writes `refused`; one that completes clears it. td-app answers only for
  a Flathub name; root synthesizes an image application's record, the
  three lines through `kind=image` (td-authd/DESIGN.md).
- `td-app remove NAME` clears `previous`, then `current`, and collects
  every generation, deploy and object graph no launch holds; a held
  generation outlives its launch until the store's next write (an
  update, revalidation or removal) collects it. It keeps
  `admitted`, so a reinstall cannot admit a commit older than one already
  admitted, and `checked`, clears `refused`, and keeps the jail state.
  An emptied `generations/` numbers again from 1. With no `current` the
  next launch refuses: the application is not installed until the owner
  installs it again in td-software.
- `td-app delete-data NAME` deletes the jail state,
  `~/.td/app/NAME`, and refuses unless `current` and `previous` are gone
  and, after a collection under the lock, no generation is left: every
  running launch holds its generation's selection (below), so a
  generation that survives is a running instance. A launch that starts
  meanwhile finds no `current` and refuses, so no instance starts on the
  state as the deletion leaves it. The
  state is renamed aside (`.removing-NAME`, finished by the next
  deletion) and then removed without following a link; it refuses,
  before the state is renamed or a mode changes, when a directory it
  can read below is another filesystem's, and checks a sealed one again
  once it is aside. With neither a cache nor state it answers that nothing
  was deleted and creates neither.
- `td-app revalidate NAME` reruns rule 5 over `current`'s application
  deploy, fetching nothing, when what it was validated against changed:
  what no commit carries (`checks=` after a system update) or the
  runtime store's `current`, which it holds as `update` does while it
  validates. It publishes the same application row under the new digest
  and that `current`'s `runtime=` row. The stale copy is no rollback:
  `previous` stays what it was, and the stale generation is collected.
  It answers as `ready` does; when the refs changed, the application's
  deploy is missing, no runtime is installed or the validator refuses,
  it answers `absent` and records the reason in `refused`. It leaves
  `checked`, since it asked no one. td-jail runs it at a launch that
  finds `current` no longer serving (below). It never waits behind a
  writer that fetches or removes: while one holds the lock it answers
  `busy` and changes nothing. It waits up to two minutes behind another
  launch's revalidation, which fetches nothing, and two seconds behind a
  writer that has not yet recorded its stage.

`ready`'s test, and so `serves`, requires the generation's `runtime=`
row to be the runtime store's `current` while that is the declared
runtime with a complete deploy: an application never runs on a runtime
it was not validated against, and follows the runtime's `current`
rather than pin an older one.

Three verbs run as the runtime account, each refusing any other UID and
any `HOME` but its own store root: `td-app runtime update RUNTIME
--force` above; `td-app runtime status RUNTIME`, the same record as
`status` parsed by `flathub_app::RuntimeStatus` with `kind=runtime`, the
runtime's td name and only `.runtime=` rows, `serves` meaning the
generation names the declared ref with a complete deploy; and `td-app
runtime remove RUNTIME`, `remove` for the store, which keeps a
generation a launch or an application's validation holds. A runtime has
no `delete-data`, `ready` or `revalidate`.

td-authd's `application-cache` operation is the root path to `update
--force`, `remove`, `delete-data` and `status`, selecting the account
itself from the workload account ledger, where an install first
allocates it and a removal keeps it; an application with no row there
was never installed, so its status is an empty cache's and its other
verbs refuse. Its install and update run the runtime's `runtime update`
first, as the runtime account; removing an application keeps its runtime.
An explicit runtime removal refuses while an installed application needs
it (td-authd/DESIGN.md,
"Application cache operation"). Its `runtime-cache` operation is the
root path to the runtime verbs alone ("Runtime cache operation"). td-software's
requests reach it from the compositor's control socket as private request
`24`, which root runs as a process of its own, one operation per
application at a time (td-authd/DESIGN.md, "Application requests"). That
is the only way an application is installed or updated: nothing runs
`td-app update` beside a launch, at boot or on a timer, and the oracles'
install below takes the same operation.

**When it fetches: only when the owner asks.** The repository user
decided that td-software is the only install path (td-software/DESIGN.md
§7): nothing is installed or fetched by default, at installation or at
boot, and an application updates only when the owner presses Check now
in td-software, with no background timer. A launch fetches nothing.
td-jail, launching an application whose spec names Flathub refs, first
runs `/bin/td-app ready NAME` as the account, with only `HOME` in its
environment. That takes no lock and answers with the generation
`current` names while it still serves the declaration (the `serves`
test above, `checks` included), or `absent`. On `absent` with no
`current` link in the cache, td-jail refuses: `NAME is not installed;
install it in td-software`. On `absent` with one, the declaration or
policy changed under a system update, the runtime's `current` moved, or
a deploy is damaged: td-jail runs `/bin/td-app revalidate NAME` the same
way, which fetches nothing, and launches the generation it answers; if
it answers `absent` too, td-jail refuses: `NAME did not revalidate
offline against this system and its runtime; update it in td-software`,
whose check fetches and admits again, its runtime first. If it answers
`busy`, td-jail refuses: `an update of NAME is running; launch it when
it finishes`. A launch during an update therefore never waits for it:
it runs the generation `ready` answers while that still serves, and
refuses only in the stretch where the update has moved the runtime
store's `current` and not yet published the application on it. A
machine whose account had `current` before the runtime store has no
runtime installed there, so its first launch after that landing refuses
so until the owner updates the application, which installs the runtime
and collects the runtime the account's cache held; one that never
installed it shows it as not installed. Host mode refuses such a spec.

**What a launch holds.** td-jail takes a shared `flock` on the
application generation's `selection` and on the runtime store's
`current` selection, and keeps both descriptors in stage 1 for the
life of the application; td-app collects only a generation whose
selection it can lock exclusively, and unlinks it under that lock; a
selection it cannot open or read, other than one absent, a link or not
a regular file, ends the collection. An application's update or
revalidation holds the runtime's `current` the same way while it
validates. So a running application's trees outlive any number of newer
generations of either, and a td-jail that locks a generation just
collected finds it unlinked and asks again (three times at most). A
workspace launch that names a runtime (§C, "The `workspace` kind") holds
that runtime store's `current` the same way, with the same checks on the
store, selection and tree, and keeps it in stage 1 until the instance
ends; it asks td-app nothing, and with no `current` it is refused and
names td-software as the place to install the runtime. td-software offers
every declared runtime, including `freedesktop-sdk-25-08`
(`runtime/org.freedesktop.Sdk/x86_64/25.08`), through root's `runtime-cache`
operation. Runtimes remain after application removal until explicitly
removed. A running workspace keeps its held generation after that removal;
its next launch requires a reinstall. The
held runtime generation must be the one the application generation's
`runtime=` row names; when the runtime moved between td-app's answer and
the hold, td-jail asks again, and that `ready` answers `absent`, so the
revalidation follows the new `current`. The application tree it binds
must be a direct directory `deploy/<commit>/files` of the cache under
the account's canonical home, owned by the account and writable by no
one else; the runtime tree a direct directory `deploy/<commit>/files`
of the runtime store `/var/lib/td/runtimes/<name>`, canonical, whose
selection and tree are owned by the runtime account and writable by no
one else. Their contents are not validated again at launch. Rule 5 ran
at admission, outside a jail only td-app and td-jail run as the
application's account, and only td-app runs as the runtime account,
none of them writing a deploy it has selected. No jail sees the
application cache: `~/.td` may not be granted (the permission policy
refuses it), and td-jail reserves it at launch as it reserves the
state. A jail could not write the runtime store if it saw it: it is the
runtime account's.

**How a launch is requested.** Over the compositor's existing private
channel to root td-authd (td-authd/DESIGN.md, "Fixed program launch
prerequisite"), which already pins the compositor's credentials and
process. `0d NAME` asks root to run `td-svc start NAME`, for an
application its registry holds, whose unit the image names after it.
Root keeps at most one start of each unit in flight and 16 in all, and
answers at once (`84`). On a live boot it is refused, since that session
runs only the installer. The launcher sends `0d` when an installed
application's card entry finds no window; the card lists only what
root's installed set says is installed (td-compositor/DESIGN.md, the
launcher), and the control socket's `launch` refuses one root says is
not. `0e`, which started the retired `firefox-update` unit from an
update row beside the card, is retired: refused like any unknown
request and never reassigned. A third, `0f NAME`, has root read that
unit's td-svc state, so the bar shows the launch from the card's press
until a window maps or the unit fails (td-compositor/DESIGN.md, the
strip's LAUNCH cell); it is td-svc's state, and a launch that td-jail
refuses reads as the unit failing. Starting the application's unit
grants the human nothing it could not do by asking for a terminal, so it
is not an elevation (principle 7). A polled root worker reading a
FIFO, considered first, would have needed a second authenticated path;
the compositor runs as its own uid, not the human's, so the request is
the compositor's either way.

**Nothing starts, installs or fetches at boot.** A link from mail or
news (§E row 4) therefore opens only once the human has opened
Firefox; letting the portal ask for the start would need an authority
path of its own and is later work. The deployment init creates
`/run/td-applications-on-demand` on every boot that does not carry the
autotest token, and on every live one. Firefox's unit names it in
`unless-exists=`, so an ordinary boot skips Firefox and only a launch
request starts it, and an oracle boot starts it. A physical Super+Shift+Q
on a registered application asks the supervisor to stop the instance that
owns the focused Wayland connection. An explicit stop suppresses restart. Its `restart=on-failure`
retries a launch that failed, as one racing the session bus does, while a
window the human closed stays closed; a launch td-jail refuses as not
installed fails the same way each time, and td-svc's backoff holds it.
Under the token the oracle's applications are installed before they
start, so their readiness deadlines measure a launch rather than a
download: `firefox-fetch` runs root's `td-authd application-cache 1000
firefox install`, the operation td-software's Install reaches, bounded
at 900 seconds, names the same path, and orders Firefox after it. Then
`software-evidence`, under the same token and path and bounded at 120
seconds, drives td-software's request path as the human: `td-ctl install
firefox` on the control socket, which the compositor forwards as `24`,
then `td-ctl status firefox` until root reports that install's success
and a later record naming `current`; then root's `td-authd runtime-cache
freedesktop-platform-25-08 status` must name the runtime store's
`current`, and Firefox's cache's `deploy/` must hold exactly one commit,
its application's. Only then does it print
`TD-SOFTWARE-INSTALL-OK`, which every system boot oracle requires; it
drives the control-socket verbs td-software sends rather than
td-software's window. Anywhere else nothing installs until the owner
asks. `grant-request` follows it, before Firefox and under the same
token and path, bounded at 60 seconds: as the human it makes
`~/Pictures`, asks `td-ctl grant application firefox ro Pictures`
until root answers `added` or `unchanged`, and needs `td-ctl grants
application firefox` to list it. Once Firefox is ready,
`grant-evidence`, bounded at 30 seconds, requires Firefox's account's
manifest to list that directory read-only and the view it names to be
mounted read-only and idmapped, then revokes it as the human and needs
a listing without it that keeps the seeded `Downloads` before it prints
`TD-GRANT-REQUEST-OK`, which every system boot oracle requires
(td-authd/DESIGN.md, "Grant requests"). It proves root's publication,
not td-jail's bind: nothing looks inside Firefox's jail for
`/home/td/Pictures`, so a jail that left the listed view out would pass.
td-jail's admission of manifest views is covered by its own tests and,
for `Downloads`, by the Firefox download oracle's file landing there.

**The image no longer carries the payload.** The Firefox recipe is a
declaration alone: no source, no payload, no steps, and the version
`stable`, the branch it follows. Its package in `/td/store` keeps
`manifest`, `spec` and `exports/launcher.tsv`, and the spec names the
declared refs: `source=` the app ref, between `name=` and `runtime=`, and
`runtime=` the runtime ref rather than a store path. It is foreign
without a foreign pin (`Recipe::flathub_runtime`, the builder's rule),
since it runs bytes it does not carry. td-jail resolves such a spec from
the account's held generation and the runtime store's held `current`
instead of `/td/store`. The OSTree pins,
the Freedesktop 25.08 recipe, the graph cache's warm in `./update`,
`td-feed warm ostree`, `td-feed export/consume graphs` and `td-builder
ostree-materialize` were deleted in the same landing, and roughly 1 GB
left every image and §B.1's ×3 capacity accounting.

**Removed: Claude Code.** Claude Code was this section's second
declaration, following Anthropic's signed native release stream as
`tda65539`, UID 65539. It has left td by the repository user's decision,
with that release stream (the third class of foreign output AGENTS.md
named), its recipe, verifier and key, its shell launch and its oracle.
A machine enrolled while it shipped keeps what a deployment cannot reach, by
design: td-firstboot's ledger, `/var/lib/td/principals.tsv`, retains the
`claude` assignment, since a retired UID is never reassigned, and seeds
it into the workload account ledger; the boot verifies only the accounts
a deployment still names, so it admits that row with no `tda65539`
account anywhere, while still refusing any passwd or group entry that
claims the reserved UID or name. Its home,
`/var/lib/td/applications/65539`, with the release binaries and runtime
its cache held, stays as inert data: firstboot prepares only the
applications the deployment names, and no unit, launcher, grant or jail
opens it. Root may delete that directory; the ledger row stays.

**A spec's trees come from one source.** Either both come from
`/td/store`, the application tree from its package (`files/`) and the
runtime from a store path, or both come from Flathub, when `runtime=`
names the declaration's Flathub runtime ref and `source=` its app ref:
the application tree from the account's held generation and the
runtime's from the runtime store's held `current`, the one that
generation was validated against. Firefox takes both from Flathub; mail
and news take both from `/td/store`. `flathub_app::spec_source` is the one rule
the spec compiler and td-jail both apply: a `/td/store` runtime carries no
`source=`; any other `runtime=` is the declaration's runtime ref beside
`source=` the declaration's app ref, and the loader policy is the one the
declaration names. A runtime ref without an app ref is refused: no
spec runs a `/td/store` application tree on a fetched runtime.

**The QEMU oracles keep Firefox.** Most proofs of the jail, portals,
audio, input, seccomp and network run through the autostarted Firefox
(§H). Under the autotest token Firefox still starts at boot, and the
install before it uses a host feed as transport, named to the guest by a
`td.feed=` token beside the autotest one (an oracle runs no VM bridge
to name it): the integration
tier's warm, `td-recipe-eval warm system-x86-64 --flathub`, runs
`td-feed export flathub`, which resolves every
declared ref against Flathub under rules 1–2, fetches its graph, and
publishes the graph, its detached metadata and last the ref into the
feed, and the guest re-verifies everything, signature included, under
all five rules before admitting it. td-app asks a provisioned feed first
for each ref and asks Flathub when the feed lacks it; a ref the feed
serves takes its commit, metadata and graph from the feed alone, and a
feed answer that fails a rule is a refusal, not a reason to ask Flathub.
The feed is trusted for freshness and availability, never integrity:
whoever runs it can hold a store at any Flathub-signed commit at or
above its floor, which on a fresh store is any such commit, so a feed
belongs to the host that runs the guest. The installed-system oracle snapshots the declared refs into a private
td-vmm feed guest. Its client reaches only that peer over a socketpair.
Each QEMU oracle boot whose line carries the autotest token, live ones
aside, gets a private `td-feed
serve` of that feed for its lifetime, QEMU's user-mode NIC with no
inbound forward, and `td.feed=http://10.0.2.2:PORT`; the boot's host
ceiling and the greeter's horizon each grow by the 900-second fetch, and
the fixture volumes by 4 GiB of cache. `./update`'s warm does not
export, so a system update needs no Flathub. The cost is that oracles
need the network at warm time, QEMU user-mode guests have public reach,
and the Firefox version they test floats with Flathub, which the oracle
memo does not see.

**What this reverses in §B.6.** A bounded OSTree client (exact refs,
commits, detached metadata and `files/` objects, no summary browsing,
no repository modes) and OpenPGP verification now run on the target, in
td-net's `td-app`, because a machine now makes the admission decision a
reviewer used to make. Following a mutable ref is no longer refused for
these applications; it is a hint whose answer must pass 1–5.

**Increments.** (1) The Flathub signature verifier on the pinned path
(§B.3.1, landed first). (2) This design and its AGENTS.md amendment.
(3) Move the materializer and the dynamic validator into td-engine,
unchanged (landed third). (4) `td-app update`: cache, admission,
generations, daily and forced checks, as a command nothing launches yet
(landed fourth). (5) The
spec's Flathub form, `td-app ready`, td-jail resolving a spec's trees from
the store or a held generation, collection sparing held generations,
and `/bin/td-app` in the image, with no shipped spec yet in that form
(landed fifth). td-app reaches Flathub from outside any jail as the
account, as the mail and news fetchers already reach their servers;
td has no per-uid egress filter to widen. (6) Launch requests and the
compositor launcher (landed sixth). (7) The builder and the profiler
index accept the Flathub form: an application in the declaration table
whose recipe stages no runtime payload compiles its spec against the
declared runtime ref, is foreign without a payload, and carries no
build-time validator, since td-app validates it at admission; the
tables step pairs it with that ref, and the profiler's root policy names
the ref and adds no image root (landed seventh). (8) td-app's feed
transport and the host export that replaces the graph transfer (landed
eighth). (9) A guest's endpoint from its kernel command line: on an
autotest boot the deployment init writes a `td.feed=` token to
`/run/td-feed`, which td-app reads when no VM bridge gave one (landed
ninth); the oracles' own wiring lands with the cutover, which is the
first thing that needs it. (10) Cutover: the declaration-only Firefox
package, autostart and fetch only under the autotest token, the
oracles' feed, and deletion of the pins, payloads
and graph transfer (landed tenth). (11) td-software's cutover
(td-software/DESIGN.md §6.4): a launch fetches nothing and revalidates
offline; the daily check beside a launch, td-app's throttle and unforced
form, the launcher's update row, `0e` and `firefox-update` are gone; the
oracles install through `application-cache` and drive td-software's
request path. (12) The runtime store (WORKLOADS.md, "Landing order",
step 3): the `td-runtimes` account, its store and delegation from
td-firstboot, td-app's runtime verbs, applications following the
store's `current`, td-jail's second lease, root's `runtime-cache`
operation and `application-cache`'s runtime half, and Firefox's runtime
moved out of its account's cache, which keeps the application's tree
alone.

## X. Host mode — development only

The separately specified td-pass standalone product is an explicit exception
to this section's development-only scope. `td-secret/PORTABLE.md` owns its
host authentication and storage contract; this does not promote td-jail's
host fixture to a supported general application platform or extend td-authd
authority to a foreign desktop.

**The application layer runs on an ordinary Linux host, and that mode is
a development tool rather than a product.** It exists so this work can be
built and tested without booting td. It is not a flatpak competitor, is
not supported for anyone else's machine, and no feature owes it a story.

> **The two-configuration rule.** td is the product. Host mode is a test
> fixture that happens to be useful. A feature works on td; it works on a
> host if that is free or nearly so; and where it does not, host mode
> **degrades with a named diagnostic and the feature is not held back**.
> Where the two would diverge in *behaviour* rather than in availability,
> host mode is the one that gives way.

### X.1 What it is

`td-builder` builds an application with the ordinary recipe machinery and
materializes it into a prefix on the host — the same content-addressed
output, written somewhere a host can reach. `td-jail` then launches from
that prefix exactly as it launches from the store.

**The extraction is `td-builder`'s, never `td-jail`'s.** The control
plane already has `read_nar`; putting an archive parser and a filesystem
writer inside the crate that carries surface #9 would be precisely the
bookkeeping §A.0 keeps out of it.

**The two configurations differ in where a package sits**, which the rule
above says must not happen casually. It is a divergence in *availability*
— a host has no image, and no feature is bent to pretend otherwise. The
package root joins the state root (§B.4) as configuration and feeds the
same manifest/spec resolver and mount transition, so `td-jail` binds
`<pkgroot>/<name>/files` at `/app` and neither the jail nor the application
can tell which physical package root supplied it. Explicit host-mode
branches are confined to availability boundaries the product owns but a
foreign host does not: caller identity mapping, session-socket discovery,
aggregate cgroup enforcement and their diagnostics. A second application
layout or a weakened confinement transition would be behavioural
divergence and is still refused.

The landed invocation is:

```text
td-jail --host HOST-CONFIG APPLICATION [ARG...]
```

`--host` is recognized only in that position under the exact `td-jail`
argv[0] and is never inferred. It is refused whenever the compiled product
configuration is installed, so the development interface is absent from a
booted td image even though the same static artifact is exercised by the
host recipe test. The host configuration is an exact, ordered keyfile:

```text
format=2
package-root=/absolute/materialized/packages
state-root=/absolute/caller/home/.td/app
registry=/absolute/td-applications.tsv
launcher-table=/absolute/td-launcher.tsv
ca-bundle=/absolute/materialized/ca-bundle.crt
resolv-conf=/absolute/materialized/resolv.conf
cgroup-root=none
```

The builder or test harness creates that tree; `td-jail` never extracts
it. Registry entries retain their logical `/td/store/<object>` identity,
while host resolution takes that object's basename directly beneath
`package-root` and refuses symlinks or canonical escapes. The state home,
the `0700` `XDG_RUNTIME_DIR`, the selected `$WAYLAND_DISPLAY` socket, and
the local td-busd socket at `$XDG_RUNTIME_DIR/bus` must be direct paths
owned by the invoking uid. Inside the jail that caller is mapped to the
product identity uid/gid 1000, so `/app`, `/usr`, `/home/td`, and
`/run/user/1000` do not change between configurations.

The two extra host paths stand in for image-owned availability, not policy.
The CA bundle is a mandatory direct, bounded regular file and the resolver
file is an optional direct, bounded regular file used only by a
`shared=network` launch. The host acceptance recipe points the former at the
same pinned `ca-certificates` output the image uses and materializes the latter
as fixture data; an application launch never borrows the host's ambient
`/etc`, and the `workspace` kind's allowlisted borrowing is §X.8's.

### X.2 What is missing on a host, and what answers it

None of td's session components exist on a foreign host, and the answer
in every case is flatpak's: **bind the host's authority into the jail.**

| td component | on a host |
|---|---|
| `td-compositor` | absent. Bind the host's `$WAYLAND_DISPLAY` socket. §F's protocol gap is irrelevant here — but see the grant below |
| `td-audio` | absent. Bind the host's read-only **PulseAudio-protocol runtime** — `pipewire-pulse`'s where the host runs PipeWire — behind §K.2's fixed `native` alias. Not `pipewire-0`: §K.1 keeps those apart and they are different protocols |
| `td-portal` | not integrated. The landed Settings binary needs only td-busd and an immutable settings file, but the host harness does not supervise it. Future dialog portals need td's private compositor socket; alternatively td-busd would have to **forward** to the host session bus where `xdg-desktop-portal` answers |
| `td-seatd` | absent and unneeded; the host owns its own devices |
| `td-authd` | absent, and nothing replaces it. There is no elevated operation here, so host mode has no privileged path at all — and it must not grow one by reaching for the host's `sudo`, which would be a password prompt from td's own code (principle 7) and a shell (directive 3) |

Rung 12a supplies the local td-busd endpoint used by registration and jailed
applications. The live broker resolves a mapped downstream EXTERNAL claim
through the kernel UID map as specified in §D, while retaining the outside
credential for policy. The upstream host-bus proxy described below remains
unimplemented; applications can use the local broker's implemented services,
not arbitrary services on the host bus.

**Forwarding is the largest piece of work in this section, not the
smallest.** §D makes `td-busd` a *bus daemon* — it owns the socket,
assigns unique names on `Hello`, runs the `RequestName` owner queue, and
rejects a client-supplied `SENDER` so it can insert the authenticated
one. A bus daemon has no upstream. Forwarding makes it a proxy as well: a
second `EXTERNAL` authentication as somebody else's client, two disjoint
unique-name spaces to translate, serial and `REPLY_SERIAL` remapping,
`SENDER` rewriting inbound, `NEGOTIATE_UNIX_FD` mirrored, and no honest
answer for `GetConnectionUnixUser` about a host peer. That is
`xdg-dbus-proxy`, the process §D absorbs by not being one.

Four consequences, none an argument for building that proxy — they are
why host mode is not a confinement claim:

- **Attribution is lost.** `xdg-desktop-portal` identifies a caller from
  `SO_PEERCRED` and that pid's `/proc/<pid>/root/.flatpak-info`. A broker
  multiplexing every application onto one upstream connection presents
  one peer. It does not reject the calls — finding no sandbox metadata it
  treats them as an **unsandboxed host application** and applies no
  per-app permission at all, which is the permissive direction and the
  reason it is written down. **`td-busd`'s own filter is the entire
  policy in host mode.**
- **§D's default policy is safe only because `td-portal` is small.** That
  policy permits any member of `org.freedesktop.portal.*`, which bounds
  nothing once a real `xdg-desktop-portal` is behind it: `ScreenCast`,
  `RemoteDesktop`, `Camera`, `Secret` — every one marked *not exported*
  by §E, and one of them leaned on by name in §L.1's threat table. **Host
  mode must replace the namespace rule with an explicit member list.**
- **`Request`/`Session` object paths and their signals must route back.**
  The portal API's asynchrony is its whole shape: a call returns a handle
  and the answer arrives later as a signal on that path. A broker that
  forwards calls without tracking handles gives every application a
  dialog that never answers. Worse than a lost reply: a `Request` path is
  built as `…/request/<SENDER>/<TOKEN>`, and multiplexing every
  application onto ONE upstream connection makes `<SENDER>` the same for
  all of them — so two applications that pick the same token (a
  caller-chosen string, and "0" is a popular one) collide on a single
  object path, and one receives the other's answer. Serial and `SENDER`
  rewriting does not reach it, because the collision is in a path
  embedded in a body rather than in a header field. The fix is one
  upstream connection per downstream client, which is also what makes
  the attribution bullet above less bad — and it is a further argument
  that this proxy is the section's largest piece of work.
- **The host's audio and Wayland daemons see the app DIRECTLY, and
  `/.flatpak-info` tells them a story they cannot check.** Unlike the
  bus, those sockets are bound straight into the jail, so the peer the
  host sees is the application itself — and mount step 13 has written a
  file that identifies it as a Flatpak with an id the host has never
  heard of. PipeWire's access module reads exactly that file, classifies
  the client as sandboxed, and looks for a permission the host's store
  does not have. So audio can fail on a host for a reason that has
  nothing to do with audio, and the diagnostic will be about
  permissions. Host mode therefore owes a switch: either omit that file
  when the host would act on it, or accept that host-mode audio needs
  the host's own permission entry. Named here rather than solved because
  it is a development-mode question and §X's whole point is that these
  are allowed to be answered cheaply.
- **A FileChooser returns document-portal paths** under
  `/run/user/<uid>/doc/`, a FUSE mount that must be bound into the jail
  or the chooser succeeds and the application cannot open what was
  picked.

**Application-supplied bus policy is refused outright in host mode.** §D
admits `[Session Bus Policy]` entries from the permission file, which on
td widens onto a bus with almost nothing on it; on a host the same
entries reach `org.freedesktop.systemd1`, `org.freedesktop.Flatpak` and
`org.freedesktop.secrets`. That is divergence in **what a grant means**,
which the two-configuration rule does not cover, so the policy is td's
alone here.

### X.3 What host mode buys

It **decouples §A–§C from §E–§F**: packages, identity, the permission
model and `td-jail` can be built and exercised against a host session
while the portal and Wayland-gap work is still in flight. Under §I first
foreign pixels wait on rungs 16–22; under host mode a window is reachable
at **rung 12a** — not rung 8, since rung 8 is a jail skeleton and §X.4's
probe-and-refuse rule means nothing runs before the filter exists at 11.

**§D is not on the near side of that line.** Anything portal-mediated
still needs the broker, and the forwarding backend lands in `td-busd/**`
— agent B's exclusive file, and the crate §V.3 names as contended. Host
mode buys A and D their parallelism by adding work to the bottleneck.

### X.4 Limits

- **Seeds only, and the reason is the mount table rather than the
  extraction.** Unpacking a tree elsewhere does not relocate it:
  `PT_INTERP`, `RPATH` and shebangs are still absolute afterwards. What
  makes a seed work is that the jail **presents it at fixed paths** —
  `/usr` for the runtime, `/app` for the application — and a seed is
  already built for exactly those, because they are flatpak's. A
  source-built td package is prefixed into `/td/store`, which the mount
  table deliberately does not contain (§H asserts its absence inside a
  jail), so consuming one needs a jail-layout decision nobody has made —
  **on td as much as on a host**. The fix, when it is wanted, is a
  *constructed* `/td/store` inside the jail holding exactly that
  package's own closure, which keeps §B.3's structural-equivalence
  invariant intact.
- **Host kernels vary and are probed, never assumed.** User namespaces
  have been restricted or disabled on some distributions, and the seccomp
  numbers are per-architecture. `td-jail` probes and **refuses with a
  named diagnostic**; it never silently runs an application less confined
  than asked. That is §C's fail-closed discipline applied to a kernel td
  did not build.
- **A host socket is a bigger grant than the same socket on td, and the
  launcher must say so.** `sockets=wayland` is the specific place
  flatpak's confinement is weakest: it hands over every global that
  compositor advertises — `wlr-screencopy`, `zwlr_data_control`,
  `zwp_virtual_keyboard_v1`, `zwlr_export_dmabuf`, layer-shell — several
  of which td withholds deliberately (§M), and nothing short of proxying
  Wayland filters them. `sockets=pulseaudio` is coarse the same way: the
  protocol carries recording as well as playback, and its monitor sources
  are capture of the desktop's own audio. `sockets=fetch` mediates the
  transport, not the destinations (§W.8). So the rule is operational:
  **`td-jail` enumerates, per launch, the restrictions it could not
  enforce on this host, and prints them.** Host mode may degrade; it may
  not degrade silently.
- **§Z still binds, and the line is not "no NAR ever leaves a machine".**
  Moving a file you built to a machine you own is distribution, not
  infrastructure — §W.2 already does exactly that with deployment
  bundles. A cache is an index, a URL and something serving them, and
  what principle 5 forbids is td requiring its maintainer to run one.
- **No claim of confinement parity.** A host's LSM, cgroup layout and
  `/dev` are not td's. Host mode is where the code is exercised, not
  where the security claim is proved; §H's proof runs on td.

### X.5 An interface, a rung and a test — or it becomes permanent

§I warns that a thing with no rung, no interface and no acceptance test
is how a required thing quietly becomes a permanent one. So host mode
gets all three:

- **`--host`, explicit and never inferred.** Not auto-detection, which is
  precisely how a fixture becomes a supported configuration. Absent the
  flag, `td-jail` targets td and fails on a host with a named diagnostic.
- **Rung 12a**, immediately after the original in-image fixture launch —
  deliberately after, since a host that worked first would invert the
  two-configuration rule at the only moment it matters.
- **The landed acceptance test** runs the ordinary rung-12 fixture
  identity, manifest and binary under `--host` from a materialized host
  prefix. Its declaration, permission defaults and launcher come directly
  from the rung-12 fixture recipe rather than a copied policy. The host leg
  first launches those exact isolated defaults, then adds only
  `shared=network` and launches again to prove that policy preserves the
  caller's network namespace. That exact fixture spec remains a lower-level
  isolated-network oracle. It uses the real td-busd registration path
  (not an application-originated bus handshake) and caller-owned
  session-socket endpoints, and asserts the exact two-line degradation
  report: aggregate memory/task/CPU caps are unavailable without a delegated
  cgroup, and direct host Wayland cannot filter globals. User namespaces and
  the standard seccomp filter remain fatal prerequisites rather than
  degradation entries. A test that asserted only "it ran" would pass on a
  host enforcing nothing.

### X.6 A prerequisite in the control plane, since fixed

`read_nar` had an **arbitrary-file-write**, found while writing this
section and **fixed on main before it landed** (`nar: a restored entry
never lands on a path that already exists`). It is recorded rather than
deleted because host mode is what made it load-bearing, and because the
shape recurs: a reader that validates a NAME and then trusts the PATH.

It validated entry names — rejecting empty, `.`, `..`, and any name
containing `/` — but never required them unique or increasing, and
created regular files with `fs::File::create`, which follows a symlink
already at the path. A NAR carrying two entries of one name, a symlink
first and a regular file second, wrote the second through the first to
wherever it pointed and returned `Ok(())`, with nothing under the
destination to show for it. The symlink target was unvalidated, so the
write was fully attacker-chosen rather than confined below the
destination; and the `NarHash` check runs *after* `read_nar` returns, so
it detects a bad archive and does not prevent one.

Both fixes landed, and they close it at different levels: entry names
must be strictly increasing (which also restores canonicality — an
out-of-order archive re-serializes to different bytes than it arrived
as, so it could not match the hash that admitted it), and the create is
`O_CREAT|O_EXCL|O_NOFOLLOW`, which does not care how a path came to
exist and so covers one planted between the check and the create.

What remains true is the reason it mattered: the live caller is the
`nar-restore` CLI, and what it could corrupt is a developer's own
prefix. A development tool that can be made to write outside its prefix
compromises the machine building the distribution.

Two properties of NAR are worth stating while it is in view. It encodes
**one permission bit** (`mode & 0o100`) and no ownership, mtime, hardlink
or xattr, so extraction produces 0644/0755 — half a security property, in
that a setuid bit and a device node are *unrepresentable* rather than
merely rejected, and half a limitation. And `nar.rs`'s three `unsafe`
blocks are all `OsStr::from_encoded_bytes_unchecked`, for which Unix has
the safe stable `OsStrExt::from_bytes`; converting them would let the
file drop its `#![allow(unsafe_code)]`, which is a reduction in td's
unsafe surface available for free.

### X.7 An unjailed installed launch

`./install-apps` at the repository root (`td-builder install-apps`)
installs host builds of the checkout's programs for the caller,
and they are not §X.1's host mode: no jail, no materialized package, no
td-busd, no confinement of any kind. A program runs as the caller, with
the caller's whole privilege. Graphical programs use the caller's Wayland
session. The entry script, in `./start`'s shape, builds the Cargo runner into the
checkout's own target directory, the linker the host has named for rustc
when `cc` is not on PATH (`TD_CC_HOME`'s, else `gcc`, as the seed
provisioning resolves it), and execs the verb, whose whole logic is
dependency-free Rust in the builder. The verb resolves the host's own
cargo and C compiler the same way, with no static or musl requirement,
since nothing it builds enters a build, and takes each binary from
cargo's own report of where it put it. Those that need no service go in
`~/.local/bin`. td-news, td-mail and td-agent, the names `td-net launch
--names` prints, fetch only through td's fetch service, which a host
session does not run: they go in `~/.local/lib/td` beside a host build
of td-net, and their names in `~/.local/bin` are links to it. td-jail
and td-txt, the companions `td-net launch --companions` prints, go
there too, linked nowhere; td-net is built first so the verb can ask
it both lists. td-pdf-view, which td-mail and td-web open PDFs in, goes
in `~/.local/lib/td` beside them: they find it beside their own file
(td-ui's `viewer`, td-pdf/DESIGN.md §8.5), not through td-net, which
names it nowhere; its name in `~/.local/bin` is a link to that file, for
direct use. The native desktop viewer installs in `~/.local/bin`.
Run `td-desktop [user@]host` to connect over SSH from the host Wayland
session (REMOTE-DESKTOP.md). The SSH client `td-ssh` and key tool
`td-ssh-keygen` install directly in `~/.local/bin` for terminal use.

Run by one of those names, td-net is `td-net launch` of the program of
that name beside the binary the link resolves to, refusing one that is
td-net itself by its device and inode; `launch` itself takes a path,
never a name to look up on `PATH`. For td-agent the launch also names
the td-jail and td-txt beside it in `TD_AGENT_JAIL` and `TD_AGENT_TXT`,
so that its tools run in §X.8's `workspace` kind, the one confined part
of the launch; one that is absent is removed from the environment the
application inherits, so a variable left in the caller's shell never
names another build's, and td-agent refuses its tools by name.
`launch`, the multicall's applet, serves the application's fetch
service itself, in a runtime directory of the launch's own under the
session's (`$XDG_RUNTIME_DIR/td-launch/PID`, mode 0700), and then
becomes the application, by exec, with that directory as its
`XDG_RUNTIME_DIR` and the session's display made absolute. The
application keeps the launch's pid, terminal and exit status, so a
shell's Ctrl-C and wait reach it as they reach any program. td-net's
`fetchd` applet is started at `td-fetch/socket` there with
`--exit-with-parent PID`, the launch's pid, td-web's with `--workers 12`
as its `[web-fetch]` unit is (§W.8), in a process group of its
own, so a terminal's signals pass it by: once its parent is no longer
that pid, the application having ended however it ended, it removes the
socket it bound, when that is still the one there, and the socket's
directory when empty, and exits. td-net forbids `unsafe`, so that watch,
not a parent-death signal, ties the service to the application. Two
launches side by side are two services, neither the other's to take
away; the session's own `td-fetch/socket` is never touched, so a direct
`cargo run` still gets the application's named refusal, which now names
the launcher; and a launch leaves only an empty directory named for its
pid, which the next launch sweeps once that pid is no longer running,
judging by its own pid namespace, which is the session's. A program the
application starts (a browser for a link, a pager) inherits its runtime
directory, which holds no session bus, audio or other socket of the
session's and is swept once the application has ended; and a
`WAYLAND_SOCKET` descriptor the launch inherited is held by the service
as well, so the compositor sees it close only when both end. The service
stays the application's child, unreaped should it end first; and, in a
background process group of its own, it is stopped by a terminal set to
`tostop` when it writes an error there, its fetches then waiting until
the application ends. Every fetch the applications make goes through
that service, as on td, since they carry no network client of their own
(td-agent's model requests among them, td-agent/DESIGN.md);
that is a property of the applications, not a boundary this launch
enforces, and nothing of §W's confinement holds here. This section's
two-configuration rule reads the launch as availability: the
applications run here as they run on td, the jail is what is absent, and
a feature owes this launcher nothing. The installed program finds no
service of its own any other way.

The installed `td-mail` name starts its managed fetch service with
`--allow-private-loopback`. Mail-server requests may reach loopback, so an
account configured for a local replica works through ordinary `td-mail`
after `./install-apps`. Requests marked `public`, such as public content
fetches, retain loopback and local-network refusals on every resolution,
including redirect hops. Buffered connection reuse includes the effective
loopback policy in its key; public requests never borrow those connections.
Streaming origin subprocesses retain the same private/public distinction.
This is application-wide permission for private requests, including their
redirects, not an account-specific address grant. No password, configuration
file, shell function or environment switch is needed to select the launcher
policy. Installed `td-news` and `td-agent` launches retain strict loopback
refusal, including the agent's egress relay.

For certificate-free local mail, the installed `td-mail` launcher asks its
trusted sibling binary for `--fetch-unix-endpoints`, passing only the same
first `--config=PATH` override the application uses. The exporter parses at
most 1 MiB of configuration, never runs password commands or writes logs
or caches, and emits a versioned list of at most 64 explicit `unix_socket`
paths. The launch caps output at 8192 bytes, enforces a ten-second child
and read deadline, and kills/reaps a failed exporter before serving anything.
Help, prompts, log/rules display and offline launches skip discovery. A
missing configuration yields no grants; invalid configuration fails closed.
No socket needs to exist until an actual fetch, so offline caching remains
usable while the replica is stopped. Changing a configured socket requires
restarting td-mail. The path is carried in every request, so a changed
configuration cannot silently bind credentials to a different granted path.
Each local account still authenticates normally. The generic launcher and
other named applications do not discover or grant these paths.

For an explicit diagnostic launch, `td-net launch --allow-loopback
/absolute/path/to/td-mail --config=/absolute/path/to/mail.toml` retains its
broader exception: it permits loopback destinations for all requests made by
that application, including redirects and requests marked public. Public
requests still refuse other private/local-network destinations. A generic
`td-net launch PROGRAM` without that flag retains strict loopback refusal.
TLS verification, including td-mail's per-account CA scoping, parent lifetime
cleanup and Wayland path preservation are unchanged. These are unjailed host
launch policies; td image confinement and its fetch-service configuration
are unchanged.

### X.8 The `workspace` kind on a host

§C's `workspace` kind was built for a development host, and its
divergences from §X.1 are availability ones, named here as the
two-configuration rule requires. On td only sandbox and workspace ledger
accounts may call it (§C): root launches confined conversations and reviews
as their accounts with td's own trees. A host's own `/td`, where a development host builds for td's
store, is bound read-only and reserved like the other trees, so a jailed
tool reads td's store there and cannot write it.

- **(a) A program, not a package.** It runs the installed td-agent
  tool host and td-txt, bound read-only, with no package root, registry,
  Wayland or bus. Its spec is written by its launcher, not by td-builder.
- **(b) The host's tools.** §X.1 never borrows the host's own `/etc` or
  system trees; a coding agent's tools on a host are the host's: its
  compiler, git and shell. The `workspace` kind binds the host's system
  trees read-only and an allowlisted selective `/etc`, for that kind
  alone, and its launcher may name directories of those trees first on
  the entry's `PATH` (td-agent names its own `PATH`'s, as they
  resolve), which binds nothing more.
- **(c) The caller's own identity.** §X.1 maps the caller to uid 1000;
  the `workspace` kind maps it to itself, because its directories sit at
  their real paths and keep their owner.

User namespaces and the workspace seccomp program are fatal
prerequisites, as for §X.1; the unenforced aggregate caps are one named
diagnostic. A launch from §X.7's installed td-agent is how td-agent
reaches this kind on a host: `./install-apps` installs td-jail and td-txt
beside it, the launch names them to td-agent, and td-agent writes each
instance's spec and launches td-jail itself (its DESIGN.md §8).

## Z. No server infrastructure

A constraint rather than a design, stated because several decisions above
turn on it and one earlier draft violated it without noticing.

**td must not require its maintainer to run any service.** Not a package
repository, not a binary cache, not an update server, not a mirror. td may
host, as `AGENTS.md` principle 5 states, but every build and every
installed system must keep working when td's hosting is gone.

What this permits, and it is enough:

| need | how it is met | who runs it |
|---|---|---|
| recipes, pins, versions | a git checkout of `td`, pulled (§W) | a git forge — GitHub and sr.ht already mirror `origin` |
| sources and seeds | pinned URL + `sha256` at **upstream's own** location | upstream |
| relief from a throttled upstream | the optional digest-keyed source mirror on `releases.tdlinux.org`, asked before the pin's URL (`net/MIRROR.md`) | td, optionally; a build without it fetches upstream |
| local download reuse | `td-feed`, a shared host-side cache across worktrees | nobody — it is a dev-host daemon, not a public service |
| built artifacts | built locally from the recipe graph | nobody |

`td-subst` is the exception that proves it: a signed binary cache exists
in the tree, and **nothing populates it** —
`builder/src/check_loop.rs` records that its publisher retired. That is
not an oversight to correct. A binary cache is precisely the piece that
would demand hosting, and td has done without it by building locally.

Three consequences that are easy to violate by accident:

1. **Never pin an artifact td produced.** A pin is a URL plus a hash, so
   pinning a locally-assembled tree means publishing it somewhere. This
   is exactly what §B.3's earlier draft did by archiving a flatpak deploy
   tree, and it is why that step was rewritten.
2. **Prefer upstreams that publish plain files.** Where a project ships only
   through a repository protocol of its own — a Flatpak runtime through
   OSTree, say — the choices are a distro's plain package files, building from
   source, or §W.9's run-time fetch of upstream-hosted objects under
   signature and admission rules (§B.3.1's exact-commit import rotted
   when Flathub pruned the commit). Never host a repackaged copy.
3. **td's static release site serves two optional things.** Signed system
   images: `net/RELEASES.md` specifies a static signed release repository
   and chunk reuse. The desktop image bundles the official public publisher
   root and `https://releases.tdlinux.org`; td-admin initializes that policy
   only when none exists (`td-update/ADMIN.md`). No periodic publisher
   activity is required to keep existing signatures valid. And a mirror of
   pinned upstream bytes, unmodified and keyed by SHA-256, which source
   fetches try before each pin's own URL (`net/MIRROR.md`). Source builds
   remain independent of both: source recipes do not pin or consume release
   artifacts, and no pin names the mirror.

The scale at which this stops being sufficient is worth naming so the
decision is revisited deliberately rather than suffered: **a second
machine that does not build its own software.** At that point either it
becomes a build host too, or something must serve it artifacts, and §Z is
what has to be reopened rather than worked around.

---

## Private-home development frontend

`td-sandbox` is the named, persistent development-sandbox frontend specified in
`td-sandbox/DESIGN.md`. Each sandbox runs as a ledger account of its own,
which root's workspace launch intake starts in the workspace kind
(td-authd/DESIGN.md, "Workspace launch intake"); td-sandbox launches no
jail and holds no application identity or package-registry authority.
The optional exact `profile=development-offline`, which root's spec names
for a sandbox without a network row, selects the development syscall and
executable home policy with an isolated network namespace and loopback up;
td's account may not name it. Existing `profile=development` still shares
networking; omitted profile still selects the confined review policy.
Profile spelling is exact and ordered as before.

Development workspace instances now include the generic /dev/tty character
node (5,0), bound with the existing device flags and verified in both mount
stages. No controlling terminal is inherited: the socket channel contract
and stage-2 no-terminal check remain. An entry may create its own PTY and
session; /dev/tty then resolves only that session's controlling terminal.
The frontend's terminal bridge does exactly that over the intake's
connection, with no host terminal file descriptor passed through the jail.
Its records are outside every mounted directory, and its host-network
limitation is the workspace kind's. Runtime installations in its executable private home are
not target build inputs. No foreign runtime acquisition is added here.


For the mail application, `secret = "td-pass"` selects the trusted
notebook credential path. Its packaged td-secret helper sends the exact
account name, configured discovery URL and username through the authenticated
secret portal. In td-pass, opened from the launcher, unlock the
notebook, select a saved entry with a password/token, choose Mail and approve
the displayed tuple. Retry mail after approval. The binding is remembered;
a changed tuple needs new approval. The jail needs no password-file mount,
shell command, vault directory, or direct connection to the vault service.

### Using a website passkey in Firefox

Plug in the USB security keys before opening Firefox. When a website asks
to create or use a passkey, choose the browser's security key option and
follow its PIN and touch prompts. Completely quit and reopen Firefox to
admit a key plugged in after launch. A hardware passkey stays on its key. To replace a site credential
previously stored in td-pass, sign in with another method and register
a new passkey on a hardware key.

For the installed Firefox application, td-jail binds every attached
physical USB FIDO hidraw interface that presents the unnumbered 64-byte
CTAP HID report profile. There is no vendor filter or single-key
selection. The jail exposes each device and its read-only hidraw sysfs
leaf for discovery. Keyboard, OTP, smart card and other HID interfaces
are outside this grant. See WORKLOADS.md, "Firefox hardware security keys".

Firefox can send raw commands to those keys and receives any PIN entered
in its own UI. A key's firmware enforces its PIN, touch and credential
rules. td's secure attention path still governs td's own system operations.
