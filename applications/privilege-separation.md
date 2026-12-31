# Privilege separation and the threat model

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

| component | uid | why |
|---|---|---|
| `td-svc` | root | the supervisor |
| `td-seatd` | root, oneshot, and the `[seat-watch]` daemon (`td-seatd watch`) | assigns `/dev/fb0`, the DRM card it selects when present, its eligible amdgpu render node, and `/dev/input/event*`, at boot and, through `watch`, each event node that appears later; makes human `/run/user/1000`, compositor `/run/td-compositor/1000`, audio `/run/td-audio` and voice `/run/td-voice`; assigns `/dev/snd/pcmC*D*p` playback, `/dev/snd/pcmC*D*c` capture and `/dev/snd/controlC*` card control nodes to `audio`, at boot, at each audio start and, through `watch`, each that appears later. On the T14s Gen 4 type 21F9 the watcher also applies the fixed [sysfs power policy](../KERNEL-POWER.md) |
| `td-compositor` | 993 (`tdc1000`) | owns display/input devices and the private root authority endpoint |
| `td-busd` | 992 (`tdb1000`) | protected runtime and explicit kernel-UID admission |
| `td-portal` | 991 (`tdp1000`) | owns the credential store and reads the chooser's read-only home and Downloads views |
| `td-jail` (stage 0/1) | 1000 | fully unprivileged — resolve, register, unshare. It writes only under `~/.td/app` (`applications/packages.md#writable-state-stays-in-the-home-directory`), where `td-firstboot` may already have placed a first configuration as the user's own files; packages are read-only store paths (`applications/packages.md#where-packages-live`) |
| `td-authd` | root | fixed human terminal and task-manager launcher |
| `td-jail` | 1000 | it *is* the boundary; it holds nothing |
| `td-audio` | **`audio`** | `applications/audio.md#the-daemon-and-its-account` — dedicated audio uid. The separate voice socket accepts only the compositor uid for microphone prompts and voice memos |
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
the credential store and has a read-only mapped Downloads grant while
Firefox holds it. For td-web's chooser it also has a read-only mapped
home view. A compromised portal can read private files through it,
including dot-files, except under top-level dot-directories masked at
boot. The portal itself excludes every dot-name at every depth and
passes only chosen regular files as read-only descriptors to td-web
(`applications/portals.md`, "Caller authentication").

