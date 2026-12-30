# The td-jail sandbox

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

## Namespaces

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
host policy. Stage 2 isolates IPC before workload execution
(`applications/kernel-prerequisite.md`). uid/gid maps are **identity** — `1000
1000 1` — because an app that sees uid 0 mis-chowns its own files, and
`setgroups` is denied *before* the gid_map write (CVE-2014-8989); that
ordering is ported verbatim from `map_userns_id`.

## Mount plan

Stage 1 prepares the new root and performs the privileged entries below
that do not depend on inhabiting the child PID namespace. Before the
safe-`Command` re-exec it makes exactly `CAP_SYS_ADMIN` inheritable and
ambient, then drops and reads back the complete bounding set while
`CAP_SETPCAP` remains effective. Stage 2 reads back the exact one-capability
state and empty bounding set, mounts the fresh procfs for its own PID
namespace while the old procfs is still visible, pivots into the prepared
root, then drops every remaining capability before policy finalization.
The application path implements both the closed static/empty-runtime
subset and the reviewed Firefox/Freedesktop 25.08 dynamic pair. It provides
`/app`, `/usr`, fresh `/proc`,
the minimal `/dev`, a selective immutable `/etc`, tmpfs `/run`, the exact
Wayland socket, the session bus socket of step 12, the fetch service's
directory under `sockets=fetch`, the five persistent state directories, and
either a read-back-up loopback interface in an otherwise-empty
network namespace or the unchanged td network namespace selected by
`shared=network`. The render grant adds the driver extension and the
device view below. It leaves `/var/lib`, `/var/cache`, `.flatpak-info`
and mutable permission overrides absent. It accepts exactly optional
`shared=network`, `sockets=wayland`, `sockets=pulseaudio`
(`applications/audio.md`), `sockets=fetch`
(`applications/updates.md#td-mail-and-td-news`), `devices=tty` or the
conditional `devices=dri` for Flathub Firefox or static td-web, the
closed filesystem subset below, resource limits, and `[Session Bus
Policy]` `own` entries, which it forwards to the broker at registration
and does not itself act on; any other policy is refused, and the refusal
names the request so an operator holding a permission file learns which
line to change. Sharing is direct access to td's network stack, not
mediation. A shared-network launch binds td-netd's direct regular
`/run/resolv.conf` read-only when it exists; an isolated launch never
exposes it. Later landings fill the remaining named rows without making
their absence a degraded launch mode. The conditional render request
allows software fallback. An unsuccessful graphics probe before group
assignment selects Firefox's software profile. The direct web wrapper
keeps its own grant and runs on SHM without a suitable device.

The bus is bound unconditionally and is deliberately not a `sockets=`
permission. It is also the one row whose enclosing claim — that the
broker is the policy — is PARTLY a description of what runs rather than
wholly a target: td-busd resolves a per-jail identity at accept, filters
what each caller may see, address and own, honours the `own` entries
this row forwards, and filters matched broadcasts per recipient. Its
PRESENCE is a launch precondition as well: `plan_launch` resolves the
socket before the jail unshares, so a missing or non-socket
`/run/td-bus/1000/bus` fails the launch of every application, including
one that never opens D-Bus. `applications/bus.md` records what all of
that costs.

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
so td-vmm reports the missing marker instead of waiting for the full boot
ceiling. Firefox receives null stdout and stderr from td-jail, so it cannot
forge the console marker. Confinement failures instead use phase-specific
exits 70--74
for status/capability, procfs/host-boundary, mount, loopback, and filesystem
grant verification;
PID 1 reports the raw application status through td-jail's bounded diagnostic.
Firefox is stateful. Its supervised service owns the one instance,
started on request or under the oracle's token
(`applications/updates.md#flathub-applications`); the compositor retains
only matching mapped surface keys after readiness, and activating the
Firefox card switches to and focuses one of those surfaces. If none is
mapped, the card asks root to start the service (`0d`) and never starts
a jail itself. There is no direct `/bin/firefox`
(`applications/architecture.md#the-launcher`), but nothing stops a
second launch under Firefox's own account from starting another
instance: there is no single-instance admission lock.

Probe mode alone overlays one read-only executable bind at
`/tmp/td-jail-reaper-probe` after mounting `/tmp` noexec. It is the current
trusted `td-jail` inode, source-identity checked before the old root is
detached, and exists only long enough to prove that PID 1 naturally
reaps a direct child and its orphan, terminates and reaps a second
long-lived orphan through the production survivor-cleanup path, then
force-kills and reaps a third through the same hard-phase
implementation. Application mode never creates that mount, so its entire
`/tmp` remains noexec.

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
 7  only with a held GL extension for the effective render-node grant,
        a read-only nosuid/nodev/noexec tmpfs at the direct Platform
        directory /usr/lib/x86_64-linux-gnu/GL. It carries only the
        default mount point and the merge links and their parents
        listed in applications/hardware-rendering.md, "Client drivers".
        GL/default binds the leased driver files/ read-only, nosuid,
        nodev, executable. Stage 1 checks the source. Stage 2 checks
        the two mounts, their flags, the 64 KiB tmpfs limit, directory
        entries, modes and links and probes both mounts for write
        refusal. A software launch admits no mount there. Only the
        Flathub Firefox recipe requests the grant.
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
        empty ro tmpfs. cgroup is not decoration: `applications/resource-caps.md` delegates a subtree that uid 1000 may
        WRITE, so an unmasked view lets the app move its own pid into a
        sibling cgroup and leave the memory.max `applications/resource-caps.md` put it under -- the
        cap defeated with memory.events reporting nothing. It is also a
        submount of a recursive bind, so the read-only remount below
        applies to it and the mask is what makes that moot.
        A FRESH `mount -t sysfs` is NOT possible here: the kernel refuses
        it in a user namespace that does not also own the network
        namespace, and `shared=network` apps (Firefox) omit CLONE_NEWNET.
        Bind-and-mask is therefore the only form that works for both
        cases, so it is the only form used.
        The implemented application path binds none of this. Its
        /sys holds only data-table views, each read back: the
        browsers' security keys, and under Firefox's effective `devices=dri` the
        DRM discovery view (`applications/hardware-rendering.md`,
        "The render-node grant"). The latter builds a synthetic
        /sys/devices/<slot>/drm/renderDN tree. Only the seven PCI and
        two DRM attribute files are bound from sysfs. Stage 1 checks
        each bind source. Stage 2 verifies the exact entries, the
        four links, file types, read-only nosuid/nodev/noexec mounts
        and each mount root under one physical PCI directory.
        After checking each required mount exactly once it counts
        mounts under /sys and /dev/dri, including those directories
        themselves, to refuse any additional mount.
        The two browsers' /sys is a tmpfs of its own, which holds no key
        when stage 2 checks it ("Security keys while a browser runs").
