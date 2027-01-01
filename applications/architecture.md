# Architecture and crate split

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

| crate | binary | deps | unsafe | role |
|---|---|---|---|---|
| `td-jail` | `/bin/td-jail`, plus one `argv[0]` symlink per application | none | surface **#9** | namespaces, mounts, capability drop, seccomp, PID-1 reaping, and resolving `argv[0]` to a spec |
| `td-busd` | `/bin/td-busd` | none | surface **#10** | the session D-Bus broker; SCM_RIGHTS forces the surface |
| `td-portal` | `/bin/td-portal` | none | surface **#12** | the activated desktop portal; the first static process serves Settings without a compositor connection (`applications/portals.md`) |
| `td-audio` | `/bin/td-audio` | none | surface **#13** | the PulseAudio-protocol sound server (`applications/audio.md`), running as its own `audio` uid |
| `td-login` | `exec-as` subcommand (`applications/architecture.md`'s Supervision — NOT an applet, so no `/bin/exec-as`) | none | no new syscalls | launch a literal argv as another uid without a shell |

There is no application-manager binary for the packages in the image.
With them there is no install, no uid allocation in v1, and no immutable
package input to generate at run time — the builder compiles the spec at
build time — so the work that would have justified one is either gone or
happens earlier. `/bin/td-software` manages only the Flathub caches of
`applications/updates.md#flathub-applications` (td-software/DESIGN.md):
it installs, checks, removes and deletes the data of a declared Flathub
application through root's `application-cache` operation.

## The launcher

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
(`applications/architecture.md`); that is the wrong place to rely on,
because the string arriving here did not come from there.

**Application names are a seventh applet farm and are registered as
one.** `bin_farms()` enumerates the six closed farms plus this open one,
and `applet_farms_are_disjoint_and_boot_names_stay_static` exists because
a name in two farms would pack conflicting symlinks for one applet. The
image check refuses a `/bin` entry for every application; the whole
roster stays in the farm, so an applet can neither take an application's
name nor collide with one that gains a link. Application names are an
open-ended, recipe-authored class in the same directory — authored by
whoever packages an application — so the guard covers them whether or
not they are linked, or it goes stale for exactly the class of name a
non-td author picks. "A collision is a merge conflict rather than a
security event" (`applications/architecture.md`) holds for the
application namespace alone, not for its union with the applet farms.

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
store hashes
(`applications/packages.md#the-sandboxed-application-marker`): a short
name leaves the application→runtime edge invisible to the closure query
and to any future collector.

**Registration is the crate's own obligation, not a separate program's,
and it is split across the two stages the way `applications/bus.md`
describes.** Stage 0 opens phase one — `{instance, app-id, permitted
service names, owned bus names}`, for an opaque one-shot token — before
it unshares anything, because the pid the record needs does not exist
until after; stage 1 completes it with the stage-2 pid it gets back from
`Command::spawn`. `applications/portals.md` rests `Unconfined` — which
grants full portal access — on the registry being complete by
construction, because nothing entered a jail without a registrar running
first. The registrar and the jail are one binary and `/bin/td-jail` is a
documented entry point, so that premise is an invariant of the crate
itself: **stage 1 refuses to proceed without the token stage 0
obtained**, and entering stage 1 without it is a refusal rather than an
unregistered jail. The exposure if it were not is bounded — an
unregistered launcher is a uid-1000 process, which is `Unconfined`
anyway — but the argument that makes `Unconfined` a positive result
rather than a default is not.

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
archive: on a host (`applications/host-mode.md`) the package is
materialized by `td-builder` in the control plane, which already has
that code. A NAR reader inside the crate that holds the
`unsafe/td-jail.md` surface would be exactly the parser-and-filesystem
bookkeeping this split exists to keep out.

**`td-jail` is a separate binary from anything that manages packages**
because `unsafe` belongs in the smallest binary that can hold it: the
sandbox is the security boundary and the thing an auditor must read
whole. The resolver it holds is a few dozen lines over immutable input.

## Supervision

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

[firefox-tabs]
type=daemon
cgroup=session
exec=/bin/td-login exec-primary -- /bin/td-busd firefox-tabs
after=busd
requires=seat,td-firstboot
restart=always
log=/var/log/svc/firefox-tabs.log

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
test-only TLS setup one-shot (without requiring it), as it orders every
exact-line evidence unit. On its failure path that one-shot still writes to
the shared console without line framing (`set -eu`'s shell diagnostics,
td-netd or td-test-https errors); waiting for it to settle lets td-svc's
single-write `portal-evidence:` prefix remain an exact attributable line.
The edges stay until guest evidence shows they can go. This edge does not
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
`applications/bus.md` states the exact endpoint-evidence boundary.

For the Settings/Request `[portal]` and `[portal-evidence]` units, the
root supervisor prepares one broker activation capability and starts
one literal `td-login exec-service-as tdp1000 -- /bin/td-portal run ...`
direct child while retaining its own bus connection. The child
activates that capability before claiming
`org.freedesktop.portal.Desktop`. Readiness is a separate uid-1000
client performing live `Properties.Get(version)`, synchronous
`Settings.ReadAll`, a pre-subscribed `Background.RequestBackground`
whose caller-derived handle receives a directed denial
`Request.Response`, and the `applications/testing.md`
unsupported-portals check checks that each unsupported portal is
unpublished and refuses; td-svc discards readiness output, so
`portal-evidence` repeats the same bounded exchanges through its
captured service log and `console=yes` for td-vmm. Readiness therefore
depends on those five portals staying unimplemented: whoever implements
one must drop it from the probe's roster in the same change, or the
daemon never comes ready. Firefox is ordered after `portal` but does not
`require` it, and neither portal unit is a dependency of `bootsuccess`:
a user-service failure is evidence failure, not authority to reject an
otherwise healthy deployment.

**`exec-as` has three details worth stating.** It is a SUBCOMMAND
rather than an applet — `td-login exec-as`, never a `/bin/exec-as`
symlink — for the reason `verify-credentials` is one: the units above
spell it out in full and never invoke it by basename, so a symlink would
put an unaccounted name in `/bin`, and this particular name is one a
reader could mistake for a general-purpose "run this as anyone". The
`--` is REQUIRED, which is the whole parser: with no options of its own,
a mandatory separator removes the only ambiguity available and keeps a
later option from colliding with an argument that already works. And
the environment is EMPTIED — not merely a login session's fresh one,
which keeps `TERM`, but the five identity variables and nothing else. A
supervised daemon's environment should be a property of its unit and
td-svc has no `env=` key to make it one, so anything carried across
makes what a daemon sees a function of the boot path;
`TERM` is the case that proves the rule rather than an exception to it,
since a process with no terminal has no use for one and its value
changes program output between boots. That is why the units above pass
every path as an explicit argument, and adding a variable is a
unit-level key rather than a flag on `exec-as`.

**No setuid helper and no new root daemon of its own.** One dependency
is not this design's: `td-authd`
(`applications/privilege-separation.md#elevation`), for elevation and
the identity transition per-app UIDs use. Root on this image is ordinary
rather than exceptional — `build_td_svc_conf` already runs several root
oneshots and root daemons — so the claim worth making is the narrow one:
**nothing here is more privileged than its caller**, no setuid binary
exists, and the runtime path is unprivileged end to end.

## Process tree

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
      │                                    the store spec (`applications/architecture.md#the-launcher`), writes the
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
The child first sets `PR_SET_PDEATHSIG=SIGKILL`, proves that exact
parent through procfs, then reads its containment before it resolves
authority or creates application state. A child with non-terminal stdin
already in a no-terminal process group led by that exact parent stays
there and reads the group back; this is the dedicated group td-svc
records and later drains. Every other child creates and reads back a new
session with no controlling terminal. Killing the waiting launcher
therefore kills stage 1; the existing proof pipe then kills stage 2, and
the independent cgroup watcher drains the leaf. A containment snapshot
predating the launch cannot name its later-born child. A console
snapshot in the brief pre-detachment window can later kill stage 1, but
it cannot name the still later cleanup watcher, so the same parent-death
and leaf-drain path holds.

**The two-stage re-exec is the answer to `pre_exec`.** A target crate has
one scoped `unsafe` allow, in `sys.rs`, and `CommandExt::pre_exec` is
itself an `unsafe fn` — calling it from the module that spawns would need
a *second* allow, which every `UNSAFE.md` confinement test counts and
refuses. So the process boundary is the fork instead: stage 1 unshares in
its own still-single-threaded `main` (`CLONE_NEWUSER` requires a
single-threaded process, so stage 1 spawns no thread before it), and the
first child it spawns through safe `Command` lands as PID 1 of the new
pid namespace with the prepared mount namespace inherited. The default
nonzero-identity exec strips every effective capability, so the real
jail deliberately replaces that default: stage 1 puts only
`CAP_SYS_ADMIN` in the inheritable and ambient sets, drops and reads
back every bounding-set bit while `CAP_SETPCAP` is still effective, then
execs.
Stage 2 reads back that exact one-capability state plus an empty
bounding set, mounts the procfs for the PID namespace it actually
inhabits, pivots, and detaches the old root. That order is load-bearing:
an unprivileged user namespace may mount procfs only while another
procfs is fully visible in its mount tree (`mount_too_revealing`), so
mounting after detaching the old root fails `EPERM`. Stage 2 then clears
and reads back ambient, effective, permitted and inheritable.

**Stage 2 does not exec the app over itself.** A PID 1 that is Firefox
reaps only its own children, and orphaned grandchildren pile up as
zombies — so stage 2 stays resident as an init: spawn, `wait4(-1)` until
the app exits, preserve the status, give survivors two seconds after
namespace-wide `SIGTERM`, then force and reap them for at most two more
seconds with repeated namespace-wide `SIGKILL`. `wait4(2)` and `kill(2)`
are on the `unsafe/td-jail.md` roster for it; PID-namespace teardown is
the final hard stop.
The four seconds bound PID 1's userspace polling, not a task's exit from an
uninterruptible kernel sleep. An entry that backgrounds work and exits does
not transfer lifecycle ownership: those descendants enter survivor cleanup.

Stage 2 also opens the per-instance activation listener
(`applications/bus.md`), validates a requested name against the
predeclared set, and spawns a literal `Exec=` argv — an accept loop, a
validator and a spawner. `applications/resource-caps.md` adds the cgroup
move and `applications/architecture.md` the watcher thread. Call it what
it is: **a small supervisor, and the second-most security-relevant loop
in the crate after the mount plan.** The listener's socket has to be
created BEFORE step 15, in a directory the broker can name and the jail
does not mount, since `pivot_root` plus `MNT_DETACH` leaves stage 2
unable to reach anything it did not already hold — a descriptor, again,
rather than a path.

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
would lose the proof. Stage 2 consumes the fixed-size proof before stdin
is replaced by the application's declared stream.

**The read is on a WATCHER THREAD, and that is what makes it a check
rather than a deadlock** — an inline read would close the
`PR_SET_PDEATHSIG` race but, in the healthy case, block forever having
launched nothing. A thread blocked on that read answers the question the
right way round: it does not ask "is my parent alive", it waits to be
told it is not, and tears the instance down when the answer arrives.
The race closes for free, since a parent that died before the read makes
EOF immediate rather than late. The thread is created AFTER step 18
installs the filter, so it inherits it — a thread made before would need
`SECCOMP_FILTER_FLAG_TSYNC`, which is a flag to get wrong for no gain —
and after step 19's readback, so nothing runs under an unverified
filter. It is also why stage 1 must be the single-threaded one:
`CLONE_NEWUSER` refuses a multi-threaded caller, and this thread lives
on the other side of the unshare.

That pipe runs INWARD only: a pipe whose read end is held by stage 2
cannot carry anything to the broker. Nothing needs it to. **Stage 1
completes the registration on its own broker connection**
(`applications/bus.md`), with the pid `Command::spawn` just handed it —
and that pid is already expressed in the broker's namespace, because
`unshare(CLONE_NEWPID)` does not move the CALLER: stage 1 stays in the
outer pid namespace and only its first child lands as PID 1 of the new
one. That is why stage 2 is the child rather than stage 1 re-execing
itself, and it is worth stating because the natural reading — that a
process which unshared a pid namespace is in it — makes the reported pid
look unusable when it is exactly right.

## Application identity — short names, not reverse DNS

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
launcher table. Its build-time language is 1–32 ASCII bytes,
each an alphanumeric, `.`, `_` or `-`, with no leading dash and no `..`.
The single name `.` is also refused. Stock application identities must
also fit the principal registry: lowercase-first, lowercase letters,
digits, dots, underscores and hyphens, within that 32-byte limit and
without `..`. Generic host/test Register retains the broader language.
That is the `td-login` account language
narrowed for an open path key, and it excludes path separators without a
second rule. Runtime package names use the same language. The launcher
resolver re-validates its caller-controlled `argv[0]`; build-time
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

## Launcher integration

Each application recipe supplies a
typed display name and bounded list of search terms. The outer builder binds
the final recipe identity and writes one canonical
`exports/launcher.tsv` row as builder-authenticated metadata:

```
name<TAB>display-name<TAB>space-separated-search-terms
```

Names keep `applications/architecture.md`'s 32-byte application grammar.
A display name is 1–128 UTF-8 bytes with no control character or edge
whitespace. There are at most 32 distinct search terms, each 1–64 UTF-8
bytes with no control or whitespace. An export is at most 4 KiB. Unknown
JSON fields, duplicate keys and every noncanonical TSV form are refused.

The native `compileApplicationTables` recipe step takes a literal expected
application identity plus package and paired runtime paths named through its
typed data channel. The expected identity is separate from the catalog key and
must equal the builder-authenticated recipe name. The compiler refuses symlinks
in each metadata path,
parses the canonical manifest, spec and export, and requires all three
identities to agree. The package itself and the exact runtime named by its spec
must both be declared payloads, and the spec's exact runtime must equal the
runtime paired with that package; a Flathub application's runtime is instead
its declared runtime ref
(`applications/updates.md#flathub-applications`), which no build stages.
It then emits two sorted, duplicate-free immutable files:

- `/etc/td-launcher.tsv` keeps the three columns above for the compositor
  and adds a fourth, the app id the application's windows announce
  (`xdg_toplevel.set_app_id`), one to 128 ASCII letters, digits, `.`, `_`
  and `-`: the manifest's alias, the foreign id
  `applications/architecture.md` keeps for matching a toplevel, or for
  an application with none its entry's file name, which a td-ui program
  gives its window (`td-mail`, `td-news`). No two rows share an app id,
  an alias longer than 128 bytes or outside that alphabet is refused
  here, and a Flathub declaration's alias must be its app ref's id,
  which its windows announce;
- `/etc/td-applications.tsv` carries `name<TAB>exact-package-store-path` for
  `td-jail`'s resolver.

Each table admits at most 256 applications and 1 MiB. Keeping the path
out of the presentation table gives each reader only its own input. The
image selects Firefox into both tables.
A service-account application's every launch is td-authd's supervised
start, which execs td-jail under the application's name
(`applications/architecture.md#the-launcher`). The compositor's card is
table-driven (td-compositor/DESIGN.md, the launcher): it reads
`/etc/td-launcher.tsv` once at startup, shows each application root's
installed set says is installed (td-authd/DESIGN.md, request `23`),
activates a mapped toplevel whose own app id is the row's fourth column
or asks root to start the application's unit by name (`0d NAME`), and
never executes td-jail itself.

An image selection names the authenticated application identity plus its
package catalog key and runtime catalog key. The latter two are data inputs.
`StageRuntimeClosure` follows the exact runtime path embedded in the
spec and refuses it unless that runtime was declared; shared runtime roots are
deduplicated. Only application package roots feed `compileApplicationTables`.

Launcher names are checked at build against every `/bin` provider, including
the six closed applet farms and direct links such as `git` and `td-netd`.
`applet_farms_are_disjoint_and_boot_names_stay_static` includes the open
application farm and refuses a second provider of a name, and a foreign
package must not be able to claim `sh`.

**The compositor never executes an upstream `Desktop Entry` `Exec=`
line.** Field codes are parsed only to learn file-forwarding intent;
shell syntax, command substitution, environment assignments and arbitrary
executable paths are refused. A `.desktop` file is foreign data in zone
three, and treating it as a command line would hand zone three an argv in
zone one.