Firefox runs under external service UID 65536, and td's own browser,
`web` (td-web/DESIGN.md §3), under 65540, `tda65540`. Each is the
workload account ledger's application row of its name, which firstboot
seeds with these carried rows; no passwd or group entry names an
application account, or a sandbox's or workspace's (`tdw<uid>`), and
td-login resolves either form from the ledger alone. The source-built
mail and news applications run as `tda65537` and `tda65538`, inside
td-jail, each with its own private home, runtime, cgroup and fetch service.
Claude Code's 65539 remains reserved
(`applications/updates.md#flathub-applications`). The declarations name
each installed application and the ledger its account. A Flathub
application the image does not carry a row for gets one when td-software
first installs it: td-authd has td-firstboot allocate the lowest free
application uid past the carried block (from 66560) and prepare its
home, cgroup and runtime directory (td-authd/DESIGN.md, "Workload
account ledger"); its removal keeps the row. Root-configured units
invoke `td-authd application-start`, which checks the enrolled account
reservation and this policy, then uses td-login's checked credential
drop. Every application uses `exec-service-as` and its application
session cgroup. No caller may choose an executable or UID through that
operation. There is no public launch listener; the launcher card starts
the declared unit through the compositor's typed request.

The jail maps each external UID to 1000 inside its private namespace.
The broker checks AUTH EXTERNAL against that kernel mapping and permits
registration only for the immutable name and exact grants assigned to the
external UID. The human UID cannot register an application. An unconfined human
connection has no application identity. An application UID outside a
registered jail has registration authority without a portal app identity.
Lineage still fixes the instance. All application homes and runtimes are
separate from the human's UID domain.

For applications assigned service UIDs, firstboot migrates legacy state
into mode-0700 `/var/lib/td/applications/APP_UID`, creates the
corresponding service runtime and cgroup, and removes the old
application directory. At each launch td-authd publishes, for the
account's rows of the root-only workload grant table, idmapped views of
the human's directories below `/var/lib/td/grant-views/APP_UID` and
lists them in the account's manifest; the table seeds Firefox's and
mail's writable Downloads, and each of mail and news's own
human-editable configuration directory (td-authd/DESIGN.md, "Workload
grant table"). These idmapped mounts preserve mode-0600 files and map
new writes back to human ownership. They are nosuid,nodev,noexec; they
grant no other human directory. Jail resolution binds only the views the
manifest lists, verifies their exact source mount identity, which it
derives from the mount covering the human's home and the directory's
path below it, and rejects nested mounts outside that listed source or
aliases to protected state. The portal retains its separate read-only
mapped Downloads view. It also has one writable view per file handler:
`/var/td-portal-files/1000/Opened` of Firefox's private mode-0700
`Opened` directory under Firefox's application home, and, once the
image declares td-pdf-view (`pdf`), `/var/td-portal-files/1000/Opened-pdf`
of its own, each mapping its application's UID/GID to the portal's:
what the portal writes there is that application's on disk, which it
reads through its read-only `~/Opened` grant at `/home/td/Opened`, and
no human or other application identity can read it (td-authd/DESIGN.md,
"Portal handoff"). A compromised portal can therefore write each
handler's `Opened` and call each handler's intake, as it can Firefox's.
Grant preparation and jail
admission resolve the primary UID 1000 through the same bounded,
root-owned account database reader, deriving `/var/home/NAME` from its
validated name and canonical home. This lookup changes no application
assignment or grant; its exact admission rules are in
`td-authd/DESIGN.md`.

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
side channels, resource exhaustion, or the profile-data persistence in
`applications/packages.md`.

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
(`applications/portals.md`), so a URL is an egress channel and its query
string is the payload. Upstream has the same shape and this is recorded
rather than fixed: closing it means either prompting for every URI —
which trains the click-through
`applications/privilege-separation.md#elevation`'s threat table exists
to avoid — or refusing an application the one thing users most expect it
to do. What the claim list must not do is imply a network boundary that
`.OpenURI` walks around.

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
running its tools through the workspace kind (`applications/jail.md`);
td-software by request 22, under the same checks but from `/` as the
task manager is, with the compositor's control socket named in its
environment (td-software/DESIGN.md); and td-mixer, the sound panel
(`applications/audio.md#the-daemon-and-its-account`), by request 30, the
task manager's shape: no argument, the display alone added, from `/`. It
is an ordinary controller of td-audio's socket, which admits the human's
uid as one already, so its SOUND card and the bar's audio field add ways
to start, not a new reach.
Request 35 opens `/bin/td-mixer --recorder` from the verified home.
The focused human process can ask the compositor for a memo. The local
seat must explicitly start recording and release the clip
(td-compositor/DESIGN.md, “Sound Recorder”).
Request 34 launches `/bin/td-settings` without arguments from the
verified account home under the same checks. Optional services use
the account's own worker controls and gain no elevation.

## Elevation

**Not part of the application layer**, and specified here because this is
where the question was decided. `td-authd` is a system component; whoever
owns `td-svc` and `td-compositor` builds it. Applications are among its
*non*-users deliberately, and precisely: **LAUNCHING** one changes no
machine state, which is the claim that matters here: it is what keeps
the prompt rare, and rarity is most of what makes consent mean anything
(`applications/privilege-separation.md#elevation`'s own fatigue row).
**INSTALLING OR UPDATING** one writes a system location, and when the
deferred tier of
`applications/updates.md#system-updates-and-the-applications-inside-them`
arrives it arrives as an enumerated operation in the table below, beside
`deploy-publish`: an application update IS a deployment, and deployments
are already in the table.

Ordinary elevation requires **protected consent without an account
password** (`AGENTS.md` principle 7). Changes to unlock credentials and
recovery policy additionally require fresh hardware-backed PIN verification
under [td-install/ENCRYPTION.md](../td-install/ENCRYPTION.md), and for login
keys under [td-login/TOKEN-LOGIN.md](../td-login/TOKEN-LOGIN.md). A password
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

### The prerequisite, without which none of it works

The compositor runs at dedicated UID 993, the portal at UID 991, the
broker at UID 992 and applications at distinct assigned external UIDs.
The root authority pins the compositor's kernel sender over its private
channel. Unprivileged human-UID processes cannot ptrace that service or
read its input/display devices. Presented request binding and
token-mediated consent remain prerequisites for elevation.

> **`td-compositor` must NOT share a uid with anything an application can
> become.** That means per-app UIDs
> (`applications/privilege-separation.md`) *and* the compositor at its
> own uid. A hard prerequisite, not a refinement: elevation must not
> ship before it.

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

### Device ownership and secure-path prerequisites

1. **Display and input belong to the compositor.** `td-seatd` assigns mode-0600
   `/dev/fb0`, the DRM card it selects when the machine has one, and
   `/dev/input/event*` to UID/GID 993, and its `watch` daemon gives each
   event node that appears later the same assignment
   (td-compositor/DESIGN.md, "Input hotplug"); a late node is root-owned
   until then. The human identity has no supplementary membership in the
   compositor group. The selected amdgpu render node alone can go to
   root and group 983, mode 0660, for the paired compositor service,
   native graphical launches and their descendants, and qualifying
   Firefox and td-web browser launches
   (`applications/hardware-rendering.md`, "The render-node grant").
   A required boot probe runs as UID 1000 without it, verifies the
   assigned metadata, and requires `EACCES` when opening each node. Missing
   devices or an unexpectedly successful open fail the probe and deployment
   health. The boot oracle separately requires
   `TD-COMPOSITOR-DEVICES-PRIVATE`. This requires no `EVIOCGRAB`;
   processes at the compositor's own UID are inside the same trust
   boundary.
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

One entry is a genuine conflict inside this document.
**`applications/accessibility.md` deliberately specifies synthetic input
injection** on the private compositor socket so an agent can drive the
desktop; if that can reach a prompt, the prompt authenticates a program.
So **injected events are tagged at their source and are never accepted
as consent** — the prompt reads only events the compositor took from
evdev. Stated the useful way round: *the agent may operate the machine,
and may not authorise a change to it.*

### Shape

```
requester ──request──▶ td-authd (root)
                          │  identity from SO_PEERCRED + lineage (`applications/bus.md`),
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

### Six properties, each load-bearing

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
2. **Identity comes from the kernel** — `SO_PEERCRED` plus
   `applications/bus.md`'s lineage walk, `Unknown` denied. A rogue
   application cannot present itself as another *process*, because the
   pid is the kernel's answer rather than its own. The stock broker also
   binds the application name to the external UID and immutable grants,
   so another application cannot supply a different name for the prompt.
   A compromised launcher retains its own application's identity; it
   gains no different assignment.
3. **Consent is bound to the request, and binding is not just hashing.**
   One operation, one requester, one argument set, once. No remembered
   answers, no "don't ask again", no grace window. Hashing an argument
   does not bind the object it names — a requester can swap a symlink
   between approval and use — so security-relevant objects are **opened
   before the prompt and carried as pinned descriptors**, the prompt
   displays their canonical resolved meaning, and the operation acts on
   the descriptor rather than re-resolving the path. **A descriptor pins
   an INODE and not its contents**: a regular file stays writable
   through any other descriptor, and a directory fd says nothing at all
   about what is under it, so a requester could still change what it got
   approved for between the prompt and the operation. What closes it is that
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

### What proves a human is present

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
`applications/updates.md#the-credential-manager`; keyboard consent
cannot replace that assertion. Disk/session unlock and protector changes
follow `td-install/ENCRYPTION.md`.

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
covers evdev, while security keys accept commands over hidraw. Both installed browsers have
direct USB FIDO access. This permits concurrent opens and commands on keys
plugged in while one runs, including keys used for td authentication. System
credential workers serialize with one another through a root-private advisory lock.
Use a separate key for td authentication and connect it only when needed
if browser access to that key is undesirable ("Using a website passkey
in Firefox").

**Current credential consent is specified in
`applications/updates.md#the-credential-manager`.** Physical selection,
immutable presentation and a token assertion mediate credential writes,
enrollment and release. The broader operation vocabulary here remains a
target; the compositor's Enter confirmation is live for
`deploy-rollback`, `set-hostname` and `deploy-publish`, the elevations
production performs. The kernel carries USB PCI xHCI, generic HID, USB
HID and hidraw. The root-only worker implements the narrow CTAP HID
transport described in `td-secret/DESIGN.md`; it does not grant consent.
USB keyboard interfaces follow the compositor's seat-assigned roster, at
startup and through hotplug, including the separate OTP interface of a
composite token, which secure attention never selects or confirms with
(`td-compositor/DESIGN.md`, "Physical secure attention"). Physical input
hardware remains trusted; keyboard events never prove a FIDO assertion.

### The v1 operations

It says what the first operations are and why. Time management shares
the protected settings queue and has its own `manage-time` grant, as
extra volumes have `manage-volumes` and raw disk writes `replace-media`.
The protocol, encodings and write rules are in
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
| `replace-media` | `td-disks write` queues a typed settings request that names one waiting write by its ID; the menu's `H` selects it | the removable disk's name, size, model, serial number and present contents, from root's own record | `/bin/td-disks approve-write ID`, which lets the root child that holds the disk write the requester's image over it once |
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
(`td-update/ADMIN.md`, "The attention menu's U"). The first counted key
press after the prompt is on glass decides: Enter at least 500 ms after
presentation, with no Ctrl, Alt or Super held, approves; any other key,
or an Enter inside those 500 ms, ends the request as Escape does. Only a
fresh physical press from a keyboard secure attention reads counts; a
press before the prompt is on glass, a key held from before it, a repeat
and any injected input never approve; modifiers alone and the brightness
keys are not counted, every other key is. Presses are taken in the order
they are read, except that another keyboard's key other than Enter,
stamped before an approving Enter and read before the commit (or a login
step's successor), still ends the request (`td-compositor/DESIGN.md`,
"Elevation consent"). A queued request's retries are bounded by its
intake's backoff.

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
letter ends the request. That exclusion carries weight: a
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
reboot: the hostname intake and the update queue (`td-authd/DESIGN.md`,
"Elevation operations").
`deploy-rollback` has no requester and needs none.

**Principal table.** Before any prompt, td-authd consults a root-owned,
immutable file in the deployment image, `/etc/td-elevation.tsv`, mode
0444 like `/etc/td-principals.tsv`. A missing, malformed or unreadable
table, or no row granting the operation to the session owner and, for a
queued request, to its requester, refuses with a named diagnostic
(property 4). Its v1 row is "UID 1000 may perform every v1 operation":
`deploy-rollback`, `set-hostname`, `deploy-publish` (update
installation), `manage-time`, `enroll-admin-key`, `manage-volumes`,
`replace-publisher`, `admin-update` and `replace-media`. Each authorizes
one reviewed setting or, for `admin-update`, one fixed admin service job
and, for `replace-media`, one image over the shown removable disk, never
arbitrary root execution; `td-time/DESIGN.md` defines clock and RTC
policy and `td-disks/DESIGN.md` which volumes mount. A machine with
other rows builds them into its own image; no user's home or setting
adds one.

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

**Update installation and login-key disclosures take Enter.** `I`
selects a queued update, `deploy-publish` in the principal table, and
Enter on the fully presented prompt, under Consent's first-key rule,
installs it (`td-compositor/DESIGN.md`, "Elevation consent"). The
login-key disclosures, enrollment's and the one-key and remove-every-key
removal disclosures (`td-login/TOKEN-LOGIN.md`), take the same Enter on
the operation's first step. The live medium's whole-disk
installation, which `I` selects on a live boot, keeps its own fresh
Enter: it runs on the live medium, before any installed principal
exists, so there is no principal table to consult.

### Threats a consent dialog invites

| threat | answer |
|---|---|
| **Prompt fatigue** — a rogue app requests repeatedly until the user approves to stop it | Rate-limit every intake a requester can queue on, with a durable backoff and a denial count ("The v1 operations", Backoff); and above all keep the legitimate prompt RARE, which is why application launch never routes through it |
| **Confused timing** — a request fired as the user reaches to approve another | Requests QUEUE rather than stack, the prompt names the requester, and a new request cannot replace a displayed one. A prompt appears only after the person's own reserved combination and letter, and the 500 ms settle discards an Enter already in flight; a reflex Enter after that approves ("The v1 operations", Consent) |
| **Fake prompt to train the habit** | An imitation cannot receive the keystroke while the real prompt holds input, and the real prompt opens only from the reserved combination. A habit of pressing Enter is not answered: approval is Enter by choice ("The v1 operations", Consent). NOT answered by "a touch goes to the token regardless of what is on screen" — that same fact is the hidraw race above |
| **Input-focus theft** | Exclusive input for the prompt's lifetime; no client receives those events at all |
| **Elevate-a-shell** | Structurally impossible — no operation returns a process, and the table is enumerated |
| **Replay of a captured approval** | The assertion covers requester, operation, pinned arguments and a nonce, **length-prefixed rather than concatenated** (or `("a","bc")` and `("ab","c")` collide), and the nonce is consumed before the operation starts |
| **The requester lies about what it is** | It never says which PROCESS it is — that is `SO_PEERCRED` plus lineage. It does say which APPLICATION, and `applications/bus.md` binds that name to the assigned external UID and immutable grants. An escaped app is not "promoted to `Unconfined`": under `applications/portals.md`'s own definition an escapee is still a descendant of a live registered stage-2 pid and resolves `Jailed` — the filter denies `unshare`, `setns` and `clone(CLONE_NEWUSER)`, and killing PID 1 of a pid namespace kills the namespace. The exposure is the id, not the lineage |
| **Walk-up attacker at an unlocked session** | **Out of scope by decision.** A password model would resist it and this one does not; that is the accepted trade. A screen lock is where to address it, and it belongs to the session rather than to elevation |
| **Prompt spam from an unidentifiable requester** | **Partly unanswerable as specified.** Rate-limiting assumes a stable requester identity, and `Unconfined` code can fork a fresh process per request. Rate-limit the jailed case per app id; for `Unconfined` the limit can only be global, which degrades into denying elevation to everyone while an attacker spams. The v1 intakes are already global: each queues one request at a time and keeps one backoff for the whole intake, whoever asks |

The session lock the walk-up row calls for is specified, as a target, in
`td-login/TOKEN-LOGIN.md`.

### What this design excludes and costs

**Deliberately NOT in this design**: a `sudo`-equivalent running an
arbitrary command; remembered or timed authority; per-application
allow-lists that pre-approve anything; auto-elevation by signature or
path; account-password recovery; and a policy language — the operation
table is code, reviewed as code. Hardware PIN and recovery policy belong to
`td-install/ENCRYPTION.md` and, for login keys, `td-login/TOKEN-LOGIN.md`;
the application-secret policy remains in
`applications/updates.md#the-credential-manager`.

**Cost, honestly.** The credential operation adds a root authority, typed
request intake and hardware transport to the trust surface. It grants only
the credential operation specified in
`applications/updates.md#the-credential-manager`; broader elevation
remains unimplemented and supplies no account-password prompt.

### Administration today, and retiring the escape hatch

**What administers a td machine today.** No td-login front end can
raise privilege: `creds::may_switch` refuses a caller that is not root
in all four uid columns (`td-login/threat-model/privilege-drop.md`), so
each is a root-only privilege drop, and there is no `su`. Root-run
boot-health probes, thirteen `/etc/bootsuccess` legs, the
`TD-LOGIN-RUN-OK` one among them, and the network self-test drop to the
primary account through `exec-primary`. Root has no login at all: its
password field is `!`, which every td-login path refuses, and neither
SSH form admits root (`td-login/TOKEN-LOGIN.md`, "SSH"). Root runs only
what td-svc and the image start as root.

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

Administration is the session owner's consent operations:
`deploy-rollback` returns the machine to its previous deployment,
`set-hostname` renames it, and `deploy-publish` installs a locally built
update. Each is one enumerated operation that root performs after its
Enter, and none raises privilege beyond it ("The v1 operations"). When
consent is unavailable, recovery is the automatic rollback or physical
access ("The v1 operations", Recovery). The server profile
(`server-x86-64`, td-svc/DESIGN.md §10, "Profiles") runs no td-authd and
offers none of these operations: it is administered by building a new
image and replacing the machine, and its unattended recovery is that
same automatic rollback. Its SSH login is the unprivileged primary
account, with the keys its persistent volume was provisioned with and,
in the ordinary form, the account's own.

**Retiring the escape hatch.** There is no `su` applet or `/bin/su`
link, root's password field is `!`, the SSH server denies root, and
td-init has no console shell: each failure fails the boot (above).
Boot-health probes run as root under td-svc and need no root login.
Probes that drop to the primary account run through `td-login
exec-primary -- /bin/sh -c '…'` (`td-login/threat-model/environment.md`): the
environment holds only the five identity variables, the working
directory is `/`, and `SHELL` is the account's shell. A recipe unit
test, `every_primary_probe_reads_only_what_it_assigns_or_its_identity`,
holds each such probe body to reading only `HOME`, `USER`, `LOGNAME`,
`PATH` or a variable a bare top-level statement of the body assigned
first, flags any read of `$SHELL`, and fails any body using a shell
construct it does not model, a nested shell among them unless it is
handed exactly `-c` and a literal script that expands nothing and
passes the same scan. The refusal evidence, `TD-ROOT-SSH-REFUSED` and
`TD-SU-ABSENT`, is in the stock-image `/etc/bootsuccess` run under the
autotest token, which `native-boot-system` and `native-install-system`
drive; `td-login/threat-model/real-image-proof.md` states each marker's
conditions. The root key the refusal fixture seeds
(`stage_root_ssh_refusal_fixture` in `native_boot.rs`, and
`td-install-vm-test`'s `seed_system_autotest` for an installed volume)
stays in the persistent authorization file as that evidence. Nothing
else uses it; a later test that needs root in the guest uses a
root-owned fixture unit in the test-only system image, as
`native-login-system` does, whose fixture likewise finds a root key it
appends refused in both forms. The stock image has no root login at all.

**The rollback window.** Root login is never re-enabled on a deployment
that locks root, and that is the whole of the claim. While an older
deployment that does not lock root is `previous`, rolling back to it,
by `deploy-rollback` or by the automatic rollback, restores what it
carried: root's empty shadow field and `PermitRootLogin
prohibit-password`, so any root key in the persistent
`/var/lib/td/ssh/authorized_keys` admits root over SSH again; td-init's
console rescue shells; and, from a deployment that still has `/bin/su`,
that applet, with which the automatically logged-in console account
becomes root with no key at all. The window closes when a second
publish of a root-locking deployment displaces that `previous`, so a
machine updated from such a deployment publishes again promptly.
Operators remove root keys from that file before upgrading; afterwards
no td deployment lets anyone edit it, and only physical access can
("Recovery" above). At every boot firstboot reports how many keys the
file holds and warns on the console while it holds any.

Login-key enrollment, addition and removal are admitted from the
attention screen's `K` (`td-login/TOKEN-LOGIN.md`).