10  /dev   tmpfs 0755, nosuid/noexec, containing ONLY bind-mounted host
        nodes:
        null zero full random urandom, plus tty (5,0) under `devices=tty`
        ONLY — see "descriptors and the terminal"
        /dev/pts  devpts newinstance,ptmxmode=0666,mode=0620,gid=1000
        /dev/ptmx -> pts/ptmx
        /dev/shm  tmpfs rw, 512 MiB ceiling
        /dev/fd -> /proc/self/fd, stdin/stdout/stderr symlinks
        NO fb0, NO input/*, NO kmsg, NO disks, NO /dev/snd (the app's only
        route to sound is td-audio's socket — `applications/audio.md`)
        With an effective `devices=dri` grant the Firefox driver
        profile requires the selected amdgpu render node
        alone under /dev/dri. Stage 1 identifies it before entering
        the user namespace, checks the inode, rdev and 0660 mode on
        each side of the bind and sends the canonical device name
        and PCI slot to stage 2. Stage 2 requires those fields exactly
        with the GL library path and checks the device list, rdev
        and read-only devtmpfs bind. No workspace or software launch
        includes the node (`applications/hardware-rendering.md`,
        "The render-node grant").
11  /tmp, /var/tmp   tmpfs rw 1777, noexec, 256 MiB ceiling each;
        /var/lib, /var/cache  empty tmpfs
12  /run   tmpfs, 64 MiB ceiling;  /run/user/1000 mode 0700
        wayland-0 <- bind, when sockets=wayland
        bus       <- bind, ALWAYS (the broker is the policy, not the mount)
        td-fetch/ <- bind, when sockets=fetch (td-fetchd's directory, `applications/updates.md#td-mail-and-td-news`)
13  /.flatpak-info  <- ro bind of a file on a jail-created tmpfs, written
        and remounted ro BEFORE pivot_root;  /run/flatpak-info -> it.
        NOT a file under the rw $HOME bind of step 14: a read-only bind
        exposes the inode's current contents, so an app that could
        rewrite the source would rewrite what every reader sees. Nothing
        AUTHENTICATES with it (`applications/portals.md` says why), so this is about the app
        not lying to itself and to host tooling rather than about a
        boundary -- but a file the reader can edit is not worth writing.
14  $HOME (/home/td)  <- bind of ~/.td/app/<name>/home         rw
        /home/td/.config       <- bind of  .../<name>/config  rw
        /home/td/.cache        <- bind of  .../<name>/cache   rw
        /home/td/.local/share  <- bind of  .../<name>/data    rw
        /home/td/.local/state  <- bind of  .../<name>/state   rw
        (the five siblings of `applications/packages.md#writable-state-stays-in-the-home-directory`, each at the XDG path the
        environment names -- binding their PARENT as $HOME instead
        would leave all five unreachable and every XDG_* pointing at
        a fresh empty dotdir)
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

**Security keys while a browser runs.** The installed Firefox and td-web
see each FIDO key while it is plugged in; no other launch has any part of
this. Stage 1 makes the jail's `/dev` and `/sys`, two tmpfs mounts, shared
(`MS_SHARED`) as the last step of the mount plan. After stage 2 is spawned,
in the application's cgroup and registered with the bus, and before it gets
its token, stage 1 enters a second mount namespace and pivots into a root
of its own. That root holds the host's `/dev`, `/sys/devices` and
`/sys/dev/char`, each read-only, the jail's two mounts, an empty staging
directory, and nothing else of the host. It detaches the old root, keeps
`CAP_SYS_ADMIN` in the jail's user namespace alone, and reads the root and
the capability back. The old root becomes private before it is detached: a
detach in a shared tree would take the jail's `/dev/pts` with it.

Stage 1 keeps three open files of the host besides: `memory.events`,
`memory.peak` and `cpu.stat` of the application's own cgroup, opened for
reading, close-on-exec, before it leaves the old root. It reads them once
stage 2 has ended, so a browser killed for memory still says so
(`applications/resource-caps.md`). They give no way to a directory or to
another cgroup, and do not keep the cgroup from being removed.

Stage 2 makes its whole tree a slave (`MS_SLAVE`), so mounts reach it from
stage 1 and none go back, and remounts its own two mounts read-only; the
tmpfs itself stays writable to stage 1. It then checks the plan, which
holds no key yet, that no mount is shared and that only these two have a
master, and writes one byte to stage 1. The browser starts afterwards.

From that byte on, every half second, stage 1 first takes out each key
whose node or sysfs leaf is gone and then looks at the 256 hidraw numbers.
A device is shown only if root gave it to the browsers and it is a physical
USB device with the FIDO report profile. In the user namespace root's and
the group's ids read as unmapped, so stage 1 requires mode 0660 with both
unmapped and that its own open for reading and writing succeeds. It checks
the opened node, the leaf and the device number against each other. The
node and the leaf are bound to the staging directory, made read-only there,
since a later change would not reach the jail, compared with the open files
and bound into the jail's tree. The `/sys/class/hidraw` link comes last and
goes first.

Stage 1 holds each shown node open, so the kernel cannot give its number to
another device. It lets go only when the node is no longer mounted in the
jail; if it cannot unmount one, it keeps the node and tries again. The
unmount succeeds while the browser has the key open.

Stage 1 stays single-threaded: the loop runs while it waits for stage 2's
diagnostic. The browser cannot reach stage 1, which is outside its PID
namespace. If stage 1 ends, no key can be taken out any more, so stage 2,
which watches the proof pipe, ends with it, and the PID namespace with
stage 2. `td-jail/tests/key_feed.rs` proves all of this over real mount
namespaces, with files in place of the devices.

**Descriptors and the terminal — two escapes.**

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
descriptor into the launch. `applications/testing.md` owes it exactly that test.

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
the entry keeps `/`.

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

**One residual**: stage 2 inherits stage 1's directory until
`enter_mount_plan` sets `/`. No untrusted code runs in that window, and
it is why the two cleanup helpers name their `/` explicitly.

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

*A controlling terminal is a property of the **session**.* A stage 2 in
the launcher's session, with `/dev/tty` bound and inherited descriptors
surviving, could reach the operator's terminal. Removing `/dev/tty` and
closing every inherited descriptor close the direct paths; the
application-containment bootstrap closes the signal and
future-reacquisition path.

That path is closed before authority resolution. A later-born stage 1
first recognizes one special safe input: non-terminal stdin and a
no-terminal process group whose id is the exact waiting parent's pid.
It stays in and reads back that group so td-svc's recorded stop
containment continues to cover stage 1, stage 2 and the application.
Otherwise it enters and proves its own session while its waiting parent
keeps the launch lifecycle. Terminal-generated signals and console
containment do not reach that detached tree after the readback; a
console snapshot that names stage 1 before detachment may still deliver
its already-selected signal, and the parent-death/cleanup path handles
it. `CommandExt`'s stable `process_group` is only `setpgid` and would
not provide the terminal boundary.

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
when inherited from a supervisor group. It happens before registration,
namespaces and the cgroup, so a refusal costs nothing to unwind, and the
cgroup cleanup tree, which outlives the jail, gets no duplicate of the
terminal. The terminal reaches stage 2 as its stdout, a clone of the
stdin `TIOCSCTTY` acted on taken after the descriptor sweep so the sweep
exempts nothing; stage 2, in the same session, proves before it mounts
anything that this descriptor is the pseudo-terminal slave its own
procfs field names, binds `/dev/tty` (5,0) read-only beside the five
fixed nodes, and gives the entry three clones as stdin, stdout and
stderr. Without the grant a launch's stage 2 proves the field is zero
and its stdout is the null device, and `/dev/tty` is absent; the
transition probe, which runs in its caller's session, asserts nothing
about terminals. Stage 1, stage 2 and the entry share one process group,
which is the terminal's foreground group by construction: `SIGWINCH`
reaches the application, and a `^C` or hangup reaches stage 1 too, whose
default disposition tears the jail down through the parent-death
protocol, whatever the application's own handler did. A terminal
application that handles `^C` itself must therefore disable `ISIG`, as
every raw-mode program does; cooked-mode `SIGINT` handling waits on
stage 1 being able to ignore terminal signals, which needs a
signal-disposition syscall this crate does not confine yet. `TIOCSPGRP`
is not issued and job control inside the jail is not a goal. The
launcher's `TERM` is forwarded under the closed grammar
`[A-Za-z0-9._+-]{1,64}` beside `TERMINFO=/etc/terminfo`, and the one
description the image's database holds for that name is bound read-only
at `/etc/terminfo/<c>/<name>`, which stage 2 proves is the database's
only entry and requires to be at mode `0444`. A bind shows the store
file's own mode, and the image keeps the packed entry at that mode after
its writable staging copy, because an entry left at `0644` refuses every
terminal launch. The rule is general: a store file the jail admits at a
fixed mode is restored to that mode by the image's mode-fixing step,
since the builder's staging copy and a NAR restore both leave it
writable, and the root-tree check reads the mode back. An absent or
ill-formed name, or one the database does not describe, refuses the
launch. A spec that sets `TERM` or `TERMINFO` is refused by the compiler
and again by the launcher, and the two derived entries sit outside the
compiled spec's ceilings. Host mode has no database and refuses the
grant. The seccomp filter is unchanged: `TIOCSTI` and `TIOCLINUX`, the
requests that reach another terminal, stay denied. The tty-driver
requests an application may issue on a terminal of its own — `TIOCSETD`,
`TCSETS`, `TIOCSWINSZ` and the rest — are reachable without the grant
through the `/dev/ptmx` every jail binds, so the grant adds a descriptor
on td-term's pty and no new kernel surface. A terminal application still
declares `sockets=wayland`, which the launch requires of every
application and which it may leave unused.

*A read-only bind is not recursive, and neither is a read-only remount.*
Binding a granted directory `:ro` makes that mount read-only and says
nothing about mounts nested underneath it, which come across writable
under `MS_REC` — so `--filesystem=$HOME` over a home directory with a
removable-media or network mount beneath it grants write access the
policy did not. `mount_setattr(AT_RECURSIVE)` is the one-call answer and
is deliberately not on the `unsafe/td-jail.md` roster (the filter denies
it, and adding it would be an amendment). So the jail **enumerates**:
after each recursive bind it reads `/proc/self/mountinfo`, finds every
mount whose root is at or under the target, and remounts each read-only
from the deepest outward, failing the launch if any remount fails. That
is the same fail-closed rule the paragraph above the plan states,
applied per submount rather than per grant. The test is a grant over a
directory with a `tmpfs` mounted inside it, which is cheap to set up and
is the only way this bug is ever caught.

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

## Filesystem grants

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
mount order. td-jail does not read a mutable per-user override; that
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
reserve that directory from another admitted view. Such a view of the
home itself, of anything outside it, or of anything overlapping the
mount identity of a reserved root inside the home (`~/.td`, which td
creates as a plain directory, or an ancestor of one) stays reserved.
Where the home's identity is itself a filesystem root, every mount of
that filesystem below a reserved tree that overlaps no reserved root is
the home's in this sense. Specific state identities and a nested alias
of the backing filesystem remain refused. This exception is
intentionally home-specific. A non-home grant on that backing
filesystem, or a home whose mount identity is itself the filesystem
root, may be refused conservatively. The current allowed-home mount-set
check does not distinguish a plain-directory home alias mounted only
inside the launching home from that user's own nested tree. Their
physical roots differ, but using that narrower rule would also refuse
legitimate different-device mounts below the home. The shipped
backing-volume reservation refuses the alias. Every source and target is
preflighted before any `:create` mutation, then revalidated afterward.
Targets in the fresh root are checked component by component and may not
replace or overlap `/app`, `/usr`, `/opt`, `/run`, `/proc`, `/sys`,
`/dev`, `/tmp`, `/var/tmp`, `/etc`, `/boot`, `/.flatpak-info`,
`/oldroot`, `/root-write-probe`, the private-home root, or its fixed
config, cache, data and local-state mounts. A grant may mount a child of
the private configuration directory, but may not replace that directory
or an ancestor. Mail and news use root-published, idmapped grant views
to mount just their own `~/.config/td-mail` or `~/.config/td-news`,
read/write, from the real human home (td-authd/DESIGN.md, "Workload
grant table"). Firstboot writes missing templates there and preserves
existing files. There is no migration or fallback to the old
configuration under private application homes. Their cache, data and
state live under their account homes' `.td/app/NAME`; mail also receives
a writable Downloads grant. These defaults are explicit rows in the root
grant table and can be revoked for subsequent launches. Directory grants
are recursive binds. Every mount at or below a granted target is
enumerated from mountinfo and remounted `nosuid,nodev,noexec`; a
read-only grant additionally makes every nested mount read-only, deepest
first. Stage 1 and stage 2 independently read those rows back. Stage 2
exactly enumerates every fresh scaffold outside the dynamic private
home, stopping at each declared grant root. The lower-level synthetic
jail tests prove read-write Downloads, read-only Pictures, and a
read-only regular-file grant, including recursive hardening of a
separately writable nested mount. Those are confinement regressions
rather than the system image's application selection.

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
mounts below the home do not count. It admits a listed view only when
the two match and it is the one mount at its path with the row's access,
nosuid, nodev, noexec and its idmap, so a view of a sibling, an
ancestor, a reserved tree, another device, a mount stacked over the
source or over a directory between it and the home, or a source renamed
or removed after publication is refused. Roots are compared byte by
byte, so a removed directory's `PATH//deleted` root never counts as
nested. The next launch releases a stale view and publishes the source
the row names, so renaming or removing a granted directory costs only
the running jail its view, and the root mount stays until that launch or
shutdown. A row whose source td-authd refuses gets no view and a log
line, and the launch goes on; a listed view meeting the application's
own policy grants is left out by td-jail the same way. A process killed
in the create/unlink window of stage 2's writable grant probe can leave
one randomly named `.td-jail-write-probe-*` file in that host directory.
The synthetic client has the same window for one `.td-jail-rw-*` file in
Downloads. The application user can remove either; normal error paths
unlink them.

## Environment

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
software-rendering policy table, compiled into
`engine/src/application_spec.rs` (`applications/hardware-rendering.md`,
"Client drivers") rather than one global set, since each yearly runtime rebases Mesa and
GTK. `LD_LIBRARY_PATH` is absent unless an exact reviewed
application/runtime policy inserts it. The Freedesktop 25.08 Firefox
spec must use `/app/lib:/app/lib/firefox` and is compiled with
`LIBGL_ALWAYS_SOFTWARE=1`. Only after holding the matching driver for
the render-node grant may the jail drop that override and append
`:/usr/lib/x86_64-linux-gnu/GL/default/lib`. No spec may select this
second profile. Stage 2 ties the exact library path to the mount plan,
the Firefox entry, the standard application filter and a managed cgroup.

The offline `td-jail --probe-firefox-gl` takes no operands and
requires Firefox's application account and the installed Flathub
spec's explicit `devices=dri` request. It checks the selected
amdgpu render node (root, GID 983, mode 0660) without opening it
and holds the two matching runtime selections just for this check.
Its answer is 176 lowercase hexadecimal bytes without a newline.
The first three 16-digit fields are the node's filesystem device,
inode and device number. The last two are the Platform and driver
commits, 64 digits each. This value is only for comparison at launch.
Stage 1 accepts the comparison in `TD_FIREFOX_RENDER` only with the
same explicit permission and exactly the primary, browser key and
render groups. Without the comparison omit the render group. Stage 2
inherits no launch environment. A different GPU driver, a missing
or unassigned render node, a missing or stale GL extension or any
other failed probe is logged at launch. With the grant
the jail requires a driver lease and refuses a mismatch for retry
before entering the user namespace.

## The seccomp filter

**The standard program is a Flatpak-derived, deliberately stricter deny list,
not an allow list.** Three td-built applications get allow lists instead
("Per-application allowlists" below). This diverges from td's instincts
and is argued rather than slipped in: an allow list over the runtime
glibc's whole syscall surface breaks every time that glibc updates — a
new `*_time64` or `statx` variant appears and every app dies — and td
does not control that glibc, Freedesktop SDK does. The deny list is the
part upstream has kept stable for a decade, it is small enough to
roster, and td pins it the way it pins ioctl requests: by value, in one
table, emitted by one function.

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
| `(nr & 0xC0000000) == 0x40000000` (`__X32_SYSCALL_BIT` set, sign bit clear) → KILL | the x32 ABI aliases numbers past the filter. **TWO bits, not one, and not a magnitude compare** — both simpler forms kill `-1`. `nr >= 0x40000000` kills it because `0xFFFFFFFF` compares greater; `nr & 0x40000000` kills it because `0xFFFFFFFF & 0x40000000` is *also* nonzero. An x32 number is a small positive number with bit 30 set, so bit 31 is clear, and the two-bit mask names exactly that set. An invalid syscall number is something libraries genuinely probe with, and the kernel's own answer to it is `ENOSYS`; turning that into `SIGSYS` is a filter that kills for something the ABI permits. The interpreter test below asserts `-1` survives |
| `nr` the reviewed table lacks, sign bit clear → ENOSYS | a kernel bump must not widen this filter by itself. `HIGHEST_REVIEWED_SYSCALL` is the top of the newest `syscall_64.tbl` this policy was read against, and a higher number answers what a kernel without it answers, so a program falls back as it would on that kernel. The table's one hole, 337 through 423, answers the same: the table reserves only 387 through 423, and 337 through 386 is where an x86-only syscall lands, as `uretprobe` and `uprobe` did just below it. On the pinned kernel this changes no answer an application sees, since that kernel has none of these numbers either, unless the application nests its own filter returning `USER_NOTIF` or `TRACE` for one, which then loses to this `ERRNO`. A negative number passes to the kernel, whose answer is the same `ENOSYS` |
| `socket` with `arg0` outside `{AF_UNIX, AF_INET, AF_INET6, AF_NETLINK}` → EAFNOSUPPORT | Flatpak's family filtering is the starting point, but td does not carry its `AF_UNSPEC`, `AF_CAN`, or `AF_BLUETOOTH` cases because td has no permission that needs them. Without this rule a jail reaches `AF_VSOCK`, `AF_XDP`, `AF_PACKET` and the rest of a large and unevenly audited surface. `EAFNOSUPPORT` is the answer a kernel without the family gives, and libraries already handle it |
| `ptrace`, `perf_event_open` → EPERM (dropped under `allow-devel`) | cross-process inspection; kernel attack surface |
| `userfaultfd` → EPERM | pause-kernel-paths primitive used by exploit chains |
| `personality` with arg0 outside `{0, 0xFFFFFFFF}` → EPERM | `READ_IMPLIES_EXEC` and historical bypasses. **`0xFFFFFFFF` must be allowed**: it is not a personality to set but the standard *query* form, which returns the current value and changes nothing, and glibc and several runtimes use it during startup |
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
`struct timex` they point at, and `modes` zero is an ordinary read,
which glibc's `ntp_gettime` makes through `clock_adjtime`. The one
unprivileged write path, a dynamic clock's device through
`clock_adjtime`, is not among a jail's devices. `name_to_handle_at` also
stays: unlike `open_by_handle_at` it opens nothing, and a handle it
returns is useless without that denied call.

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
so `sock_fprog.len` is derived from the program rather than written
beside it: `len` is the kernel's read bound over the pointer, and a
`len` larger than the array is an out-of-bounds kernel *read* from code
the compiler reads as safe — the `pollfd`/`nfds` argument in the read
direction. `seccomp_data` offsets are pinned constants (`nr`@0,
`arch`@4, `args[k]`@16+8k) and every argument load reads the low 32-bit
word, which is correct for every rule above by construction — and for
the two ioctls the truncation *is* the point.

**Testing a filter you cannot test by reading**, in four layers:

1. A ~120-line cBPF **interpreter** (test fixture, not shipped) executes
   the exact compiled array against synthetic `seccomp_data` for every
   rostered number, both ioctls with and without high bits set, `clone`
   with and without the flag, `clone3`, a wrong arch, an x32 number,
   `-1` and a second negative number, both edges of every number the
   reviewed table lacks, and a page of allowed syscalls. This pins the
   program's *meaning* against its bytes. Three cases are the ones a
   reader would not think to write: a **negative** `nr` (which must
   reach the kernel and return `ENOSYS`, not `SIGSYS`),
   `personality(0xFFFFFFFF)` (allowed) beside
   `personality(READ_IMPLIES_EXEC)` (denied), and an x32 number whose
   low bits collide with an allowed x86-64 one.
2. A **declared, non-shipped target probe recipe** — built by td's GCC, never
   in the closure — installs the production filter and issues the real
   syscalls in children, checking exact errno and termination status.
   This is where `ptrace` and `TIOCSTI` get proved, since safe td code
   cannot issue them; it is why the probe is a C-side test binary rather
   than a `cfg`-gated widening of `sys.rs`.
3. The **td-vmm boot oracle** builds that helper-only recipe, rather than the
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
   program its entry runs as, `td-mail` or `td-news`, without either
   taking a marker argument. Neither form reads the other's field, so a
   wrapper carrying the program's name as an argument is not the
   program. Every token additionally requires a namespace PID greater
   than 1, so the namespace-init td-jail stage, which runs as `td-jail`
   and carries the entry path after `--launch`, cannot substitute for
   any of them. The x32 record must carry a distinct child pid. Only
   that complete variant enables kernel audit and raises its backlog;
   every other td-vmm proof boot passes `audit=0`, because the compiled
   but nominally disabled audit subsystem can still print unconditional
   seccomp-kill records if it is initialized. The audio capture
   physical-input boot and ordinary application filters retain flags
   zero. The audit variant reserves an 8 MiB kernel log, disables printk
   rate limiting, and keeps notice-level audit records in that ring
   while suppressing them on the emulated serial console. Warnings
   remain visible. To keep audit overhead out of the audio check,
   the audit variant repeats the complete real input workload and five-minute soak
   with the host-silent audio backend; the preceding audit-off
   physical-input boot remains the waveform authority. A root-only
   helper queues distinct begin and end seccomp records through the same
   kernel audit path, and the unit waits for the end record after the
   workload. The parser therefore sees every earlier queued record
   before accepting the interval. It admits at most 32 MiB of rendered
   `dmesg`, 4,096 audit records, and 4,096 bytes per line. A `/dev/kmsg`
   overrun or a drain that reaches that byte ceiling becomes an explicit
   refused incomplete-record marker. It also rejects audit
   loss/suppression anywhere in the bounded snapshot, including a direct
   loss notice printed before the asynchronously queued begin record,
   plus malformed records, a uid other than 1000, and every
   syscall/action class the compiled filter does not refuse. The target
   kernel enables i386 execution for the development policy
   (`applications/jail.md`), which admits ordinary i386 code, and so the
   standalone probe below can prove the kill; x32 stays off. The
   unchanged outer filter kills a non-x86-64 audit architecture before
   examining syscall numbers. The standalone kernel probe requires i386
   exit(0) to work before filtering and to die with SIGSYS afterward.
   Its exact root-owned executable's i386-exit kill, like its x32-write
   kill, is excluded from Firefox evidence only with the fixed human
   UID, distinct child PID, exact ABI, syscall, signal and action.
   Firefox's own compatibility-ABI records remain refused rather than
   interpreted against an incomplete syscall roster. Linux omits
   `SECCOMP_RET_DATA` from the audit action, so the C helper proves each
   exact returned errno while this parser proves the logged action
   class. All 19 expected records must appear, including three records
   for ioctl and the x32 kill; only the helper's behavioral check
   distinguishes the three ioctl arguments. Denials the compiled filter
   makes later for Firefox may appear; any other denial cannot pass.

Plus negative tests: omitting `NO_NEW_PRIVS` must make installation fail,
and a corrupted-jump or wrong-length program must be refused before
`seccomp(2)`. A build host that inherited no-new-privileges but no filter may
skip only that impossible negative leg. If it already has a seccomp filter,
the probe validates the bounded artifact but skips host behavior: filters
stack and the outer policy could change any result. The td-vmm invocation passes
no allowance, requires both states to begin at zero, and always runs the exact
behavior checks on the target kernel.

## Per-application allowlists

The standard program is a deny list because td controls neither Firefox nor the
runtime's glibc. Neither reason holds for `mail`, `news` and `web`, td's own
browser (td-web/DESIGN.md §3): td builds each program in those three packages,
statically, against the imported glibc, so the syscalls it can make are a
property of bytes td has read. Each therefore gets an allowlist program in place
of the standard one, selected by stage 1 from the authenticated name and the
`static-runtime` output, and carried to stage 2 as a closed word it
cannot widen. `web` runs as its own service account rather than the
login user; the selection reads neither. Host mode keeps the standard
program, because there the binary is whatever the host built against the
host's libc. So does any other application, and a package of any of
those names on any other runtime. A fourth static application on that
runtime is a decision, not a silent default, which a recipe test holds,
and a compiled program beyond those `unsafe/td-jail.md` names is an
amendment there.

An allowlist answers `ENOSYS` for what it lacks, as a kernel without the call
does, so that a program reports what failed. It keeps the arch and x32 kills. It
allows `socket` only for `AF_UNIX`, since these programs reach the
network through the fetch service's socket. Its `socketpair` and `clone`
rules are the workspace program's and the standard program's.
`setsockopt` is `SOL_SOCKET` with `SO_RCVTIMEO` or `SO_SNDTIMEO`, which
td-ui's Wayland stream and the fetch client need, and `ENOPROTOOPT` for
the rest, `SO_ATTACH_FILTER` among them. And its `ioctl` is an allowlist
too. All three permit `FIONBIO`. Only the installed static web browser
with a verified render mount also permits the ten native driver ioctls
listed below. All other requests return `ENOTTY`. The others they
name are behind something these jails lack or an option td never asks
for: `TCGETS`, `TCSETSF` and `TIOCSPGRP`, in `tcgetattr`, td-secret's
PIN terminal and `tcsetpgrp`, need the terminal none of these packages
has a grant for; `FIONREAD`, `SIOCGIFCONF` and the other `SIOCGIF*`
requests are glibc's resolver and interface helpers, which no td program
calls. The site launcher uses its pidfd only for termination
and never asks for `PIDFD_GET_INFO`.

The web wrapper must run as the ledger account with exactly its primary
group, GID 978 for keys and GID 983 for rendering. The package requests `devices=dri` for `/app/bin/td-web`
on `static-runtime-1`. Stage 1 binds only the selected amdgpu render node
if eligible. Stage 2 accepts `--web-render-node dri/renderDN` only for
the web filter with this entry, application cgroup, no terminal, no
runtime aliases and no loader path. It verifies the exact mount and no
graphics sysfs or GL tree. Independently, the installed web and Firefox
launches carry `--live-keys`, which makes stage 2 receive security keys
("Security keys while a browser runs"). The word requires one of the two
entries, its filter and an application cgroup; the web launch works with
software rendering too. Only for rendering add DRM VERSION, GEM_CLOSE, PRIME_HANDLE_TO_FD
and AMDGPU GEM_CREATE, GEM_MMAP, CTX, CS, INFO, GEM_VA and WAIT_CS to
the ioctl allowlist. No PRIME import or KMS request is included. A site
worker starts with its channel alone and installs the computation-only
filter before handling any untrusted input.

**How the lists are derived, and how to do it again.** Tests cannot
supply a list: they reach what they exercise, and what they miss would
fail for a person. So the list starts from the realized binaries in each
package, plus the td-jail binary whose stage 2 stays in the jail as PID
1 under the same program, and takes every number they can issue from
their disassembly: the last immediate written to `eax` before each
`syscall` instruction, and the argument at each call to a wrapper that
takes the number (`syscall`, `__syscall_cancel`). Rust calls libc
through the GOT, so a scan must read each slot's target: a static-PIE
binary fills its slots from `R_X86_64_RELATIVE` relocations at load, so
the target is the relocation's addend, and a non-PIE static one
(td-secret and td-jail are) holds it in the slot's own bytes. A scan
that does neither misses every `syscall()` site in the standard library,
`statx` among them. A symbol's name can mislead too: the linker folds
identical functions, so `UnixStream::set_read_timeout` and
`TcpStream::set_read_timeout` are one address, and a caller read off one
name looks unreachable. `td-jail`'s `sys.rs` passes its numbers through
one wrapper, so its calls after the filter are read from the source.

Two things are then done by hand. `restart_syscall` is added, since the
kernel issues it after a signal interrupts a sleep and no binary names
it. And what linked code contains but only an option td never sets can
reach is left out, because a call the program never makes is one an
attacker in the jail has and it does not need: through `Command` or
`posix_spawn`, `setsid`, `setpgid`, `getpgid`, `chroot`, the `setuid`
family, `setgroups` and the `sched_set*` calls, a thread's priority
protection, `sched_get_priority_max` and `_min`, and the resolver,
`bind` and `sendmmsg`. Only the web launcher below needs `close_range`
and the two pidfd operations. td-web's `Ctrl+O` reaches `Command`
only where a td-pdf-view sits beside its program file, which
td's image never places (td-pdf/DESIGN.md §8.5). The web package
does run td-open for an explicit Firefox handoff (td-web/DESIGN.md §7).
It uses the same spawn, wait and local bus calls as News. Linked code
an ordinary path might reach stays,
whether or not a test reached it: `pause` is how std parks a thread that
loses a race to exit; `waitid` is how glibc reaps a spawn whose exec
failed, so refusing it fails nothing at the time and leaks a zombie
against the jail's pid limit, for a missing `password_command` or
browser; and `uname`, `sysinfo`, `getgroups`, `sched_getparam` and
`sched_getscheduler` are reads behind glibc calls not all traced to an
option. Narrowing those would trade a call nothing misuses for a program
that fails for a person. The vDSO adds nothing of its own: the fallbacks
of `clock_gettime` and `getrandom`, the two vDSO-backed functions these
binaries hold, are numbers already listed. The shared list is what all
three packages and td-jail's stage 2 reach. The mail list adds what
td-mail and td-secret reach and td-news and td-open do not; and all
three add td-kv's `fdatasync`, td-web for its profile (td-web/DESIGN.md
§6, "The profile"). Its profile reaches td-kv's calls as td-news's
cache does (`openat`,
`flock`, `read`, `write`, `lseek`, `fdatasync`, `fsync`,
`ftruncate`, `rename`, `unlink`, `mkdir`, `statx`), and its render
and fetch threads (`clone`, glibc having tried `clone3`), each thread's
malloc arena (`mmap`, `mprotect`, `madvise`), its decoders and the
unwinding that catches a rendering's panic reach only listed calls, and
the site launcher adds its five argument rules below. Its saves
into a granted Downloads (td-web/DESIGN.md §5, "Saving") read the
mount table and create, write and sync an unnamed file (`openat`,
`read`, `write`, `fsync`, `statx`). Only web adds `linkat` (265),
with source directory AT_FDCWD and flags AT_SYMLINK_FOLLOW, to give
that file its first name via its /proc/self/fd link, and `fstatfs` (138),
which reads the free space that a save and site storage leave: it takes
a descriptor the jail already holds and changes nothing. For `linkat`
seccomp checks
the low 32 bits of both int arguments. It cannot prove the source
path or directory identity. The caller pins these and only the
browser's mounts are reachable. The site's inner filter still refuses
linkat. td-charset, which decodes
its pages' legacy encodings, is no_std and does no I/O: its decoders
call nothing, and td-web's decoded strings come from the allocator its
threads already use, so it adds no number.

**What proves it.** The interpreter holds each program to exactly its
list across the whole table, and to its argument rules. The realized C
probe installs each exported program through witnesses: `getppid` and
`FIONREAD` on a socket succeed on any kernel without the filter, so
their refusal can only be the filter's, `memfd_create` tells mail's
program from the others, and `fdatasync` on no descriptor answers
`EBADF` under each, as any kernel does. Only web admits a read-write
shutdown, a flags-zero filter install, a process descriptor for the
probe itself, a SIGKILL request on an invalid descriptor and marking
higher descriptors close-on-exec. A null source path witnesses web's
linkat rule with EFAULT and the zero-flags variant is refused. The probe uses a null filter and
invalid sockets or process descriptors for the kernel's `EFAULT` and
`EBADF` witnesses. Every program refuses nearby argument combinations. It starts a thread under each. The td-vmm leg runs that on the
target kernel with no allowance for inherited confinement, as part of
`TD-JAIL-SECCOMP-PROBE-OK`; `td-jail-test` also runs it, and skips it as
it does the standard program's when its build is already confined. A
boot then checks that each application's own stage 2 holds its filter's
name, by `--probe-application-filter`, before it may print
`TD-MAIL-RUNNING`, `TD-NEWS-RUNNING` or `TD-WEB-RUNNING` (asked as
`tda65540`, whose cgroup holds td-web's jail), because an application on
the standard program runs as well as ever and nothing else would notice.
`pdf`, td-pdf-view, runs on the standard program until a list is derived
from its realized binary; its boot asks the same probe, as `tda65541`, for
`standard` before it prints `TD-PDF-RUNNING`.
That reads what stage 2 was told; that stage 2 installs what it was told
is the launch path's unit test and its one call. Whether a list is
sufficient is established by running under it: the boot starts all three
applications, and the deriving review ran the crates' end-to-end tests
under the exported programs with the realized binaries, and the realized
td-web, which has none, in a headless compositor through a fetch
service.

**What no oracle establishes is that the lists still fit.** A list goes
stale when what the binaries can call changes: a change to the Rust
toolchain or the Debian root's glibc, and more often an ordinary change
to a program in those packages or a crate they link, such as td-mail,
td-news, td-open, td-secret, td-web, td-ui, td-fs, td-kv, td-html,
td-css, td-dom, td-layout, td-charset, td-png, td-jpeg, td-url or
td-fetch-client. Each new reach for an operating-system facility is a
question for this section: `std::fs::hard_link`,
`File::set_times`, `UnixListener`, td-pty's PTY and td-ui's
`Connection::waker` datagram pair are all off these lists today.
Deriving them again is the reviewer's to do; a number gone missing fails
as `ENOSYS` in that program, not as a wider jail, and only on the path
that reaches it.

This does not reduce what the allowed calls can reach: a kernel bug in
`read`, `mmap` or a Unix socket is reachable here as anywhere. It
removes the rest: over two hundred calls and the whole `ioctl` space,
for the three programs that parse the most untrusted mail, news and web
pages.

**td-web's content processes.** The [site launcher](../td-web-content/DESIGN.md)
uses the same browser executable and jail as the parent, with no
nested namespace. Its Unix stream pair, read and write timeouts,
`execve`, `prlimit64`, `prctl`, procfs checks, `wait4` and sleep use
the shared list. Only web admits these five additional operations,
with all other argument combinations returning `ENOSYS`:

- `shutdown` (48) only with SHUT_RDWR for stream teardown.
- `seccomp` (317) only with SECCOMP_SET_MODE_FILTER and flags zero
  to install a stricter program on the sole startup thread.
- `pidfd_send_signal` (424) only with SIGKILL, null siginfo (both
  words) and flags zero to end a child that ignores EOF.
- `pidfd_open` (434) only for a positive pid above 1 and flags zero.
  The launcher gets the pid from its own Child. The filter cannot
  prove ownership. The launcher permits termination only through a
  process descriptor confirmed by a fresh handshake on the pair.
- `close_range` (436) only for 3 through UINT_MAX with
  CLOSE_RANGE_CLOEXEC to preserve the spawn error pipe until exec.

The parent disables dumping before spawn. Before admitting page input
the child checks the equal hard and soft address-space limits, a
single task, exactly the stream on descriptors 0, 1 and 2, a zero
personality and no-new-privileges. It disables dumping and stacks
the computation filter, inherited by every later thread. The
intersection admits read on 0, write on 1, private anonymous memory
without PROT_EXEC, thread creation with fixed flags, thread-local
runtime setup, futex, realtime and monotonic clocks and sleep,
getrandom, tgkill within the thread group and exit. It refuses every
path, socket operation and descriptor transfer, process creation and
exec, prlimit64, prctl, seccomp and both pidfd calls. The exact list
and real-child tests are in the launcher design and [its syscall
record](../unsafe/td-web-content.md). The outer program still
refuses plain nanosleep. The linked libc uses clock_nanosleep.

## Firefox's nested sandbox

Firefox runs under the one standard deny filter; there is no
`BROWSER_FILTER`, a second reviewed profile permitting namespace
syscalls while still blocking ptrace, perf, bpf and the ioctls so that
Firefox could build its nested sandbox. Upstream flatpak denies
`clone(CLONE_NEWUSER)`, Firefox detects this and runs its content
sandbox in fallback mode, and td matches upstream and inherits a decade
of ecosystem testing.

The security argument for allowing it is real — a nested user namespace
grants capabilities only relative to itself, the host root and store are
absent, and stacked filters cannot be removed — but it is also a
per-app relaxation of the sandbox for the single most-attacked program on
the image, which is precisely where a relaxation is most expensive.

**This is not a free choice between two equally complete outcomes.**
Filters *compose* — a nested filter can only narrow — so whichever
profile td picks, Firefox's own sandbox must still INSTALL. Its content
processes call `seccomp(2)` and `prctl(PR_SET_SECCOMP)` (allowed above,
and that is why), and under the deny profile they additionally call
`clone(CLONE_NEWUSER)` and get `EPERM`. What "match upstream" actually
buys is Firefox's *fallback* content sandbox rather than none; what it
costs is the namespace layer of that sandbox. So the honest statement of
the choice is **"Firefox's content sandbox at full strength, or at
fallback strength"** — not "one filter or two", and never "Firefox's
sandbox on or off". A configuration in which Firefox's inner sandbox
fails to install at all is a bug under either profile, and the proof
must say so: otherwise "Firefox runs" is compatible with Firefox having
quietly disabled its own defences inside td's jail, which nothing else
here would detect.

Inside the exact pinned Firefox 154.0 deploy, the stock Flatpak sandbox
(`NoNewPrivs: 1`, seccomp mode 2 with one filter) refuses an
unprivileged user namespace with `EPERM`. Firefox prints
`CanCreateUserNamespace() clone() failure: EPERM`, continues running,
and installs its own seccomp filters with thread synchronization in its
child processes. Its `about:support` report says Seccomp-BPF and
seccomp thread synchronization are true, user namespaces are false,
content and media plugin sandboxing are true, and both the configured
and effective content sandbox levels are 6: denying a nested user
namespace does not disable Firefox's content seccomp sandbox.

`applications/testing.md`'s oracle holds that: the shipped GUI browser
opens the ordinary HTTPS fixture under td-jail, Firefox's own support
provider reports the selected fallback, and the same privileged snapshot
requires a distinct nested seccomp filter in every live required child
role. This combines the global Linux support-page facts with per-process
kernel evidence instead of pretending `about:support` exposes a
per-class level that it does not.

## The `workspace` kind

The third launch kind, beside an application launch and
`applications/host-mode.md#what-it-is`'s host launch, runs an agent's
tools rather than a package (td-agent/DESIGN.md §8). It is selected only
by the exact

```text
td-jail --workspace LAUNCHER-PID SPEC [ARG...]
```

under the exact `td-jail` argv[0], never inferred. On a development host
any nonzero identity may launch it; wherever the product configuration
is installed, td's, only a ledger account may, as the initial user
namespace knows it. Its uid must be in the sandbox and workspace range
(98304 through 163839) and held by a `sandbox` or `workspace` row of the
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
path=/td/store/...-td-util/bin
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
scratch policy word and runtime/native word. Only development may
request persistent scratch: exactly four `scratch` source lines after
`home`, mapped in order to `/tmp`, `/var/tmp`, `/dev/shm` and `/run`.
Sources pass the same directory, overlap, mount-identity and
pseudo-filesystem admission as other grants and must be caller-owned
mode 1777 directories. The harness keeps their parent private and
outside all grants. They replace the fresh tmpfs scratch mounts; there
is no tmpfs capacity claim for their disk-backed contents. `/dev/shm`
remains noexec; the other scratch paths permit execution. Stage 2
validates flags and writability, allowing existing files. The optional
host system link in `/run` is created if absent and refreshed when the
host generation changes; an existing nonsymlink is refused. Unrelated
runtime files remain.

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
getpid and exit. The fixture uses only Rust and the native Rust linker.
Interpreter tests cover both denial tables and ABI dispatch, including
x32, without depending on host kernel defaults.

`runtime`, which may follow the profile, `entry` and `home` appear
once; `program` (with `entry`, at most four)
and `alias` (at most 64) and `path` (at most 16) repeat, as do
`worktree`, `checkout`, `repository`, `read` and `write`, at most 32 of
these in all; keys appear in that order. Admission is
`applications/jail.md`'s filesystem-grant source checks with the kind's
own departures:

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
  the runtime store's `current` as an application launch holds it
  (`applications/updates.md#flathub-applications`, "What a launch
  holds"), retrying three times while a collection races it, binds that
  generation's tree, and keeps the lock through stage 1's descriptor
  sweep until the instance ends; with no `current` it refuses, naming
  the declared applications that install the runtime from td-software,
  or saying that none does yet. A workspace installs no runtime. With a
  runtime, no path directory or alias source may lie in `/usr`, `/lib`
  or `/lib64`, which inside the jail would be the runtime's, and stage 2
  refuses them again. Its confinement is weaker than an application's:
  the runtime's code runs under the workspace kind's seccomp filter (the
  development profile where that applies), as the caller: the sandbox's
  account for td-sandbox or the conversation's ledger account for a
  confined td-agent workspace on td, and the caller on a development
  host. Reviews use their leased ledger accounts on td and name no
  runtime. The runtime has the workspace's grants (its writable
  worktrees, shares or views, its network and the host-local sockets
  that reaches), and not behind the application kind's D-Bus, portal or
  Wayland boundaries. td's own glibc programs in the workspace can load
  the runtime's code too (the loader boundary below), so such a
  workspace is no host for td's control plane (TRUST.md, "Trust zones"),
  and td-builder refuses there, as on any system whose os-release says
  td and that has a `/usr` (td-agent/DESIGN.md §8, Runtime); `cargo` run
  outside td-builder is not refused.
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
  involved, so nothing of `applications/packages.md`'s identity reaches
  the instance.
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
  view answers refuses the launch. Every view joins the directories'
  admission: any two overlapping, by source or by target, any overlap
  with the reserved trees, or one that is or contains the human's home,
  which stands for the caller's here, refuses the launch. A listed view
  whose target is reserved is left out with one line on stderr. With no
  manifest the account has none.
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
  readonly mounts or split off their locked child mounts. The chain adds
  at most 1024 mounts, a protected file must be its owner's to write (so
  a write to it fails for the read-only mount alone), and a plan's paths
  take at most 384 KiB of stage 2's argv. When the spec names a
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
  noexec (`unsafe/td-authd.md`), which stage 2 would refuse as an executable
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
`/usr/lib64`, the application kind's loader aliases. The read-only root
recreates td's `/bin` symlinks with `sh` and `bash` pointing to
`/usr/bin/bash` and `curl` to `/usr/bin/curl`. Stage 2 checks all three
links and requires ordinary executable files in the held runtime's own
`bin` directory. It omits td's `awk`, `diff`, `find`, `fold`, `sha512sum` and
`stat` links so workspace scripts keep
resolving those names through the runtime's `/usr/bin`.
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
member that is not a regular file, or one already named `libgcc_s.so.1`.
td's glibc searches `/lib` by default, so a program whose `PT_INTERP` is
`/lib64/ld-linux-x86-64.so.2` runs with td's loader and finds its glibc
sonames there with no cache; the host's loader files are left out of
`/etc`, and a host `/run` or `/etc` link into `/lib` or `/lib64` is not
recreated. td's own programs are unaffected: their interpreter and
`RUNPATH` name the same files in the store. A server host's `/lib64` and
`/lib/x86_64-linux-gnu` name `/run/native-glibc` (td-forge/DEVBOXES.md,
"Foreign glibc programs"), which a jail's fresh `/run` lacks, so in a `native`
workspace there they dangle, devbox or not, unless a workload
given persistent scratch makes that name in its own `/run`, which grants
it nothing td's store loader did not. Without persistent scratch,
`/run` holds only a store-based host's `current-system` link, to its
resolved target when that lies in a bound tree. `/etc` is a tmpfs
holding synthesized account, group, host, hostname and NSS files, the
account the caller's identity with the spec's home, and a compiled
allowlist of host entries, a link among them pointing where it resolves
when that is in a bound tree (the dynamic loader's cache and
configuration, certificates, `gitconfig`, `localtime`, `os-release`,
`terminfo` and similar), bound read-only and `noexec`. Workspaces exclude
the host's `/etc/profile` so login shells keep the workspace environment
and skip the host's console greeting. With a runtime,
the loader's `ld.so.cache`, `ld.so.conf` and `ld.so.conf.d` come from
the runtime's `usr/etc` instead, each present one a direct file or
directory bound read-only, `nosuid,nodev,noexec`, as an application's
runtime entries are, and the host's are absent, so the runtime's
programs find its libraries through its cache. No `LD_LIBRARY_PATH` is
set. The loader boundary: td's own programs on the workspace's `PATH`
are static or linked against td's imported Debian glibc, and nothing
requires one to carry a `RUNPATH` covering every library it needs
(`builder/src/build_root.rs`'s `check_output` only refuses an
interpreter or `RUNPATH` outside the store, and only for build-root
outputs). That glibc keeps Debian's compiled-in `/usr` paths, so in a
runtime workspace a td process's library search after its `RUNPATH` (the
runtime's `ld.so.cache`, then default directories that `/lib` and `/usr`
now name in the runtime), its gconv modules
(`/usr/lib/x86_64-linux-gnu/gconv`) and its locale data
(`/usr/lib/locale`) resolve into the Flathub runtime, as does whatever
it loads or `dlopen`s by name that its `RUNPATH` does not hold (glibc's
own `dlopen` of `libgcc_s.so.1` among them, unless the process already
has it loaded): a td process there can load Flathub code built against
another glibc. This is stated, not prevented. There is no `/home` but
the admitted directories, no `/sys`, no cgroup hierarchy, and no host Wayland,
bus, audio, fetch, tty or runtime directory. Stage 2 reads all of it
back before confinement: the exact names of the root, of every directory
between it and an admitted tree, and of `/run`, `/etc` and
`/opt/workspace`; with a runtime, the `/lib` and `/lib64` links,
`/usr`'s flags and a refused write to it, no mount below `/usr` or at
`/lib` or `/lib64`, and each loader entry again selected from `/usr/etc`
and required to be that file at `/etc`; with `native-glibc`, `/lib` a
directory with no mount at or below it holding exactly the links derived
again inside from the compiled store paths, each to its planned file,
`/lib64` the link to it, and no loader entry in `/etc`; every program's
flags; every mount row below every directory; each repository's chain
links, derived again inside from the fixed names and the read-only
`worktrees/` and required to be exactly the plan's in path and mode,
only `objects/` and each linked worktree's directory writable, and a
worktree's only its `.git`; each link as the one mount at its path,
mounted on the link or top it lies in, `nosuid,nodev,noexec`, of its
kind, and read-only or writable as planned, proved by a write that fails
with `EROFS` or succeeds; that a repository holds no mount but its
chain's; and that no mount exists the plan did not make.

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
existing system closure. Discovery is bounded to 64 PATH directories
(only absolute directories supply aliases), 4096 entries per outside
directory and 64 aliases. More than 64 PATH directories omits alias
discovery; excess directory entries and aliases are omitted, and
directory-entry errors skipped, without disabling launches. The
first-match check conservatively uses executable mode bits: an earlier
file the caller cannot execute can cause an alias to be omitted.
Ordinary private scripts and links to executables outside the system
closure remain unavailable. This preserves a user's `~/.local/bin/cc ->
gcc` just like any other admitted command alias; the jail does not
choose compiler fallbacks.

An isolated instance isolates the network, with loopback up. Development
keeps the host network namespace and does not change loopback flags. Both keep
`applications/jail.md`'s user, mount, PID and UTS namespaces, but maps
the caller to itself rather than to uid 1000, so a worktree keeps its
owner and git's ownership check reads it as outside. The isolated
profile's seccomp program is a second compiled one, identical to the
standard filter except for its socket rules: `socket(AF_UNIX, ...)` is
refused with `EPERM` and `socketpair(2)` is admitted for `AF_UNIX` with
`SOCK_STREAM` or `SOCK_SEQPACKET` alone, the type compared with
`SOCK_NONBLOCK` and `SOCK_CLOEXEC` masked off. A network namespace does
not separate pathname Unix sockets, so without that refusal a socket a
host service publishes in a worktree or shared directory would be a way
out, and a datagram pair could address one with `sendto`; a connected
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
profile, or with a runtime td's `/bin` and then `/usr/bin`), `TERM=dumb`
and `TMPDIR=/tmp`. When the assembled root contains
`/etc/ssl/certs/ca-certificates.crt`, the entry also gets
`SSL_CERT_FILE` naming that bundle and `SSL_CERT_DIR=/etc/ssl/certs`. It
starts in the first worktree, else in the home. td-jail creates no
cgroup and sets no data limit. An instance starts in its launcher's
cgroup with whatever limit it inherits, and says so with one named diagnostic,
`workspace-memory-task-and-cpu-caps=unenforced`.

Only a ledger sandbox with a development profile (online or offline)
and no Flathub runtime gets a writable `/run/td-builder-join` in its
private root. Stage 1 binds just the pinned file
`/sys/fs/cgroup/td-workload-UID/builders/cgroup.procs` belonging to
the launching account. Stage 2 verifies a single cgroup2 mount with
that root and `rw,nosuid,nodev,noexec` before entry. This exposes
neither a directory nor any controller settings. It is cooperative
scheduling. Any process there can move itself or another visible
process in its delegation, including the interactive client, into
`builders`. No file to move back is exposed. Both leaves stay inside
the delegation that account deletion drains. The file is absent from
agent workspaces, host profiles and application jails.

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

---
