# Signed-release and trusted-main remote administration

Each designated admin SSH key authorizes two fixed update paths. `update`
acquires a release under the machine's separately provisioned publisher
policy; `update-from-source` builds and installs `main` from
`https://github.com/timmydo/td.git`. Both reboot after successful installation
unless `--no-reboot` was requested. Neither needs a further physical consent
prompt. Download failures never select the source path automatically. The
primary account can request the same two jobs on the machine itself,
approving each on secure attention ("Local consent"), and the attention
menu's `U` starts trusted main's without a prompt ("The attention menu's
U").

Whoever controls a trusted release key can authorize bytes for that policy's
profile; a signed source commit is the publisher's assertion, not a proof of
reproducibility or Git ancestry. The source path separately trusts upstream
main over HTTPS and adds no commit-signature claim. Neither path admits a
caller-selected source, command or deployment pathname.

This is an explicit alternative to the local checkout's per-deployment
secure-attention approval, not a remembered approval from that path. The
local `td-update build` and consent-bound developer installation remain
available for arbitrary local source. The remote interface never accepts a
repository, revision, build command, deployment pathname or privileged shell.

## Initial key enrollment

For server installation media, raw disks and VHDs, supply one to 64
Ed25519 public keys, one per line, with `./build-server-image --admin-key
FILE`. The ISO carries this list for review and enrollment by its local
disk installer. The raw and VHD image builder writes it as guest root to
`/var/lib/td-admin/authorized_keys`. A key can also be explicitly granted
primary login or forge operator access. Loss of that key exposes all
of its roles. The primary
account's provision and instance metadata authorize ordinary login only.
Use `ssh td-admin@HOST update-from-source --no-reboot` to stage a new
server deployment, `status` to follow it and `reboot` to activate it.

On the installed primary account, run `td-admin enroll-key KEY.pub` with
one plain Ed25519 public key. This queues a settings request through the
existing UID-1000 intake. Press Ctrl+Alt+Escape, then H, verify the full
public key and its grant, and confirm the presented prompt. The new
`enroll-admin-key` elevation-table operation grants this initial enrollment
to the primary account. The fixed root helper validates the key with the
installed ssh-keygen and publishes the root-owned, mode-0644 key file.
There is no private-key upload and no SSH restart is needed.

Enrollment is initial-only: an existing key file, including an empty or
invalid one, refuses replacement. The helper serializes enrollment and
atomically creates the destination without replacing it. It cannot be used
as a key-rotation or recovery shortcut. Physical access to trusted recovery
media remains the recovery path for a lost administrator key. The admin
SSH command vocabulary cannot enroll or replace keys.

## Interface and identities

`ssh td-admin@HOST update` submits a job and returns its ID immediately.
`update --no-reboot` installs without rebooting.
`update-from-source [--no-reboot | --when-idle]` explicitly selects a local
source build; `--when-idle` is for a forge ("Restart when idle"). `rollback [--no-reboot]`
restores the exact current/previous selector pair through td-boot and also
reboots by default; a changed pair refuses inside the boot transaction. `status` returns the latest
job's state (or `status ID` a retained job); `logs [ID]` returns the last 64 KiB of its build log,
both printed with terminal controls replaced for a UTF-8 terminal (a carriage
return becomes a newline, or is dropped before one); `cancel` requests
cancellation before installation; `reboot` requests orderly reboot when no
admin update is active. Repeated updates while a job runs return its status
and do not change its recorded reboot choice. A lost submission reply is
resolved with `status`, not an assumed failure.

The dedicated account is UID/GID 986, home `/var/lib/td-admin`, shell
`/bin/td-admin`. Its non-password marker in `/etc/passwd` cannot authenticate through
td-login. td-sshd accepts only Ed25519 public-key authentication, from the
root-owned `/var/lib/td-admin/authorized_keys`. Its Match block forces
`/bin/td-admin ssh` and disables PTYs; td-sshd has no forwarding or user
startup files to disable. The shell accepts that exact `-c` invocation and parses
`SSH_ORIGINAL_COMMAND` as the fixed command vocabulary; it never evaluates
shell syntax. Another executable and extra arguments cannot bypass it, and
td-sshd refuses a subsystem request from every account.
This explicitly remains available in both login-key policy forms. Root SSH
stays disabled and the primary account's ordinary keys confer no admin grant;
its sessions can only read job status and logs (below).

The system service's socket is `/run/td-admin/control`, root:986 mode 0660,
inside root:986 mode 0710 `/run/td-admin`. The immutable account table gives
no other account membership in this group. Directory and socket permissions
are the authority boundary: the dedicated SSH process and root can connect;
the primary account and the builder cannot. Possession or deliberate
transfer of a connected descriptor is delegation of this administrative
capability. It is not a per-command cryptographic assertion.

A second, read-only socket serves the primary account:
`/run/td-admin-status/status`, root:1000 mode 0660 inside root:1000 mode
0750 `/run/td-admin-status`. GID 1000 is that account's private group:
no other account and no confined workload holds it on the host, and a
jailed application's in-namespace 1000 is a different host identity.
Everything that runs as the primary account can read it, including its
SSH sessions and td-agent's unconfined workspace (WORKLOADS.md). Root
owns both, so the account cannot widen their modes. The service answers
`status [JOB]` and `logs [JOB]` there exactly as on the control socket
and refuses every other command, valid or not; it starts nothing,
cancels nothing and reboots nothing. Run as any account but root or UID
986, `td-admin status` and `td-admin logs` use this socket. Its own
listener thread starts after the control socket is bound; a status
socket that cannot be created or started is reported on the service's
stderr and never withholds updates or rollback; a failed accept is
reported and retried a second later. One status reader is answered at
a time, under the control socket's two-second per-read bounds, so a
slow reader delays only other status readers.

`td-admin` is an argv-zero dispatch of the installed `td-update` executable.
No internal root or builder verb is exposed by the SSH parser. Neither
executable is setuid. The root service is a `stop=leaf` td-svc daemon, so its
requested stops drain its children. On an unexpected leader exit, the new
leader drains every helper subgroup before accepting commands.

## Local consent

Run as any account but root or UID 986, `td-admin update [--no-reboot]`
and `td-admin update-from-source [--no-reboot]` do not dial the control
socket. They queue `admin-update WORDS`, exactly those command words, on
td-authd's settings intake (`td-authd request-hostname`) and wait for its
outcome. Ctrl+Alt+Escape, then H, presents consent tag 46: a signed
release or trusted main, the requester, and whether it restarts. The
distinct `admin-update` elevation-table grant, given to the primary
account, admits it; the ordinary presented Enter, cancellation, requester
liveness and backoff rules apply (`td-authd/DESIGN.md`, "Local admin
updates"). Its `status` and `logs` use the read-only status socket
("Interface and identities"); `cancel`, `rollback` and `reboot` still
dial the control socket and are refused by its permissions.

After commit, root runs `/bin/td-admin submit` with those words. That
root-only internal verb admits only the four update requests, which the
SSH parser never accepts as `submit`. Root reaches the socket, so the
job is then the job an SSH request starts: the same fetch and ancestry
rule, build identity, release verification, installation and reboot
choice. `submit` succeeds only when the service answers with a
`queued` job of exactly the approved kind and reboot choice (normally
the one it just started; an identical job still queued answers the
same), and prints nothing. While another job runs the service answers with that job's
status and starts nothing, so `submit` fails: the person is never told
an approved job started when a different one, with its own reboot
choice, is the one running.

The approval authorizes one job submission, not a commit or a release:
like the SSH caller, the person cannot see which main or which signed
release the job will fetch. This path needs neither an enrolled admin
key nor td-sshd, and grants no SSH key anything.

It submits only. The control socket stays root:986: the primary
account follows the job with `td-admin status` and `td-admin logs`
through its read-only status socket ("Interface and identities"), but
cannot cancel it; an approved job that restarts will restart once it
installs. A failed job
installs nothing and requests no reboot. A failed or timed-out
submission is not proof that nothing started: the request may already
have reached the service. Rollback has its own local consent
(`deploy-rollback`, B).

## The attention menu's U

`U: UPDATE FROM TRUSTED MAIN`, the secure attention menu's first row,
starts `update-from-source --no-reboot` with no prompt: one fresh
physical `U`, read under the menu's rules, is the whole consent. It is
principle 7's fourth exception (`AGENTS.md`), made because the job is
the one the admin SSH key may start unprompted, it restarts nothing, and
only a person at the machine's own keyboard can press it: no program, SSH
session or workload of the primary account reaches the attention screen.

The compositor counts `U` only half a second after the menu is on
glass, with no Ctrl, Alt or Super held, then sends td-authd request
`2e 00`. Root refuses it while the session is unprepared, being cleaned
up, or running any operation, inspection or earlier `U` submission
(`ae 01`), and on a live boot or unless the elevation table
grants the session owner `admin-update` (`ae 02`), the same grant tag 46
needs. While a suspend is pending or a failed revocation restarts the
machine, root refuses the request outright, as it does every slot
request. Admitted, it runs `/bin/td-admin submit update-from-source
--no-reboot` beside the operation slot, and `2e 01` reports its end:
`ae 04` when `submit` succeeded, so the service queued exactly that job,
`ae 03` when it failed, timed out or could not start. The screen says
`UPDATE FROM MAIN STARTED`, `UPDATE NOT SUBMITTED` with `TD-ADMIN STATUS
SAYS WHAT RUNS`, the busy notice or the elevation table's refusal
(`td-authd/DESIGN.md`, "Elevation operations"). As for "Local consent",
a failed or timed-out submission is not proof that nothing started, and
while another job runs (an SSH job, say) `submit` fails without starting
one.

What it can do: fetch upstream main under the fast-forward rule, build it
as UID 985 and install it as the next boot's deployment, as any trusted
main job does; the running system and its selectors' rollback are
untouched until the person restarts. It cannot pick a source, revision
or reboot, and while another job runs it starts nothing. A security
key's keyboard is excluded from the attention screen, and any letter,
digit, `-` or space the menu does not bind ends that lifetime unchosen,
so a password such a key types past a failed exclusion reaches no later
`u`; only one whose first character is `u`, arriving after the half
second, could start this job.

## The bar's records

The desktop's status bar says what an update is doing and when one waits
for a restart (`td-compositor/DESIGN.md`, "UPDATE"). The compositor is
UID 993 and reaches neither socket. The service keeps two records for it
in `/run/td-update-status`, root:993 mode 0750, each root:993 mode 0640
and replaced by rename, as td-netd's status is. GID 993 is the
compositor's private group: nothing else but root reads them. They
start, cancel and reboot nothing, and name no commit, log or text of a
job. Both are exactly 65 bytes, and `/run` is empty after a boot.

- `job` is `STEP START REBOOT BEAT` and a newline: the step padded to 15
  columns, the machine's uptime in seconds when the job was queued as 20
  digits, `reboot` or `stay` padded to six, and a 20-digit counter. The
  steps are `queued`, `fetching`, `downloading`, `verifying`, `building`,
  `installing`, `rolling-back`, `restarting` and `rolled-back` (a restart
  requested after an update or a rollback), `failed`, `rollback-failed`
  and `reboot-failed`. The counter moves every 15 seconds while a job
  runs and not otherwise. The file goes when a job ends well or is
  cancelled; a failure stays until the next job or the next boot. An
  update that waits for the forge ("Restart when idle") has not ended: it
  stays `installing` and the counter moves. `ready` follows when that
  restart is cancelled. The wait has no step of its own, since an image
  with a forge has no desktop to show it.
- `ready` is the ID of an installed deployment that awaits its first
  boot, and a newline. It is written only when the `current` selector
  names another deployment than `/run/td-deployment` and td-boot's
  attempt record for it still has every attempt. A deployment rolled back
  to has booted well and has no attempt record, so it is never ready.
  The service works this out when it starts and after every job, and
  root's `td-update apply-operation` after a locally approved
  installation. No last job's text enters into it: an update found still
  waiting after a boot of the older system is ready.

A rollback through the attention menu writes neither, and a newer
installation moves the selector before `ready` can follow. The reader
therefore also requires that `current` names the ID.

A service that restarts in the same boot turns the step of a job it cut
off into `failed` or `rollback-failed`, and says so in the job's log. An
interrupted installation did install if `ready` names the deployment in
the job's status, not that of an earlier update still waiting, and then
leaves no `job`. A job is cancelled only when its status says that this
ended it: a cancellation asked for after another failure hides nothing.
A failed job's reason is also the last line of its log.
A record that cannot be written is reported on the service's stderr and
costs only the bar's words, never a job, and nothing is written where
the directory is not as above.

No record counts finished steps, because the service knows no count; if
the build ever reports one to it as two bounded numbers, `job` can carry
them as two more fixed fields, never as text taken from the log.

## Release policy and download boundary

The desktop image bundles the official public root (epoch 2, no expiry,
SHA-256 `08f59be2c8edcc7b0d2e91305b726784cd326a41e663c2ec47984d95b40d801e`)
and `https://releases.tdlinux.org`. At service startup, after draining old
workers, td-admin initializes policy for the running image's
`VARIANT_ID` only if the entire
`/var/lib/td-admin/releases` path is absent. It verifies the bundled root
through the installed td-release, without a network request. Trust comes
from the installed image, not from a key downloaded beside an update.
No private signing key is bundled. Existing policy, including a partial,
invalid or custom one, is never replaced. An initialization error is reported
without withholding the source-update or rollback service.

For a new standard or forge server disk, pass both
`--publisher-url URL --publisher-root FILE` to `./build-server-image`.
The composing host uses td-net's offline `release init` with the disk's
profile and the operator's public root. The disk gets the resulting
private policy directory and HTTPS endpoint. Its replay history starts
fresh. Neither a host cache nor a release used for composition supplies
that history. Startup leaves this policy in place.

On a machine with a trusted root console, initial setup can also use

```text
td-admin configure-release URL ROOT_DOCUMENT PROFILE
```

Both on-machine paths serialize with the root-owned enrollment lease,
prepare a mode-0700 `.releases-initial` directory beside the destination,
and publish it only
after successful initialization and endpoint persistence. Interrupted staging
may be reclaimed under that lease; an existing destination is never reclaimed.
The completed `/var/lib/td-admin/releases` is root:root mode 0700. The
installed `/bin/td-release init` initializes `state`; `endpoint` holds the
fixed repository URL. The root document is public metadata selected
out of band; no private signing key goes onto the machine. The profile is
`system-x86-64`, `server-x86-64` or `forge-server-x86-64`. Name the running
image's own: the command does not compare them. An existing policy
directory refuses replacement, including a partial failed setup; trusted recovery must inspect
and remove an incomplete initial setup before retrying. This operation is
not available to the remote admin key or ordinary session. Hosting and
publisher-key rotation follow `net/RELEASES.md`; the SSH caller cannot change
trust, repository, profile or version floors.

A source-only td-admin predating downloadable releases interprets SSH
`update` as a trusted-main source build. With an already enrolled admin key,
that command can install a main revision containing this bootstrap; its first
boot initializes the publisher, and subsequent `update` requests download
images. A transitional client where `update` already means download must use
`update-from-source` explicitly if it lacks usable publisher policy. Very old
systems without td-admin or an enrolled admin key require local installation
or key enrollment first. This migration still depends on the old image being
able to build current main; it is not a remote trust-bypass command.

An unconfigured `update`, or one without a valid available release, fails
and names `td-admin update-from-source` (preserving `--no-reboot`) as an
explicit alternative. Status and logs retain the failure. There is no
silent build, downgrade, expired-metadata override or reboot after refusal.

The root service drains the build cgroup, gives UID 985 a public snapshot
of its trusted state, and runs the installed downloader under that identity.
The worker retains verified objects in
`/var/lib/td-admin-build/release-cache`; its completed candidate is always
`/var/lib/td-admin-build/download`. It cannot write the privileged replay
state. A failed job may retain verified cache objects for the next request. The
cache retains at most two GiB of object payload bytes, evicting least recently
used objects under its lease; metadata and installation staging are separate.
The root download helper reads and validates the root-private deployment ID
in `/run/td-deployment` before switching identity, and passes that ID to the
worker. The downloader seeds missing requested chunks from that deployment
under the read-only volume's `td/deployments` directory.
This is the running image, independent of selectors changed by an earlier
`--no-reboot` update. Its bytes are untrusted cache candidates checked against
the new signed index, never an alternate release authorization.

After draining the worker, including failure or cancellation, root runs the
installed metadata learner over its fixed `release-state.metadata` evidence.
It authenticates signatures and transitions, never copies worker counters,
and persists learned revocations/floors even without payloads. Retained
evidence is learned before a retry replaces the worker snapshot, including
a retry after service restart. Invalid/incomplete evidence is ignored;
protected-state or persistence errors prevent further work. Expired signed
observations can raise floors but cannot authorize installation.

After successful acquisition and metadata learning, the service runs the
installed offline verifier over that fixed candidate using root's own
policy state. The verifier authenticates root rotations, signatures,
the signed expiry policy, profile, monotonic versions, the manifest and every complete
payload; only its bounded `COMMIT DEPLOYMENT_ID` receipt is authoritative.
The source-build worker's receipt is not used by this path. The existing
root-private installer then pins, copies and rehashes exactly that deployment
before entering td-boot's serialized transaction. No downloaded executable
runs as a verifier or installer. Replay state advances independently of boot
selectors; cancellation, installation failure and local rollback do not reset
it. Non-expiring roots impose no clock deadline on admission and require no
publisher renewal. Legacy expiring policy is checked at admission; neither
policy disables an installed current or previous deployment.

Release sequences and the source path's Git ancestry are separate histories.
An explicit switch between delivery paths can select different commits;
there is no claim of global commit ordering across that operator choice.

## Source and build boundary

The source builder warms and builds the running image's profile and
requires its build receipt to name that same profile. The server ships
the same administration service and dedicated build identity as the desktop.
The opt-in forge, builder and mail servers build `forge-server-x86-64`,
`builder-server-x86-64` and `mail-server-x86-64`. Each accepts only its
own profile's source build receipt. All skip automatic publisher bootstrap.
The builder and mail servers have no release profile and need
`update-from-source`.
A forge can use signed updates when its disk was composed with a
publisher. Without one it needs `update-from-source` too. An installed
server has no console login, and SSH cannot run `configure-release`.

The explicit `update-from-source` path owns `/var/lib/td-admin/repository.git`. It fetches exactly
`refs/heads/main` from the compiled HTTPS URL, records its full commit ID,
and requires it to descend from the last accepted commit. A rewritten or
rewound branch refuses; there is no force flag. Git uses no ambient
configuration, hooks, templates, replacement objects, submodule recursion
or lazy fetching. The repository is readable by the builder but writable
only by root. A job keeps its selected commit even if upstream advances.

The service runs the installed builder entry point through td-login's
existing `exec-service-as` credential switch as `td-admin-build`, UID/GID
985, with its own mode-0700 home `/var/lib/td-admin-build`. The account has
`!td-service` and `/bin/false` and admits no SSH or human login. It checks out
the selected commit into a fresh private clone, verifies HEAD, then uses
td-update's normal source build and deployment assembly. No source code is
executed as root; source-built control-plane programs remain host control
plane under TRUST.md's build model.

Each job deletes the previous checkout, and with it every tool that job
compiled. A later job could not tell a kept tool from one an earlier job
altered, and keeping one would save little: the tools' inputs change
between most updates, and a job compiles its builder and evaluator
together once (td-update/DESIGN.md, "Build command"), and the evaluator
again only to fetch sources it lacks.

The account's home does keep downloaded sources, which each build checks
against its own pins, and the recipe output cache (BUILD-CACHE.md), whose
outputs are keyed by their declared inputs. That cache is as trustworthy
as the trusted-main commits this account has built: its files are the
account's own.

That build takes its compiler grant from a check host of the
`td-admin-build` account (td-update/DESIGN.md, "Build command"), up to two
GiB per CPU and uncoordinated with the human's own checks. Since only
one job runs, the builder can borrow spare tokens without setting any
aside for a second check under this account. It verifies both UID 985
and the build cgroup for this exception. The host memory reserve and
pressure checks still apply (CHECKS.md, "Image build parallelism").
The host runs inside the build group and is drained with it after
every job. Its runtime
directory is `/run/user/985/td-builder` where that exists and otherwise
`td-builder-985` under `/dev/shm` or `/tmp`. A directory of that name that
another account owns fails the build closed rather than sharing it.

Every helper waits on a pipe start gate. The parent places its PID in the
owned subgroup before releasing the gate; EOF refuses execution, and the
helper verifies its membership. The builder uses
`/sys/fs/cgroup/system/td-admin/build`, root Git uses the sibling `git`,
and installation, rollback and reboot use `operation`. Before reuse and
at service startup all relevant groups are killed and drained. After a
helper completes or is cancelled, its direct child is killed and reaped
before the final descendant drain, preventing a late join or fork.
Build output is accepted only after that drain. The builder has no delegated writable host cgroup. A group
that cannot be drained refuses installation. Cancellation supervises both Git and build helpers and kills their owned
groups, never a command-line match. A stalled fetch remains cancellable.
Requested service replacement also drains the full td-svc leaf. The separate identity and empty group
prevent an earlier build from modifying a later build's source or output.

Only a bounded receipt under that worker's deployment directory is accepted.
The existing td-update installation mechanism pins the source, copies the
fixed manifest and three payloads into root-private staging, validates their
digests, and invokes td-boot's serialized on-volume publication. It checks
the result against the exact manifest digest. It does not run an installer
from the newly built source or accept a path from the SSH requester.

The mechanism removes the deployments nothing can boot any more
(`td-install/DESIGN.md` "Retiring old deployments"). The installation's
output goes to the job's log, so `td-admin logs` shows a line for each,
`td-boot: removed old deployment ID (N MiB)`, one for each left in place
with the reason, and why an installation failed. `td-admin status` is
unchanged: a cleanup that fails does not fail the job.

## Job lifetime

Root persists a monotonically increasing job ID, status and logs under
`/var/lib/td-admin`. Status publication writes, syncs and renames a file,
then syncs its directory. Queuing is recorded before execution. Each status
records the selected commit, deployment when known, and reboot choice.
Only one job runs. SSH and terminal lifetimes do not own it.
Each new job removes the status and log of all but the last 50 jobs
(`KEPT_JOBS`, weeks of daily updates); asking for an older one says so. A
job's number is one above both the recorded sequence and the highest number
in the job folder, so a lost sequence reuses none and stops nothing.

Cancellation and the transition to installation are serialized under one
lock. Cancellation before that transition prevents publication; afterward
it is refused and the operation must finish; a restart that waits can still
be given up ("Restart when idle"). A failed fetch, build,
validation or publication never requests reboot. Successful installation
requests `/bin/td-svc reboot` unless suppressed; the supervisor owns ordered
shutdown. A failure to request reboot does not undo an installed deployment.

A service or machine restart never automatically retries an interrupted
job. Status retains the previous report and explicitly says it is no longer
running. An installation interrupted after publication but before its
receipt remains uncertain; the boot transaction's recovery rules apply.
A later explicit update is a new request. The admin job lock is independent
of td-boot's writer lock, which serializes this path against local developer
installation and rollback.

A source build embeds its selected commit into the deployment. A release
publisher must prepare the same boot metadata before signing if it wants the
boot display to identify that revision; the signed index alone does not
rewrite image contents. Once such a deployment boots, `BUILD_ID` in `/etc/os-release` is the full commit, whose
short form the startup menu's label shows (`td-install/DESIGN.md`, "Installed
startup menu"). `--no-reboot` therefore leaves the running system reporting the
commit it booted from until the next boot. A rollback reports the commit of the
deployment it restores, or none if that deployment predates this.

## Restart when idle

A restart of the forge cuts off the checks that its builders run, and a
full one takes about an hour. `update-from-source --when-idle` installs
like `--no-reboot` and then restarts once the forge has no full check
running, at the latest two hours after the installation. That limit is
fixed. Until the installation nothing is held back, so an update that
fails or is cancelled changes nothing. While it waits the job is active and
its status is `installed, restarts when no full check runs`:

- `reboot` restarts at once;
- `cancel` gives the restart up. The system stays installed and starts at
  the next boot;
- another update or rollback gets this job's status and starts nothing.

The last of `reboot` and `cancel` counts until the restart is decided,
which is within a second. Only the admin SSH key may ask for it: neither
local consent nor the attention menu's `U` offers it. A machine whose image
is not `forge-server-x86-64` refuses the option before a job starts.

Root and the forge tell each other this in two small files. Neither is
kept across a boot.

- `/run/td-restart/state`, root:980 mode 0640 in root:980 mode 0750
  `/run/td-restart`, holds `waiting JOB TIME` or `restarting JOB TIME` and a
  line feed. TIME is in seconds after the boot (`/proc/uptime`), so setting
  the clock moves nothing: the limit, or the moment of the request. Root
  writes `restarting` before each reboot that this service requests, whatever
  asked for it, and removes the file when the supervisor refuses it, when
  the wait is given up and when the service starts. If root cannot write
  it, an ordered reboot still goes ahead, but a wait fails with the system
  installed.
- `/run/td-forge/idle`, the forge account's, holds `idle JOB` and a line
  feed while no full check runs and nothing is on its way to a mirror. It
  is a hint. Root opens it without following a link and without waiting,
  and takes it only from a regular file of UID 980 that is at most 30
  seconds old, not of the future, and has exactly these bytes with this
  job's number. Anything else means that a check or a send runs.

So the forge can choose when, within the two hours, a restart comes that
the administrator has already ordered. It cannot cause one, prevent one or
put it off beyond the limit, and builders and agents gain nothing. If the
forge is gone, the restart comes at the limit. If this service ends
meanwhile, the next one does not restart by itself ("Job lifetime"); if
none starts, the forge ignores the file ten minutes after its time. What
the forge does with the file says td-forge/DESIGN.md, "A restart for an
update".

Root also shows the forge how far the last update is, for the agents and
people who ask it (td-forge/DESIGN.md, "What an agent may read"):

- `/run/td-restart/update`, of the same owner, group and mode as `state`,
  holds `JOB WORD COMMIT` and a line feed. COMMIT is the full object id of
  the commit that the job builds or installs, or `-` while or where it has
  none. WORD is one of these:
  - `queued`, `fetching`, `building`, `installing`, `rolling-back`;
  - `installed` and `rolled-back`: the system is in place, and runs now or
    from the next boot;
  - `waiting`: it is installed and waits for the running check, as above;
  - `restarting`: a reboot was requested;
  - `failed`: nothing was installed, or it is uncertain;
  - `restart-failed`: the system is installed, and what came after that
    failed;
  - `interrupted`: the service ended before the installation did;
  - `unknown`: a status that root has no word for.

Root writes it whole at each step of a job and when the service starts. It
holds no error, address, path or log: these stay with `status` and `logs`.
Failing to write it is said in the service's log and withholds nothing.
A machine that is no forge has neither file.

The wait does not hold the enrollment lease. When its end finds another
administrative step holding it, the restart waits up to five minutes for
that and then fails with the system installed.

## Installed-machine oracle

`td-recipe-eval native-admin-update /absolute/path/to/td-vmm` exercises the installed service, its
restricted SSH command, unprivileged downloader, root-owned replay state,
publication and reboot on a disposable desktop VM. The ordinary primary
account hosts an untrusted loopback repository using a target-built fixture;
only its ephemeral, separately provisioned admin SSH key grants update
authority. Expiry, truncated HTTP/resumption, root rotation/rollback refusal and
failed-boot rollback are required assertions. After the second update the
volume must hold only its deployment and the one before, and the job's log
must name the first as removed. It also runs the public mode's
own SSH line once, from the guest's shell. Before that exercise, while
nothing serves its release, the primary account's own path runs. The
oracle checks that the status socket and its directory are root:1000 and
the control socket's directory root:986 mode 0710, and the bar's records'
directory root:993 mode 0750. As UID 1000,
`td-admin update --no-reboot` waits on the settings intake. `H` presents
tag 46 for a signed release that does not restart, and Enter approves
it. The client reports its job started. `td-admin status` follows that
job to `failed` without an installation, `td-admin logs` answers,
`td-admin cancel` is refused at the control socket, which UID 1000
cannot reach, and the selectors are unchanged. The status bar shows
`UPDATE FAILED: TD-ADMIN LOGS`. Then the menu's `U`,
pressed once the menu has been on glass past the settle, shows `UPDATE
FROM MAIN STARTED`. Its job is later than the approved one and records
a source phase: queued, `fetching main` or `building`. The fixture's admin key requests cancellation. The test requires a
failed job and unchanged selectors, and a status bar with no word of an
update once the job was cancelled, or its failure if that came first.
During the SSH exercise the bar must show `UPDATE DOWNLOADING` and, once
the release is installed, `UPDATE READY: REBOOT`; both pictures stay with
the logs. After the update's first boot and after the automatic rollback
it must show no update. The isolated guest has no public route. The test provisions policy
out of band and does not grant an ordinary account a policy-setting command.
The fixture executable and keys are absent from distribution images.

For an operator-run public-hosting check, use:

```text
td-recipe-eval native-admin-update /absolute/path/to/td-vmm --public BASE_DEPLOYMENT ROOT HTTPS_URL COMMIT DEPLOYMENT_ID
```

All three boots use td-vmm on KVM. Only the first boot uses `--net user`.
It can reach the host's loopback services and outbound network, so use
trusted images. The installed release and rollback boots run isolated.
The check boots the supplied older deployment on a disposable volume, provisions
only the explicitly trusted public root and an ephemeral SSH administrator
key, and runs the installed downloader against that HTTPS repository. It
requires the expected signed commit/deployment, nonzero local byte reuse,
a second update with zero new object bytes, a healthy boot reporting the
expected BUILD_ID, and explicit rollback to the original deployment. The
public head must remain on the selected release during the check. The
ordinary loopback oracle separately exercises hostile responses, key rotation
and automatic failed-boot rollback; this operator mode does not change public
metadata, enroll a production machine or exercise destructive failure cases
against a public repository. It uses the current checkout's selector and host
harness with the supplied base's userland and payloads. Logs survive under the
runner's `public-admin-update` directory; the disk and disposable SSH key are
removed when the run ends.

## Explicit publisher recovery

Ordinary updates never bypass signature checks, and SSH administrators cannot
change publisher trust. The primary local account has two separate consent
paths when the signing chain cannot be continued.

`td-admin trust-publisher ROOT_FILE SHA256` requires the exact SHA-256 of a
public root document obtained through a separately trusted channel. It stages
that requester-owned document privately and queues `publisher SHA256` on the
settings intake. Ctrl+Alt+Escape, H shows the full fingerprint and states that
approval trusts future releases and resets saved update-version history. The
`replace-publisher` principal grant is distinct from SSH-key enrollment and
one-image installation. This does not require the old root key's signature;
physical approval establishes a new trust anchor. The document must still be
a valid self-signed root with usable expiry policy. The download endpoint and
profile stay unchanged. No update is installed or reboot requested.

After approval the fixed root helper reads only the primary account's staged
candidate, requires its owner and exact hash, and runs the installed
`td-release reanchor` to create new state preserving the existing profile.
It serializes with admin jobs and enrollment, retains the complete previous
policy under `releases-before-NONCE`, and activates the new policy. A durable
`release-recovery` journal precedes the two directory renames. Startup and
admin jobs complete an interrupted authorized replacement before using policy;
they never bootstrap the bundled root in the gap. Before clearing the journal,
recovery durably removes the downloader's old root archive and metadata
evidence, so reused version numbers cannot collide with the retired publisher
and old evidence cannot restore its floors. Verified content chunks stay cached.
Invalid journal or staging
refuses, with no default-trust fallback. Uncommitted staging may be discarded
under the lease. The old history remains for inspection, not as an automatic
fallback. The helper's 30-second supervision can leave an uncertain outcome;
startup completes a durable commit, and no client automatically retries.

`td-update trust-image DIRECTORY SHA256` instead requests installation of one
exact deployment: the expected SHA-256 is its `manifest` digest, which binds
all payload hashes. Obtain that digest independently, and place the manifest,
`bzImage`, `initramfs.cpio` and `root.erofs` in a directory owned by the primary
account. The command checks the manifest hash and uses the existing
`deploy-publish` intake. Ctrl+Alt+Escape, I presents the complete deployment ID;
a fresh approval authorizes only that image. The root helper pins the source,
copies and verifies every payload before publication. No publisher signature
is needed for this explicitly approved local installation, and saved publisher
trust and replay floors are not changed by the operation. Restart is explicit.
As with any installed operating system, approving its bytes authorizes the code
that will run with system authority after boot.

To acquire a signed image from a replacement publisher without changing system
trust, an ordinary account may initialize a disposable `td-release` state with
that public root, fetch into a private directory, then use `trust-image` with
the independently obtained deployment digest. Those temporary trust decisions
never enter `/var/lib/td-admin/releases`. Unsigned deployments can be copied
from trusted media or another transport and use the same exact-image approval.
