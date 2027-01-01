# Review and land a private submission

After `init`, use `ssh td-git@review.example.org main-policy` to check
operator access. Substitute your appliance's SSH hostname. If SSH
uses a different address, port or identity than the review site,
use your configured operator destination instead. In examples with
`ssh operator`, the word `operator` stands for that whole destination.
The next word is the command. The appliance refuses a command it does
not take over SSH with `unrecognized operator request`. To select a
particular operator key, use
`ssh -o IdentitiesOnly=yes -i ~/.ssh/forge-key td-git@review.example.org main-policy`.

How one agent session keeps the line moving for the owner, and how its
work and a machine's move to another machine, is in
[COORDINATING.md](COORDINATING.md).

## Build a td forge disk

Skip this section for the portable Linux commands below. On td use
the persistent server image. Each login, admin and operator
list admits up to 64 plain Ed25519 public keys, one per line. Keys may
overlap across these accounts. Grant shell access explicitly with
`--authorized-keys` when sharing keys. Every operator line gets the
same forced command. Prepare a private directory
of **public** inputs named `profile`.

| File | Contents |
| --- | --- |
| `operator.pub` | Ed25519 public keys for forge administration |
| `primary` | One line such as `git@github.com owner/project.git` |
| `backup` | One line such as `git@claw1 /srv/git/project.git` |
| `known_hosts` | One verified `host ssh-ed25519 BASE64` line per SSH host |
| `review` | Optional [private HTTPS enrollment](#enable-https-on-the-forge-disk) and its first hostname |

Use host names resolvable by the VM and port 22. For a local rehearsal
put `local sha1` or `local sha256` in each destination file, matching the
project. With two local receivers put `local` in `known_hosts`. These
receivers share the VM disk. Use independent off-machine backups.

```sh
./build-server-image --forge profile --user ada --authorized-keys login.pub --out dist/forge.img
```

For remote source updates include `--admin-key admin.pub`.
To compose the same disk from the signed prebuilt release instead of
building the system, add `--from-release`
([An image from a signed release](../td-svc/DESIGN.md#an-image-from-a-signed-release)).
The enrollment and keys stay on this machine either way.
A running forge updates with `td-admin update-from-source`. Size the disk
for source builds if enabling that path.
Boot the disk under UEFI with virtio. Verify the SSH host key; once
pinned, `ssh operator host-key` prints it for pinning elsewhere. In these
examples the client host alias `operator` selects user `td-git`, the
operator identity and this VM. Select the matching identity for each alias with
`IdentitiesOnly yes`. Run `ssh operator publish-key primary` and
`ssh operator publish-key backup` for any external destinations.
Authorize each generated public key only on its assigned repository.
Local destinations have no outgoing key.

Initialize once from a trusted checkout. Check the imported tip and
choose the suite digest as described below. This example uses SHA-256
for the project. Use `init sha1` and `trusted-sha1` for trusted SHA-1
projects. The import accepts only a full main bundle with an absent
prior main.

```sh
git bundle create main.bundle refs/heads/main
ssh operator init sha256
ssh operator import < main.bundle
ssh operator show-ref
ssh operator protect-main "$base" 0 branch "$suite"
ssh operator set-agent alpha 0 refs/heads/ write
ssh operator agents
ssh operator set-builder laptop 0 20 1
```

Delegate keys in the forge database, one operator command and one
transaction each. Use one distinct key per delegated role, separate
from operator keys. A role is `agent NAME`, `builder NAME`,
`worker NAME`, `reviewer NAME`, `reader`, `backup` or a `retry` binding
below. The optional label is one short word naming where the key lives.

```sh
ssh operator add-key agent alpha ssh-ed25519 BASE64 t14s
ssh operator add-key builder laptop BASE64
ssh operator add-key reader BASE64
ssh operator list-keys
ssh operator remove-key SHA256:FINGERPRINT
```

`add-key` refuses a malformed key, an unknown role and a key already
delegated to any role. `remove-key` takes the key or its `SHA256:`
fingerprint. `list-keys` prints FINGERPRINT ROLE LABEL ADDED_BY
ADDED_AT, with `-` for no label. After each change the appliance
rewrites td-git's `authorized_keys` from the table whole, so removing a
key refuses new sessions at once; a session already running continues
until it ends. Suspend an agent or drain a builder in the database too.
An agent's key names only the agent: each login reads its current grant
(see [grant an agent workspace](#grant-an-agent-workspace)).

Agents clone, fetch and push `agent:td.git` like any Git remote; see
[grant an agent workspace](#grant-an-agent-workspace). Readers clone
main. A ready
builder uses `--connect /usr/bin/ssh laptop ready` in the work-ready
command below. For a generic suite use `worker laptop` instead of
`builder laptop` and `--connect /usr/bin/ssh laptop checks` with
work-checks. Trust builders to attest to their assigned checks. Keep
each suite on a uniform protocol.

To authorize [off-host backups](../td-infra/BACKUP.md#pull-from-a-forge-over-ssh),
delegate a dedicated key with `add-key backup KEY`. Its holder
can read all private data in the export, including submissions and logs.
Keep this key only on the independent vault machine. It grants no
approval, publication or restore action.

To run a check again, take its job from the log and use
`ssh operator retry-check SUITE TICKET JOB STATE` with the exact ticket, job
and observed state (`running`, `fail` or `canceled`). The next builder that is
free takes it ([retry a check](DESIGN.md#retry-a-check)). To choose the
machine, stop its worker and move its key to the role `retry laptop TICKET
JOB STATE` with `remove-key` and `add-key` instead. Reconnect with
`work-ready` in `one` mode, then move the key back to its original role.
Where no builder can check a PR, [land it without
checks](#land-without-checks).

The operator sends space-separated CLI words with the repository
argument omitted. No quoting or shell expansion runs on the VM.
Read the queue and inspect the exact ticket before approving.

```sh
ssh operator queue
ssh operator candidate-series "$ticket"
ssh operator candidate-diff "$ticket" > changes.raw
ssh operator candidate-status "$ticket"
ssh operator approve "$ticket" "$result" "$attempt" "$digest"
ssh operator land "$ticket" "$result"
ssh operator landing-log
```

For split policy include the extra attempt and digest described below.
Register each peer once, after the first landing you intend to send.
Use the exact previous main ID for a populated destination or `-`
for an empty one. Registration authorizes publication of this and all
later landings. Check the remote binding before registration.

```sh
ssh operator add-mirror primary "$ticket" "$result" "$old"
ssh operator add-mirror backup "$ticket" "$result" -
ssh operator mirrors
```

The supervisor restarts preparation and publication on boot. A send that
stands still for ten minutes ends and is tried again by itself, from the
start, after at most a minute. **Publication status** then shows "Last
try TIME, failed: the destination did not confirm the update", and
"Sending since TIME" once the next try runs, so a destination that never
answers alternates between the two, and "main at" stays behind.
`/var/log/svc/forge-primary.log`, or `forge-backup.log`, says how long the
publisher waited and how much moved. Inspect
`mirror-status` and `mirror-log` before intervening in a stalled send.
For an interrupted send or a resolved divergence, use
`ssh operator publish NAME TICKET RESULT ATTEMPT` with the next ticket
and latest attempt. After a logical import, check the remote against the log
before running `ssh operator resume-mirror NAME TOKEN`. The watcher
waits for recovery. These commands use the same fixed receiver as
automatic publication.
Keep the image's public configuration fixed across reboots, except the
review hostname, which [the operator renames](#rename-the-review-origin)
in place. Retain all service homes and use the backup procedure below
before replacing a disk.

### Enable HTTPS on the forge disk

By default the appliance serves SSH only. Without an enrollment the
supervisor skips both the review gateway and its handler. Before
building the disk, optionally create `profile/review` with one line,
with one ASCII space between fields.

```text
HOST EMAIL DIRECTORY_URL --defer-acme
```

Use a lowercase DNS name such as `review.example.org`. Supply an
operator contact email and the issuer's public HTTPS ACME directory
URL. These are public disk inputs. Never put secrets in the file.
The file enrolls the disk for review and names its first hostname.
The operator can [rename the origin](#rename-the-review-origin) later
without rebuilding the disk.
With `--defer-acme`, boot and private SSH operation require no CA
contact. Outside td-infra, an operator who has already accepted the
issuer's terms can substitute `--accept-terms` to start issuance
immediately at boot.
The composer runs the packaged static `td-https --check` offline
before creating the volume. This verifies syntax only. Rehearse
against staging using a separate disposable disk.

For a VM with its own public IPv4 address and no port translation,
enroll the review origin and put the single word `direct` on one line
in `profile/listen`. Open TCP 80 and 443 only at public cutover. The
gateway takes both standard ports from its root launcher and leaves
ports 8081 and 8444 closed. Omit `listen` to use port forwarding.

| Files present | Route TCP 80 to | Route TCP 443 to |
| --- | --- | --- |
| `review` | VM port 8081 | VM port 8444 |
| `review` and `listen` | VM port 80 | VM port 443 |

Use the VM ports above over IPv4. Preserve HTTP Host and TLS SNI.
Keep the persistent checkpoint `/var/home/td-review-https/account`
private to the gateway. Restrict direct access to the high ports.
Advertise only routed addresses. Allow outbound DNS and HTTPS to the
CA and check the VM clock. Builder machines need only their outbound
SSH connection.

For deferred issuance, check `ssh operator https-status` over a
verified connection. Expect `deferred DIGEST`, then one `review`
line with the hostname, contact and directory URL, which the digest
covers. A last `listen` line names the ports the gateway takes:
`listen direct 80 443` or `listen forwarded 8081 8444`. Route the
published ports to those. Check the lines against your disk inputs
and any rename. Until approval the gateway contacts no issuer and
answers no request. With direct listeners it already holds ports 80
and 443, so a connection completes its TCP handshake and waits
unanswered; what is still queued is served once the gateway starts. An
immediate enrollment says `immediate`.

After confirming DNS and port routing and accepting the issuer's
terms, substitute the inspected SHA-256 digest in this command.

```sh
ssh operator enable-https "$digest" --accept-terms
ssh operator https-status
```

Expect `enabled` and the same digest. Check status after a lost reply.
This authorizes the gateway to start within five seconds and renew
automatically across reboots. It leaves DNS, firewall rules and Git
publication unchanged. Activation lasts until a rename. Fence restored
copies before boot. Status reports authorization
only. Verify the certificate independently. TLS connections close
until issuance succeeds. Check `/var/log/svc/review-https.log` for
the listener handoff, issuance and renewal.

For private review, initialize the repository first. Visit the
review URL from your device and [pair it over SSH](#pair-a-browser-over-ssh).
On the image both the handler and the gateway are already supervised.
After pairing, confirm the PR and candidate before each action.
Public history reaches readers through the
[Git destinations](#publish-main-to-git-remotes). For more details see
[td-https](../td-https/DESIGN.md).

### Rename the review origin

The review hostname is operator state on an enrolled disk. Rename it
in place with one lowercase DNS name. The contact and directory URL
stay as enrolled.

```sh
ssh operator set-review-host code.example.org
ssh operator https-status
```

The command validates the name as disk composition does, including
the packaged `td-https --check`. It removes the HTTPS approval, then
replaces the stored origin with the new name, `--defer-acme` and a new
generation. It prints the new `deferred DIGEST` and `review` lines,
then `renamed OLD NEW`. Repeating it for the current name changes
nothing and ends with `unchanged NAME`. After a lost reply or an
interrupted command, check `https-status` and repeat the rename if the
old name is still there.

`https-status` fails while the stored origin is damaged, has the wrong
mode or owner, or names a contact or directory other than the
enrollment's, for example after a re-provisioned enrollment changed
them. Both review services stop. Rename again: the command replaces
such a state and prints `renamed - NEW`.

Within five seconds both review services stop and td-svc starts them
again for the new name. A reboot has the same effect. The restart
takes effect as follows:

- HTTPS is deferred. The approval digest covers the hostname, so run
  `enable-https` with the new digest after DNS for the new name points
  at the machine and its ports are routed. A disk enrolled with
  `--accept-terms` also needs this approval once renamed.
- The gateway discards the old name's certificate checkpoint, its
  account key and certificate, and starts a fresh one for the new name.
- The handler removes every registered passkey. Passkeys are scoped to
  their hostname and cannot sign in elsewhere. Register each trusted
  passkey again at the new address. Renaming back, even within the
  five seconds, revokes them as well and does not restore them.
- Browser sessions and pending pairings end with the handler. Session
  cookies are host-only. Pair each browser again.

The repository, reviews, queue, builder enrollments, publisher keys,
SSH host key and Git remotes are unchanged. Update DNS separately and
remove the old name's records once the new name serves.

A review service whose launcher was killed on its own keeps running
without it, and its next launcher's service fails on the held ports,
socket or lock. Run `td-svc restart review-https` or
`td-svc restart review-scgi` as root to end the whole unit.

### Update a disk that served a public origin

A disk enrolled while the forge also served a public origin needs no
conversion. Update it in place and reboot. Init removes the retired
public setting, its snapshot tree, the old public gateway's home and
the retired units' logs. The review pair starts from the existing
enrollment with its repository, reviews and checkpoint. Such a disk
had no review passkeys; register them after approval. Review HTTPS
stays down after the update until the operator approves it again:
the previous approval covered both origins, so `https-status` reports
`deferred` with a new digest. Port forwards may need moving. Check the
`listen` line. `listen direct 80 443` keeps the public ports.
`listen forwarded 8081 8444` means the gateway now takes those ports
itself: a human moves any forward from 8080 and 8443 before approving.
Rename the origin first if the review should take the old public name,
then run `enable-https` once with the digest `set-review-host`
printed.

### Update the forge

`td-admin update-from-source` builds main from GitHub, not from the forge.
If the queue page says that this mirror is behind main, the update misses
landings: wait until the page says so no longer, or [see to the
mirror](#catch-up-or-recover) first.

Update with `td-admin update-from-source --when-idle`. Once the new system
is installed, the forge starts no other full check and restarts when the
running ones have ended, at the latest two hours later. The queue page says
so. A check still running then starts over and has lost no attempt.
`td-admin reboot` restarts at once, and `td-admin cancel` leaves the new
system for the next boot (`../td-update/ADMIN.md`, "Restart when idle"). The
forge that runs must know the option already; where it does not, use
`--no-reboot` and `reboot`. The forge services
start once the `forge-db` readiness probe reports the store on the
packaged schema. One update brings a store from any schema version since
the first deployed one: the probe activates each version in between in
turn, building any new index online first. td-svc gives it five minutes,
so a large store may take a while before the forge answers. A store still
not current after that leaves `forge-db` failed and the forge services
down until the next boot, whose probe resumes at the version the store
holds. Check `ssh operator main-policy` and `agents` afterward.

An update needs no backup of its own. A migration keeps every stored row,
and each of its steps applies whole or not at all. None runs backward, so
once the schema has moved the previous build cannot serve the store: a bad
update is repaired by the next one, not by a rollback. A forge that is
down does not stand in the way, since `td-admin` is not one of its
services and builds main from GitHub:

1. Push the fix to main on GitHub, as a fast-forward of what is there.
2. Run `td-admin update-from-source` again and reboot.
3. Before anything else lands, land the same commits on the forge, with
   their IDs unchanged. The mirror then finds its result already there.
   One that reports `diverged` first is retried with `publish`.

This repairs a build. It does not bring back data that a defect or a
failed disk destroyed; the
[daily disk snapshots](../td-infra/OPERATING.md#daily-disk-snapshots) that
td-infra schedules in Google Cloud are for that. Restoring one loses every
grant, landing and review made since.

### Watch the database's headroom

The forge's database starts at 64 MiB and grows by itself up to 8 GiB
([td server profile](DESIGN.md#td-server-profile)). Nothing deletes
its history yet, so it only fills. Once ordinary writes find no room,
every push, preparation, claim, approval and landing is refused, and
deploying a larger cap needs an update the forge can still record.
Read the store's space without reaching td-git's files:

```sh
ssh operator db-stats
```

It prints these `name value` lines of `td-db-server stats`, in bytes
unless named otherwise: `size_bytes`, `size_max_bytes` (the cap),
`prefix_bytes` (superblocks and log area), `used_bytes`,
`pending_bytes` (free after the next checkpoint), `reserve_bytes`
(kept for deletes and checkpoints), `usable_bytes` (what ordinary
writes can take at the current size), `space_refusals` (writes refused
for space since the server started), `grow_state` (`idle`, `filling`,
`waiting` after the filesystem refused a growth, `at-max`, or `off`),
`grow_target_bytes`, `grows`, `grow_failures`, and `log_used` and
`log_capacity` (the commit log's ring). Two derived lines close it.
`headroom_bytes` is `usable_bytes` plus what growth can still add,
`size_max_bytes` less `size_bytes`. `full_percent` is the share of the
cap's grid, `size_max_bytes` less `prefix_bytes`, that headroom no
longer covers, rounded up; the reserve counts as full.

Act at 75%, the [monitor](../td-infra/MONITOR.md)'s alert, which
leaves 2 GiB to deploy a larger cap or retention. `waiting`, which the
monitor also alerts on, with a nonzero `grow_failures` means `/var`
could not hold a growth; free space there first. `waiting` with
neither failures nor a target is the minute a restart waits after an
interrupted growth.

### Watch main's room

The forge reads packs in steps and keeps main's verification tables
and active objects within half of its machine's memory ([How large main may
grow](DESIGN.md#how-large-main-may-grow)). Past that every push and
landing that adds to it is refused with `the repository is full` and the
sizes. Nothing is lost, and reading goes on. Approved PRs say on their
pages that they wait for room. Once there is some they land by themselves,
the first within five minutes. If the disk itself is full, their pages say
that instead, as long as the disk still takes the note
([how large main may grow](DESIGN.md#how-large-main-may-grow)). See how far
main is:

```sh
ssh operator main-size
```

`full_percent` is what counts; the [monitor](../td-infra/MONITOR.md)
alerts at 75. Then:

1. If memory is short, give the machine more memory. Stop the VM,
   change its machine type and start it. Repacking the same history
   leaves the number of objects and links unchanged.
2. If `pack_bytes` nears 4 GiB, run [`repack-main`](#repack-main).
   Above that boundary the private index and checkpoint cuts would
   need wider offsets.

## Deploy and replace a cloud VM

1. Build a new persistent disk with the profile above. Use
   `--size` to budget for main, private branches, retained reports,
   backups and updates. Use `--vhd` for fixed VHD imports. Follow
   the [server disk instructions](../td-svc/DESIGN.md#cloud-images)
   for your provider. Keep a clean unbooted image for new instances.
2. Import the disk as a private UEFI image with Secure Boot off.
   Give the VM persistent storage, DHCP, DNS and a serial console.
   Start with SSH restricted to the operator. Check the first-boot
   host fingerprint over the console before pinning it. Forward only
   the enrolled HTTPS and challenge ports described above.
   Permit outgoing SSH to the two configured
   Git hosts when ready to publish.
3. Initialize the repository, grant the two publisher keys, enroll
   builders and test one submission. Check `ssh operator builder-status`,
   `queue`, `check-report JOB`, `landing-log` and both `mirror-status NAME`
   responses. Compare each acknowledged result with
   `git ls-remote URL refs/heads/main` using independent read access.
   Builders dial out. No inbound SSH to a laptop is needed.

On Google Cloud the daily snapshots copy the whole disk while the forge
runs. For a whole-disk backup by hand, on any host, pause submissions and approvals, set builder
capacity to zero and let active jobs finish. Wait for both mirrors to
report current. Save their tips, the queue, landing log, builder and
agent policy, SSH fingerprints and intended grants outside the VM.
Stop the VM, snapshot the complete disk and retain a private off-host
copy. Protect it like the host, publisher and TLS private keys it contains.
Keep the previous verified backup until the new copy boots and passes
readback. A Git mirror alone omits pending branches and review state.

Before replacement, fence the old VM and its publishers, including
automatic restarts. Restore to a **new disk** with client access blocked
except for the operator, and block outbound publication at the network
boundary. Boot with fresh UEFI variables. Verify the same host key,
operator access, main, outstanding attempts, grants and each remote
tip against the saved records. Check an enabled review certificate
before restoring the corresponding port forwarding. The operator's
review origin in `/var/lib/td/forge-acme` lives on the disk, so a
restored disk, or one whose enrollment is provisioned again, keeps the
last renamed hostname over the enrollment's. Check `https-status` and rename if needed.
If review is enabled, run `ssh operator revoke-passkeys` **before**
reopening review access. A whole-disk restore keeps the database epoch
and can reinstate passkeys revoked after the snapshot. Audit SSH keys
changed since the snapshot. Pair browsers or enroll trusted passkeys
again after recovery. If any destination is ahead or divergent,
keep it isolated and reconcile with a newer consistent backup. Never
force it back to the snapshot. Restore egress, verify mirror readback,
then re-enable clients and restore the intended capacities.

A disk snapshot retains the original database identity and running
policy. Its watchers can publish immediately. A [logical td-db
restore](DESIGN.md#backing-up-a-repository) on a host with database
access creates a new epoch and requires per-mirror reconciliation.
Only use `resume-mirror` for a destination displaying `restore`.
Use the [local qualification runs](../INTEGRATION.md#forge-qualification)
before changing a deployment.

## Portable setup

This walkthrough starts with an imported `refs/heads/main`, the private
td-db server running, and one agent grant. See
[repository setup](DESIGN.md#local-branch-transactions)
and [branch pushes](DESIGN.md#local-branch-pushes). For a local trial,
use an ordinary trusted Git client in place of an agent. The operator
runs the forge commands. Keep the database socket and object directory private.
Keep the agent and worker away from both.
Use SSH for the full workflow. For the decision step you can also
[review in a browser](#review-in-a-browser) behind a trusted HTTPS
server that handles login.

Use a trusted private directory for the files below. Run one step at a
time, stop on errors and discard incomplete output. Lowercase names in
the commands stand for values selected from the preceding steps.

A forge not run by the server profile migrates by hand. Back the store
up first, stop agents and workers, and run the steps the profile's probe
takes once for each version after the store's, with that version's
schema from the new build's source: `td-forge/schema/forge-vN.tdb`,
and `td-forge/forge.tdb` for the last:

```sh
td-db-server stats --run "$run"        # note version and migration
td-db-server prepare --run "$run" --schema schema.tdb
td-db-server begin --run "$run"        # only if prepare said "to begin"
td-db-server activate --run "$run"     # repeat until its builds are done
```

`stats` must then report that version. A server restarted after
`prepare` but before `begin` forgets the prepared schema: prepare again.

## Set the policy once

Set `repo` to the private repository directory, `TD_FORGE_RUN` to the
absolute run directory and `forge` to the absolute path of the
td-forge binary. Export `TD_FORGE_RUN` in the operator shell. Inspect
`show-ref` and `main-policy` first. Pick the imported main ID as
`base`. Set `suite` to the SHA-256 of the operator's check definition
including the tools, environment and rules for reuse.

```sh
"$forge" show-ref "$repo"
"$forge" main-policy "$repo"
"$forge" protect-main "$repo" "$base" 0 split "$suite"
```

Protection is permanent. The zero applies only to an unprotected
repository. Use the current version to rotate policy. This example
uses two checks. A project with one suite can use
[`branch` or `candidate`](DESIGN.md#protecting-main).

## Grant an agent workspace

The forge is the one remote trusted agents use, with plain Git. Give
each machine that hosts agent workspaces one name, granted every branch
except main, and each account on it that runs agents its own key for
that name. Every enabled grant reads every branch. Each pushed branch
is its own submission. Protect main first. Once per machine:

```sh
ssh operator set-agent t14s 0 refs/heads/ trusted-sha1
ssh operator agents
```

Then delegate each account's key to the name:

```sh
ssh operator add-key agent t14s ssh-ed25519 KEY tdw98304
```

For an agent account in a td-sandbox, `td-infra --context NAME enroll
forge --apply SANDBOX t14s operator` does this end to end
([td-infra](../td-infra/DESIGN.md#enroll-an-agent-sandbox)). Run it
again at any time: it changes only what differs.

`agents` prints NAME GRANT BRANCH MODE. The second column is the grant:
its version, a dot and the store epoch. A grant's branch is
`refs/heads/` for every branch, a narrower prefix ending in `/` such as
`refs/heads/work/`, or one full branch name. No grant covers main, and
two names may share a grant. A key names only the agent, so a grant
change needs no key change: each login reads the name's grant then.

Off the appliance, give the key a restricted forced command naming the
agent. The example uses OpenSSH syntax. Replace the absolute paths with
the local values. Use a fixed trusted environment. Disable other login
methods, forwarding and interactive sessions for this account. Apply
quotas and connection limits.

```text
restrict,command="/bin/env TD_FORGE_RUN=/srv/forge/run /bin/td-forge ssh /srv/forge/repo td.git t14s" ssh-ed25519 KEY
```

For SHA-1, only explicitly trusted writers may use this service.
The operator must select `trusted-sha1` instead of `write`. The native
receiver lacks SHA-1 collision detection. Keep untrusted contributors
off SHA-1 stores. Revoke a name by repeating set-agent with the current
numeric version (before the dot), the same branch and `off`; revoke one
account with `remove-key`. Repeating set-agent with the current version
and another branch or prefix changes the grant. A session keeps the
grant it read at login: once the grant changes, that session's next
write is refused and the next login gets the new grant. After restore,
audit `list-keys` and reauthorize each wanted grant marked restored
before enabling access.

The agent uses an ordinary Git client with a configured SSH host.

```sh
git clone host:td.git project
cd project
git switch -c work/topic
# Commit work, then submit it.
git push origin HEAD:refs/heads/work/topic
# Read main and every branch.
git fetch origin
```

Use the same push for later advances. To replace a branch, for example
after rebasing it, push with a lease on the tip you last pushed: `git
push --force-with-lease=refs/heads/work/topic:OLD origin
HEAD:refs/heads/work/topic`. A plain `--force` also replaces. The
branch starts over from main: its preparation, checks and approval are
dropped. Neither a new branch nor a replacement needs the latest main;
landing rebases it. `git push origin :refs/heads/work/topic` deletes the
branch and closes its submission. One push may carry several branches;
each is accepted or refused on its own, and tags are refused. Landing
all of a branch deletes it, so prune it locally with `git fetch
--prune origin` and start the next change from `origin/main`; pushing
the same name again opens a new branch. See [private
Git](DESIGN.md#private-git-over-ssh) for audit and recovery.

A pack the forge refuses names the cap it crossed on the pusher's
terminal, for example `over the delta chain depth (64) limit`. The
same line, with the time, branch, agent and the sizes involved, is
appended to `push-refusals.log` in the repository directory
(`/var/home/td-git/repo` on the forge disk); read it there to see why
an agent's push failed.

### Give an agent's key another name

Keys that share a name are one agent to the forge. To give one of them a name
of its own, here `f64-codex` for a key that was `f64`'s, give the new name the
same branches first. Look up the key's fingerprint by its label, and have the
whole public key at hand, since `list-keys` does not print it:

```sh
ssh operator agents
ssh operator list-keys
ssh operator set-agent f64-codex 0 refs/heads/ trusted-sha1
ssh operator set-family agent f64-codex openai
ssh operator remove-key SHA256:FINGERPRINT
ssh operator add-key agent f64-codex ssh-ed25519 KEY codex
ssh operator list-keys
```

Between the two key commands the agent cannot log in, and nothing else is
lost; a push that runs meanwhile fails and can be repeated. The agent changes
nothing: its key, its host alias and its branches are the same.

- Its open PRs go on. A branch belongs to no agent, so the new name may push
  to each that its grant covers.
- A standing approval belongs to the branch and stays. So do comments, reviews
  and an issue that is claimed for a branch.
- A hold that the old name put on a PR is lifted by you, or by a push; the new
  name cannot.
- What was pushed stays under the old name. A PR that both names pushed to has
  both as authors, so give the old name a family too, or the PR needs reviews
  of two families.
- Leave the old name's grant on until the PRs that it pushed have landed or the
  new name has pushed to them. With the old name `off`, the policy approves no
  PR whose newest push is the old name's, and asks you instead.

If no key is left at the old name, turn it off after that with its current
version, as `ssh operator set-agent f64 1 refs/heads/ off`. Its family stays
for what it pushed.

### Track an interactive task

Grant the workspace as above, with a grant for exactly one branch: a
task's submissions are its key's pushes, so `assign-task` refuses a
prefix grant. Give each tracked task its own key and single-branch
grant, alongside any machine-wide key. Assign one new submission key to
this isolated workspace. Any holder of the same grant can read the
instructions. Keep secrets out of them. Before its first push, record
the grant and the exact current main ID from `show-ref`. For example,
with the forge disk and SSH aliases configured above, put those values
in `grant` and `base` and write one line of up to 512 UTF-8 bytes.

```sh
printf '%s\n' 'Add a regression test for duplicate job claims' |
    ssh operator assign-task alpha "$grant" "$base" desk tools issue-42
ssh operator task alpha 1
```

Here `1` is the version before the dot in the grant. `task` prints the
name, version, the grant's branch, then the start, builder, workspace
and session, and the instructions on the next line. Once the name holds
a later grant the branch prints as `-`. On a portable host use
`"$forge" assign-task "$repo" ...` and `"$forge" task "$repo" ...`.
Read back the record after a lost reply. Each grant can have one task.
Rotate the grant with `set-agent` for a different task; the key stays. The
task itself creates no workspace, changes no access and schedules no work.

On builder `desk`, first [prepare an isolated workspace](../td-mux/DESIGN.md)
called `tools`. It needs a clone and the restricted submission key.
Use your own builder login to create a named terminal.

```sh
ssh -t desk td-mux new issue-42 tools
```

Inside the workspace run `ssh agent task td.git`. Confirm the branch,
starting ID and instructions against the checkout. If main moved,
reconcile the base before starting. Launch the interactive CLI yourself,
then submit with the assigned key. The private review page and decision
history show the original **Task** for each submission under that grant.
Open **Resume task** to find the commands for the builder and the
workspace. The examples assume the builder label is its SSH alias and
the workspace uses `agent` and `td.git`. Adjust them for your setup.
Use your own operator login, check the assignment and confirm the
session with `ssh desk td-mux list` before attaching. The forge cannot
detect a reused session name. After detaching with Ctrl-] then d, use
`ssh -t desk td-mux attach issue-42` from another device. Losing the
terminal leaves the submission and its task intact.

## Prepare and check unattended

Use this path for a queue of private submissions. To select a prefix of one,
[pick it](#pick-one-item) by hand. Start by preparing tickets, which
hands out no check.

```sh
identity='I. Example <i@example.org>'
"$forge" prepare-queue "$repo" "$identity"
"$forge" queue "$repo"
```

The forge supplies a UTC timestamp. It keeps a live preparation,
including a selected prefix, until its inputs change. Look for
conflicts or unsupported histories in the private review queue: such a PR's
name and **Review the changes** lead to what was pushed, why it cannot land,
the file in conflict and what comes next.
The scheduler skips unchanged blockers. Use `prepare-queue` again
to retry them immediately. The unattended form, `prepare-live`, also
lands candidates under a [standing approval](#land-when-ready).

[Connected builders](#offer-capacity-from-your-own-machines) run the
checks. For td use the [ready pool](#run-td-ready-on-connected-builders)
below, which retains reports on the forge. A clean replay under split
policy can reuse the original full report. The review page links reused
checks to the original job inputs. Inspect the actual reports before
[approving and landing](#approve-and-land) each ticket.

To prepare tickets even with all builders offline, supervise the
following foreground service on the forge. It wakes every five
seconds and uses the same committer identity and suite as serve-ready.

```sh
"$forge" prepare-live "$repo" "$identity" "$suite" 5
```

### Offer capacity from your own machines

To rehearse enrollment without changing either machine, run the
[SSH and recovery test](../INTEGRATION.md#ssh-and-recovery) on one
development host. It uses disposable workstation and laptop profiles
and a loopback forge. It checks priority, draining during a full check
and delivery of the result check to the remaining worker. All roles
share a local Unix account. Test the deployed SSH bindings separately.

Run the same outbound worker on every trusted machine. Start with
one process per slot. The forge uses connected capacity only. Choose
a higher number for machines to use first. Here the desktop gets up
to two jobs before the laptop takes one. A VM can help if you start it.

```sh
"$forge" set-builder "$repo" desktop 0 30 2
"$forge" set-builder "$repo" laptop 0 20 1
"$forge" set-builder "$repo" spare 0 10 1
"$forge" builders "$repo"
```

The first zero enrolls a machine. Record its name in the authenticated
transport configuration on the forge. Give each machine access only
to its own fixed command. For a td pool follow the ready instructions
below. For a custom digest-only runner, configure this laptop endpoint.

```sh
"$forge" serve-builder "$repo" laptop "$identity" "$suite"
```

The name, committer identity, repository and suite come from that
configuration. Each machine must be trusted with private submissions
and the ability to attest checks. Never expose transport access to the
checkout. Use the same trusted runner and isolation rules as below.

On the laptop, set `runner` to the absolute path of that local runner.
Assuming the SSH alias `forge-checks` reaches the fixed command, run
this long-lived process under a supervisor. Adjust the SSH path for
the builder.

```sh
"$forge" work-checks "$suite" live -- "$runner" \
    --connect /usr/bin/ssh -T -oBatchMode=yes forge-checks
```

A running worker offers a slot even on battery. Equal priorities
rotate. If all slots are busy, drained or offline, the work waits.
The worker reconnects after each successful exchange. Supervise
transport deadlines and restart with backoff on errors. Check the
logs before replacing any interrupted job. An idle disconnect frees
its slot. A job whose connection is lost is canceled and claimed
again, until two attempts of one check are lost (DESIGN.md, "Lost
jobs").

Open **Builders** on the private review page to see current activity.
Choose **Live log** there or on a PR page to follow a ready check.
For a VM this includes its boot and shutdown console. Use **Pause**
to read earlier output and **Follow live** to return to the tail.
Browsers that support automatic refresh update every two seconds.
In td-web the active log refreshes automatically. **Stop** or Escape
cancels it. Use **Refresh** to resume. Find previous attempts in PR history.

Logs are private, untrusted diagnostics. A closed log can mean a timeout
or a lost connection. Check the job state and report before retrying.
The forge keeps up to 48 MiB per attempt, more than twice a full
`ready` log, for seven days after close or until displaced by newer
logs; its 320 slots hold a week at up to 45 attempts a day. A longer
log keeps its first 8 MiB and last 40 MiB, and its page says which
bytes were elided. Budget 15 GiB on `/var` for the worst case; 30
full `ready` runs a day take about 4 GiB.
The worker can omit output on congestion or after its streaming limit.
The separate ready report and its output digest remain authoritative.

Update the forge before workers. Existing workers send only the final
report. Upgrade the worker and refresh the trusted builder and suite
to enable live output. Checks running earlier code may print in batches.
For KVM, use a td-vmm with `--endpoint-dir` and `--vm-port` and a
kernel with `CONFIG_VIRTIO_CONSOLE=y`. If you see “guest log port
unavailable”, check the kit. The VM can finish with only its boot and
shutdown output visible.

Use the per-machine breakdown to compare full and result checks.
The last 256 pool assignments supply the sample, including earlier
configurations. The 24-hour count can understate throughput on busy
pools. A long queue can indicate too few slots. Run times include
network transfer. Inspect the linked reports before attributing
failures to the builder.

Change priority or the slot limit and save that one machine. Set the
limit to zero to drain it without interrupting checks. An edit from a
stale page fails. Reload before trying again. On the CLI these commands
show policy, live slots, the change history and a job's original
assignment.

```sh
"$forge" builders "$repo"
"$forge" builder-status "$repo"
"$forge" builder-log "$repo" laptop
"$forge" job-builder "$repo" "$job"
```

To drain from the CLI, use the current version from the second column
of `builders`. The example assumes the original version and priority.

```sh
"$forge" set-builder "$repo" laptop 1 20 0
```

Keep all endpoints on the same private forge directory. Leave its
empty `builder-*` lock files in place. Stop the endpoints before
restoring a repository. Never copy live session state into a restore.

### Run td ready on connected builders

Use a dedicated suite with `split` or `candidate` policy. Its definition
says where td-builder, td-forge, the Rust toolchain and the runtime come
from, and the check policy; td's own is [`check-suite.txt`](check-suite.txt)
("Enable a desktop worker"). Use the same trusted versions
on each builder. On the forge configure the laptop's fixed command
as follows. Substitute the enrolled name on each other endpoint.

```sh
"$forge" serve-ready "$repo" laptop "$identity" "$suite"
```

This grants access to private submissions and their prerequisite
reports. The worker can attest check results. Use the same transport
and supervisor protections as above. Keep the endpoint separate
from publisher and review access. Never accept arguments from SSH
clients. Never run submitted code on the forge.

On each Linux builder prepare an unprivileged development account
with working user namespaces, Git, compiler, headers and libraries.
Use a dedicated VM if you need a separate kernel. Limit the entire
worker process group, including its memory, disk use and runtime.
Set the following absolute paths.

- `builder` is a trusted executable built from reviewed source, or a
  private directory named `checker` in which the runner builds
  td-builder from each main commit it checks against ([the check tool](DESIGN.md#the-check-tool)).
  It must support `host-sandbox --job-cwd`, which mounts the job
  at `/job` with a private home at `/job/home`. The forge runs
  checks in `/job/repo`.
- `tools` is a prepared Rust sysroot. Make Cargo and the check tools
  available in that sysroot or on the job's search path.
  Use real binaries that work under an empty home. For full td
  checks include the native static standard library on td, or
  the self-contained x86_64 musl target on a foreign Linux host.
  Test a representative check on each worker before enrollment.
- `sources` is a dedicated, populated td source cache. For checks
  with Rust registry dependencies include the full prepared
  `crate-vendor` tree. A flat archive cache alone misses upstream
  package metadata needed offline. Full jobs copy the tree with
  `cp -a --reflink=auto`. Allow disk space for this copy.
  The builder checks archive hashes against the candidate's locks.
- `scratch` and `reports` are separate private directories. Choose
  disk-backed scratch outside /tmp with room for a fresh build.
  Keep the reports outside all job mounts.
- `mirror` is a dedicated bare Git repository with only trusted
  main history, no alternates and no private objects. Set `main_url`
  to the trusted read-only main source. On the forge use a separate
  key forced to run `td-forge upload-ref refs/heads/main REPO` with
  TD_FORGE_RUN set. Do not prune or replace mounted
  inputs during a job.

Jobs search `/toolchain/bin`, `/bin` and `/usr/bin` first. On Guix put
Git, cp and other tools in a trusted profile on the worker's PATH.
The worker resolves the profile before starting the job and mounts
`/gnu/store` read-only. Keep private data outside the store. Include
the profile in the suite definition. A runner starts
with an empty environment. For user profiles use an absolute
path to `env`, then `PATH=/absolute/profile/bin`, then the absolute
forge executable and `ready-runner` arguments.

To prepare a fresh `sources` directory from a trusted main build,
run the following after warming the desktop and forge server graphs.
Use a dedicated, idle checkout. All of these files are visible to jobs.
The native Cargo preflights need the td-net and td-crypto vendor
directories, even when td-https already has the same registry archives.
Keep both vendor sets free of symbolic links.
Stop if the builder fails to prepare or verify either set.
Install the copy owned by the worker account. Jobs have no network. With
`--kvm` the worker downloads what a branch pins and the copy lacks; in the
host sandbox refresh the copy for pin or lock changes before scheduling a
check that needs new inputs.

```sh
"$builder" gate-crates warm-native &&
mkdir -m 700 "$sources" &&
cp -a --reflink=auto -- "$HOME/.td/sources/." "$sources/" &&
cp -a --reflink=auto -- .td-build-cache/crate-vendor "$sources/"
```

### Enable a desktop worker

The td desktop includes Git, SSH, td-forge and an idle supervisor.
First authorize this builder on the forge and configure separate SSH
aliases for reading main and offering jobs. Have the operator's ready
suite ID and a **trusted clean td checkout** on this machine.

Open **Settings** from the launcher. Under **Optional services**, choose
**Set up builder**. Enter the checkout's absolute path, a main-only source
such as `reader:td.git`, a new private cache path outside the checkout
and /tmp, the builder SSH alias such as `laptop`, 1–16 slots and the
64-digit lowercase hexadecimal suite ID. In **KVM kit**, enter the
absolute path to the [prepared guest kit](#run-checks-in-disposable-td-guests)
outside the checkout, cache and /tmp. Only type `host` for a suite
that runs in the host sandbox. A missing or invalid kit stops setup.
The form also accepts absolute main paths or simple HTTPS and SSH URLs
without credentials. Use Tab to switch fields and Ctrl+V to paste a
single line. Leave the checkout idle.

Choose **Review setup**. Verify the isolation choice and all paths,
using **Next page** when needed. Trust the kit as well as the checkout.
The kit’s `td-vmm` runs on the host. Esc returns to editing or cancels
the form. **Trust and prepare** or Ctrl+Return runs local checkout
code under your account. Setup can
take time and continues if you close the window. Settings uses
`worker setup-new`, which refuses to replace a saved profile. If setup
fails, verify that the checkout is clean, the reader can clone main and
the destination is fresh with enough disk space. For more detail run
the setup command below with `setup-new` in place of `setup`.
For KVM keep `--kvm "$kit"` immediately before `--connect` on every
retry. Check the kit and KVM access if setup fails.
After success click **Enable builder** separately.

For terminal setup or to replace a disabled profile, run the following
as the primary user from the trusted checkout. Choose a new private
destination outside the checkout and /tmp.
Set `main_url` to a trusted main-only source with a reader key.
Use a URL, SSH remote or absolute path. Keep the destination outside
the source cache and checkout, without colons or parent traversals.
Reserve `crate-vendor` for the copy from the warmed checkout.
Configure the separate SSH alias `laptop` for the builder role.

For KVM set `kit` to the absolute trusted guest kit directory.
Only omit `--kvm "$kit"` for a host sandbox suite.

```sh
td-forge worker setup 1 "$suite" "$PWD" "$main_url" "$HOME/builds/first" \
    --kvm "$kit" --connect /bin/ssh -T -oBatchMode=yes laptop ready
```

Only after successful setup, check `td-forge worker summary` and run
`td-forge worker enable` separately. A failed replacement can leave the
previous profile available to enable.

The worker then builds td-builder from main by itself, once per main
commit it checks against, so a landing that changes a check rule needs no
new suite. With guests, a branch's new pin or crate needs nothing either:
the worker downloads what the snapshot lacks, for which the machine needs
HTTPS to the pinned servers. In the host sandbox a pin or lock that main
adds is not in the snapshot: refresh it as below.

For td's own checks the suite ID is the SHA-256 of
[`check-suite.txt`](check-suite.txt) in main:

```sh
suite=$(sha256sum < td-forge/check-suite.txt | cut -c1-64)
```

The file states rules and names no digest. Approve it once with
`protect-main` and give the same ID to every worker. After that an update
of the kit, the toolchain, the worker or the snapshot keeps the suite, as
long as all of them are built from main as the file says. Where the worker
is the system image's own `/bin/td-forge`, on a td desktop or
[devbox](#run-the-worker-and-the-reviewer-on-a-devbox), updating the
machine is what admits a new one. Nothing checks this; the rule holds as
long as nobody runs another worker there. Only a change of the file asks
for a new `protect-main`. Another project writes a file of its own in the
same way.

Setup runs local Cargo and build scripts with your account's privileges.
Never point it at a submission. It prepares the Rust toolchain through
the desktop launchers, builds the trusted control plane, warms the
desktop and forge server graphs, verifies native Cargo inputs and copies
the source and vendor caches. The trusted checkout must support
`td-builder gate-crates warm-native`.
Reserve space for a private copy and keep the checkout and source cache
idle during preparation. Cold preparation can download pinned inputs.
Other jobs may require additional pins. Keep the selected sysroot
installed. Refresh with a new destination after disabling and draining,
then explicitly enable again. Keep earlier destinations until you have
retained their reports. The setup command never deletes an old snapshot.

To update an existing setup in Settings, disable the builder, wait for
**Disabled** and choose **Refresh tools** or F6. Supply the trusted
checkout, main source and a new, absent cache directory. Verify the
suite ID and edit it if the operator changed suites. Review the values
and choose **Trust and prepare**. This rebuilds the tools, reclones main
and warms fresh input snapshots. It keeps the local slot count and
transport, including the builder SSH alias. Refresh keeps the previous
isolation mode, kit path and guest memory. Settings cannot display those
saved values. Verify the new suite permits them before refreshing.
Changing any of them requires re-enrollment with the terminal setup command. Enable separately
after success. If the saved profile changed in another window, reopen the
form. Use the terminal setup command to change slots or transport or
replace a manual installation with a different layout.

`worker summary` prints the local state and configured slot count
followed by active or interrupted assignments. Zero means no saved
profile. `worker disable` preserves the configuration for reuse.
Re-enroll any worker configured before saved profiles were available.

In **Settings**, **Disable builder** lets assigned jobs finish.
Esc on the status screen closes Settings without changing the service.
The focused window refreshes active workers about every two seconds.
Use **Refresh** or F5 after setup. A running service can still be waiting
to connect. Use `td-forge worker status` to see full job IDs, including
any interrupted assignments.

For manual enrollment, use the prepared inputs described above instead.
This form saves the profile and enables it immediately.

```sh
tools=$(rustc --print sysroot)
cargo build --release --locked --manifest-path builder/Cargo.toml
builder="$PWD/target/release/td-builder"
mkdir -m 700 "$scratch" "$reports"
git clone --bare --single-branch --branch main --no-tags "$main_url" "$mirror"
td-forge worker enable 1 "$suite" "$builder" "$mirror/objects" "$sources" \
    "$tools" "$scratch" "$reports" --connect /bin/ssh -T -oBatchMode=yes laptop ready
td-forge worker status
```

Use absolute paths, with executable `bin/cargo` and `bin/rustc`
under `tools`. Give the mirror a separate reader identity. Pin
the host keys and configure unattended SSH access and timeouts for
both identities without a login session. Use the authorized builder
alias for `laptop`. Never put secrets in transport arguments.

Set 1–16 local slots. Match the server's capacity and choose priority
with `set-builder`. On the td desktop use the installed `/bin/td-forge`
to enable immediate startup. The worker checks its private enrollment
in `~/.td-forge-worker` once on reboot. Disabled workers exit. Enabled
workers offer slots on battery too. On other Linux systems start
`td-forge worker serve` at boot and after each enable under the same
unprivileged account with a trusted HOME and PATH. Restart only on
failure. Monitor `builder-status` on the forge for
connected slots. Local `running` only indicates supervision. On a
fatal slot error inspect the service log and reconcile work before
disabling and re-enabling. If an assignment marker could not be saved,
the worker tries to disable the entire enrollment. Check the server
log even when there is no local marker.

Run `td-forge worker disable` to withdraw idle slots and finish work
already offered. Wait for `worker status` to show `disabled` before
changing inputs. For strict cutoffs first set server capacity to zero.
A slot that marks a job asks the forge about it when the worker
starts or the job's connection fails, and clears the marker itself
once the forge has ended the job: the forge cancels a job whose
connection is gone (DESIGN.md, "Lost jobs"), so a restart after a
crash needs no acknowledgement. Each remaining `slot N JOB` line is
one the forge could not settle: an **unknown** ID, or a job the forge
does not know for this builder (the `interrupted` diagnostic).
In Settings, choose **Review jobs** and select a slot with **Next job**
or Up and Down. On the private review site, open **Builders → Recent
assignments**. Match the builder, then the full job ID under **Job ID**
on its log page. Follow the PR history and check the retained report.
The list is bounded. Inspect older attempts with `job-log` on the
forge. For an **unknown** ID the header was interrupted. Review all
assignments to this machine around the interruption. If you cannot
establish which jobs are outstanding, keep the marker and leave the
worker disabled.

Resolve outstanding attempts with the forge operator using the ready
retry procedure above. Then choose **I checked** or Return, verify
the slot and job again, and choose **Acknowledge** or Ctrl+Return.
If the assignments changed, reopen the list and check the current
markers again. From the terminal, run `td-forge worker acknowledge N JOB`
while disabled, using the complete ID or the displayed `unknown`.
Acknowledgment clears only that local marker. It leaves forge verdicts
and reports intact. Re-enable explicitly after all slots are clear.

An enabled worker restarting after a managed KVM interruption cleans up
the job's private disks and staging tree once the last local helper
exits. The slot stays blocked. Acknowledgment also attempts cleanup
and refuses while a helper holds the directory. Fence the previous
worker process group before retrying. If cleanup still fails, check the
saved scratch mount, permissions and the `guest-N` note in the private
worker directory. Keep the profile and all scratch paths stable until
recovery finishes. For standalone and host sandbox jobs, remove abandoned
scratch manually only after fencing the entire process group.

### Run the worker and the reviewer on a devbox

A td [devbox](DEVBOXES.md#check-worker-and-reviewer) starts both by
itself at boot, as its primary account, wherever each is set up. Use the
image's own `td-forge` for all of this.

Set the worker up as [above](#enable-a-desktop-worker) from the terminal:
`td-forge worker setup`, then `td-forge worker enable`, which starts it.
Set the reviewer up as in
[Serve reviews from a devbox](#serve-reviews-from-a-devbox), then turn it on:

```sh
td-forge reviewer enable
```

Watch them with

```sh
td-svc status forge-worker
td-forge worker status
td-forge reviewer status
tail /var/log/svc/forge-worker.log /var/log/svc/forge-reviewer.log
```

`skipped` means that nothing runs: it is not set up, or it was stopped.
A worker whose setup is broken shows its `failures`, says why in its log and
is tried again within five minutes. A reviewer whose setup is broken is tried
again within a minute while its unit runs; `td-forge reviewer status` says when
it last ended by itself, and the log why. A worker with a slot that needs you
keeps running: `td-forge worker status` says that a slot is blocked until
a person acts, and the log says which and why.

Stop the worker with `td-forge worker disable`, which lets a running
check finish, and start it again with `td-forge worker enable`. Stop the
reviewer with `td-forge reviewer disable`; it ends after the reviews it is
giving, or within about a minute. `td-forge reviewer enable` starts it again.
To change its configuration, disable it, wait until `status` says `off` and
edit `reviewer.conf.off` in `~/.config/td-reviewer`. Both stay stopped across
reboots.

A copy you start by hand beside a unit does no harm. If yours was first,
the unit waits and takes over when yours ends; otherwise yours waits
(`worker serve`) or is refused (`reviewer serve DIR`). After an update of
the machine there is nothing to do: both start again with the new
`td-forge`. A check that the reboot interrupted is settled with the forge
as after any restart.

On a td server that is no devbox, `/bin/td-forge worker enable` is
refused, since no unit would run it. Use a td-forge you built, under a
supervisor of your own.

#### See your machines and their sessions

**Devboxes** on the review page, and `ssh operator machines`, show each
machine with its load, free memory and disk, the checks and reviews it runs
and its td-mux sessions. A worker and a reviewer report that by themselves,
once a minute. The command beside a session opens it from any terminal; one
click selects the whole of it. In td's browser the session's name is a link
that opens it, once you allow that on the card that asks. Both use the
machine's name as `ssh` on your side knows it, so give it that name:

- as the label of its key when you add it, the last word below, which is
  enough for the units above. With one label for all its keys, the worker and
  the reviewers of a machine share a row;
- or when you start the program by hand:
  `td-forge worker serve --machine box2`,
  `td-forge reviewer serve ~/.config/td-reviewer --machine box2`, both with
  the same name.

```sh
ssh operator add-key builder laptop ssh-ed25519 BASE64 box2
```

To name a machine whose key has no label or another one, remove the key and
add it again with the label.

A machine that runs neither can report with an agent's key, as often as you
call it; after three minutes without a report it shows as away:

```sh
td-forge machine report --machine desk | ssh agent machine-report td.git
```

Every agent can read these names and figures, but nothing of what a session
shows ([DESIGN.md](DESIGN.md#what-an-agent-may-read)).

### Local worker diagnostics

Open **Settings → Optional services** on a desktop builder or run
`td-forge worker status` on the builder. While the worker runs,
both show the last scheduler contact, active, idle and blocked slots,
completed checks and failing verdicts over the current uptime. Counters
reset on restart. A long check can go quiet until the receipt arrives.
Idle slots with no heartbeat for over 15 seconds drop out of the idle
count. If all idle slots are stale, check the connection and confirm
capacity on the forge with `builder-status`.

| Latest issue | What to check |
| --- | --- |
| `transport` | Idle connection lost. The slot retries with backoff. Check the SSH route and timeouts. |
| `protocol` | The idle exchange failed validation. Check the SSH alias, service and suite. |
| `local` | Check tools, directories, permissions and local service logs. |
| `clean` | Nothing is wrong. The slot runs every check on main by itself, since none has passed for 14 days, and takes no job until it ends. The queue page says so. |
| `assignment` | An offer failed after its job was named. After a broken transport the slot asks the forge about the job and resumes once the forge has ended it, at most twice in a row; after a local fault, or a third break, it stays stopped until disable or service restart. Inspect the service log, then reconcile the forge job log and local slot markers. |
| `interrupted` | A marker the forge could not settle (an `unknown` ID, or a job it does not know for this builder) blocks this slot until reconciliation. |
| `check` | The forge acknowledged a failing verdict. Inspect the check report. |
| `settled` | The forge ended the slot's job without a verdict from it: the attempt had ended (an override, a retry, or a push, deletion or landing of its branch), so the slot stopped its guest or the forge discarded its report, or the forge settled a job whose connection was lost. The slot took new work. |

The latest issue and its age stay visible after recovery. `unavailable`
means the local diagnostics endpoint did not answer correctly. Checks
can continue. Use [`worker diagnostics`](DESIGN.md#local-worker-diagnostics)
for a bounded machine-readable snapshot. Reading local status never
connects to the forge.

### Run an individual worker manually

Start a worker from the prepared inputs.

```sh
git clone --bare --single-branch --branch main --no-tags "$main_url" "$mirror"
"$forge" work-ready "$suite" daemon "$builder" "$mirror/objects" "$sources" \
    "$tools" "$scratch" "$reports" \
    --connect /usr/bin/ssh -T -oBatchMode=yes forge-checks
```

Run one daemon per slot under a supervisor. Configure a trusted HOME,
PATH, host key file and noninteractive origin access. Limit fetch
and transport time. The daemon refreshes missing main history as
needed and reconnects after idle disconnects. Disable automatic
restart on job errors. Inspect interrupted job IDs and fix any
worker fault before restarting. Follow the recovery procedure below.
Stopping the daemon withdraws the slot. Drain first if a check is running.

Use `one` for a single assignment or `live` to reconnect after
success only. In those modes keep the mirror current yourself.
Jobs can read the toolchain, system runtime, main objects and sources. Keep personal files and credentials outside
those paths. The worker discards the checkout and writable build
outputs. Never seed it with unchecked verdicts or a writable shared
target directory. See the [isolation contract](DESIGN.md#optional-ready-runner).

### Run checks in disposable td guests

Use a dedicated td builder or an enrolled td desktop with KVM access.
Start with one slot. Each job gets a fresh sparse 64 GiB disk, every
CPU the worker may run on and its slot's share of memory
([Guest size](DESIGN.md#guest-size)). By default the host keeps a
quarter of its memory, at least 4 GiB, and the slots divide the rest in
whole GiB: a 16-thread laptop with 31 GiB and one slot gives its guest
16 vCPUs and 23 GiB, and a 32-thread builder with 62 GiB and two slots
gives each guest 32 vCPUs and 23 GiB, the host scheduler sharing the
CPUs while both run. Setup refuses a host that cannot give every slot
8 GiB. To choose the memory yourself, add `--vm-memory-mib MIB` right
after `--kvm "$kit"`; it must be at least 8192 and leave the host 2 GiB
beside every slot. The enrollment stores the size, and
`td-forge worker status` prints it. Budget additional space to stage the
runtime, toolchain, full Git object directory and sources. Both the
full and record checks boot new guests. The monitor allows four hours
for a full check and two hours for a record check, as the suite states.
Allow additional time for downloads, staging and report
delivery when setting external deadlines. A builder's size is not part
of the suite, and changing it needs no new suite. This mode keeps the
outputs of landed checks by itself
([The landed disk](DESIGN.md#the-landed-disk)) and cannot take
`--build-cache`. Keep the worker under process group
supervision with a quota on its scratch disk. Scratch must be private,
outside all input trees and support copy-on-write clones. The worker
tests this with `cp --reflink=always` before taking work.

A worker with room for one more 8 GiB guest beside those of its slots, and
2 GiB for the host, also offers
[a small slot](DESIGN.md#the-small-slot): result checks and documents-only
pushes then never wait behind a full check. The default sizes leave that
room on a host of 40 GiB or more. On a smaller one lower
`--vm-memory-mib` until 10 GiB remain, if short checks matter more than
fast full ones. The worker looks once, when it starts, and its log says if
there is no small slot. The server's limit for the builder does not count
it.

The first job builds a read-only root image under `SCRATCH/guest-image`.
Every job boots a writable clone and gets a separate sparse 64 GiB
input disk plus an 8 MiB reply area. Only the used blocks take space.
Neither the candidate nor its Git history enters the reusable image.
Keep input trees immutable and install an update as a new tree. The worker
then builds a new image by itself.
After draining and fencing all jobs, the operator can remove obsolete
image directories or discard a damaged image to force a rebuild.
The worker refuses a mismatched stamp. Worker stderr reports image
preparation, job staging, VM and inner sandbox times in milliseconds.
The VM time includes the sandbox. To measure a cold and warm pair,
run the [KVM qualification command](../INTEGRATION.md#ssh-and-recovery)
with `reuse_ready_image --nocapture` in place of `qualify_td`.

Full checks start from copies of the disks in `SCRATCH/landed`, one for each
tree, if the kit's `td-vmm` has `--data-disk-rw`; the worker's stderr says
`disk=landed`, `disk=empty` or, with an older kit, `disk=none`. To have the
next check build everything anew, for example because you doubt an output,
remove `SCRATCH/landed` while the worker is disabled. It does so by itself
once a week.

The worker takes no check with less than 32 GiB free on the scratch's file
system. It clears the build output of idle worktrees first, if you name
your clones as below, then unused system images, then kept disks. If the
queue page then says that the machine takes no checks, as do the devboxes
page, `ssh td-forge machines` and the branches that wait, free space on it;
the worker goes on by itself within half a minute. Give the scratch 60 GB:
with less than 32 GiB beside the kept disk, each check removes it first
and builds everything anew.

If agents work in clones on the same disk, let the worker clear what builds
leave there. Name each clone, by the absolute path of its
primary checkout, on a line of its own:

```sh
echo "$HOME/src/td" >> ~/.td-forge-worker/worktrees
```

When it starts, once an hour and whenever a check lacks room, the worker
runs `td-builder worktree-gc --landed-caches` there. That removes what a next
build makes again by itself, never code or a branch
([BUILD-CACHE.md](../BUILD-CACHE.md#build-output-of-idle-worktrees)): an hour
after the last use if a worktree's work landed, and otherwise after three days
in which nobody used it. While the disk has less than 40 GiB free, the longest
unused go first, after one day, and then, after an hour, the largest whose push
is in the line and only waits for its check.
A landing counts once the clone has fetched it. The worker must run as the
account that owns the clones. Its log names what was removed. The devboxes page
and `ssh td-forge machines` then name the branches whose build output takes
the most: remove those by hand if room is still short. Remove the file to stop
this.

On a clean td system with only public runtime inputs in `/td/store`,
prepare a private directory outside the checkout and worker inputs.
Use the td kernel from a trusted x86-64 server deployment for
`kernel`. It must support direct virtio block and Btrfs root boot.
The worker and builder must run against this runtime. Do not copy
a foreign host's system directories or a store with private data.

```sh
umask 077
kit="$HOME/ready-guest"
mkdir "$kit" && mkdir "$kit/td"
cargo build --release --frozen --manifest-path td-vmm/Cargo.toml
cp td-vmm/target/release/td-vmm "$kit/"
cp "$kernel" "$kit/bzImage"
cp -R -P --reflink=auto -- /bin /lib "$kit/"
cp -R -P --reflink=auto -- /td/store "$kit/td/"
```

Use real directories for the kit, bin, lib, td, td/store, toolchain, Git
objects and sources. Verify the inputs and keep the kit immutable.
The suite is that of `check-suite.txt` ("Enable a desktop worker").
Build the kit's `td-vmm` from the same
revision as the worker: a monitor without `td-vmm --limits` holds every
guest to 8 vCPUs and 16 GiB. An update of the machine replaces a worker
that comes from its image and leaves the kit alone: if the new worker
asks more of the monitor, its checks fail until you prepare a new kit. In
the setup, manual enable or work-ready
commands above put `--kvm "$kit"` immediately before `--connect`, or
`--kvm "$kit" --vm-memory-mib MIB` to choose the memory. In Settings
supply the same directory in **KVM kit**. A disabled setup profile keeps it through refresh.
The normal desktop controls can enable, drain and inspect the worker.
A VM failure leaves the attempt for explicit reconciliation. Check
KVM access, the kernel and runtime, scratch space and worker limits
before retrying. Run the [local qualification](../INTEGRATION.md#ssh-and-recovery)
before accepting a real submission.

### Reuse a build snapshot on the host

For reusable build outputs add `--build-cache "$snapshot"` immediately
before `--connect`. Prepare the snapshot from a separate trusted
main build with matching tools. Stop writers and collection on
that source and copy the three directories together into a new
private directory. Run the example as the trusted main build
account. Set `snapshot` to a fresh location.

```sh
ladder="$HOME/.td/build-daemon/ladder-shared-v1"
mkdir -m 700 "$snapshot"
cp -a --reflink=auto -- "$ladder/build-cache" "$ladder/seed-db" \
    "$ladder/seed-store" "$snapshot/"
```

Install this snapshot under the worker account with that account
owning the copy. Refresh it only between worker runs. Put the
installed snapshot and scratch on the same reflink-capable filesystem
for copy-on-write. Otherwise allow space for a full copy per job.
The job needs a compatible `cp` when using this option. Leave it off
for a cold build.

The forge saves each report with the private repository. Include
these objects in the [logical backup](DESIGN.md#backing-up-a-repository).
A second machine receives the verified full report when assigned
a record check. It needs no access to the first worker's files.
Use the private review page or retrieve the exact report by job.
Treat the file as untrusted binary data, including the log. The
report contains up to the last 256 KiB and the run's per-check
manifest, whose timings the page shows. The browser shows up to
the last 96 KiB. The output hash covers every byte. A failed check
can also mean the builder was missing a tool or cached input.

```sh
"$forge" check-report "$repo" "$job" > "$out/report"
```

An agent finds out by itself why a check failed, what is approved, what the
builders do and how far an update of the forge is, with the key it pushes
with. What such a key can read, and so whoever takes it, is in
[DESIGN.md](DESIGN.md#what-an-agent-may-read):

```sh
ssh agent checks td.git
ssh agent check-output td.git "$job"
ssh agent status td.git
ssh agent approvals td.git
ssh agent builders td.git
ssh agent machines td.git
ssh agent landing-log td.git
```

### Recover a check

Set `branch` and `pin` from the queue or submission log. Use the
full context as `key` for a full check or the ticket for a result
check. Read both logs, including after losing command output.

```sh
"$forge" job-log "$repo" "$branch" "$pin" "$key"
"$forge" check-log "$repo" "$branch" "$pin" "$key"
```

For a pool, fix the cause first, such as stale main history on a builder.
Then put the check back with the observed ticket, job and state (`running`,
`fail` or `canceled`). The next free builder takes it.

```sh
"$forge" retry-check "$repo" "$suite" "$ticket" "$job" "$state"
```

To run it on one machine only, set a fixed retry command on that builder's
endpoint instead. Run the worker in `one` mode. Restore the ordinary
endpoint after the attempt. Check the logs again if the response is lost.

```sh
"$forge" serve-ready "$repo" laptop "$identity" "$suite" "$ticket" "$job" "$state"
```

Never pass the forge socket to a worker.

## Pick one item

```sh
"$forge" queue "$repo"
```

Update `base` to the current main ID on the first line.
Pick a pending row. Copy the full branch into `branch`, the `REV:TIP`
field into `pin` and the preparation number into `previous`.
Select the last original commit to include as `through`. This can
be an earlier commit on a rolling branch.
Use the integrator's Git identity, Unix time and offset
for `who`, for example `I. Example <i@example.org> 1760000000 +0000`.

```sh
"$forge" prepare "$repo" "$branch" "$pin" "$base" "$through" "$who" "$previous"
```

Read [the preparation row](DESIGN.md#durable-preparations). Save
`ticket`, `result`, `context`, the exclusive source base and tree ID. Use
`candidate-log` to recover the row after a lost reply. A conflict
requires a decision about the source changes. A new preparation
displaces the one it replaces.

```sh
"$forge" candidate-status "$repo" "$ticket"
"$forge" candidate-diff-series "$repo" "$ticket" > changes.raw
"$forge" candidate-series "$repo" "$ticket" > commits.raw
"$forge" candidate-bundle "$repo" "$ticket" > candidate.bundle
```

The raw streams contain untrusted bytes. Review the actual commits
and paths using a suitable viewer. For a Git checkout, transfer the
private candidate bundle and the main history through `base` to an
isolated worker. Never serve this incremental bundle publicly.

## Let an agent review

An agent can review each PR on the forge before it lands. Give the machine
that reviews a key of its own, apart from any key that pushes:

```sh
ssh operator add-key reviewer critic ssh-ed25519 KEY devbox
```

That key reads main and every branch and posts reviews, nothing else. The
reviewer fetches both, reviews the branch's commits, and posts its verdict
for exactly the commits it read, with the text on standard input:

```sh
git fetch forge-review:td.git refs/heads/main refs/heads/work/topic
ssh -T forge-review review td.git refs/heads/work/topic \
  "$tip" "$main" comment MODEL EFFORT < review.txt
```

Here `forge-review` is an SSH host alias for the key. The verdict is
`approve`, `comment` (approved with notes) or `wait` (not to land before
a fix). The last two need a text, of at most 64 KiB. The review is
refused as stale if the branch moved meanwhile, or while the forge has
yet to prepare it on that main; fetch and review again. If main has moved
since the branch was written, read what would land instead of its tip:

```sh
ssh -T forge-review review-bundle td.git refs/heads/work/topic \
  "$tip" "$main" > review.bundle
git fetch review.bundle refs/heads/candidate
```

[A program](#serve-reviews-from-a-devbox) can do all of this, and stops a
review whose push was replaced, landed or deleted meanwhile.

A branch lands [by itself](#land-when-ready) only once such a review of
its newest push says `approve` or `comment`, so connect a reviewer before
you rely on that. A `wait` holds the branch until the author pushes or the
same reviewer reviews again; it never takes your approval back. You can
always land by hand; the history then says that no review allowed it.

If a push is good enough despite its `wait`, accept it. Its full check then
runs in the normal order and it lands once that passes, if you approved it:

```sh
ssh operator accept-review work/topic -- The limit is a note for later
ssh operator accept-review work/topic < reason.txt
ssh operator unaccept-review work/topic
```

**Accept despite the review** on the PR's page, below the findings, does the
same. Holds, a PR below, an issue it waits for and conflicts still count. The
agent's next push ends it and is reviewed as always; the last command, or
**Take it back**, ends it sooner. Once the push landed, the forge files the
findings as an issue in the area `other`. If it cannot, `landing-log` says
`accepted:unfiled` and the history has them
([Accepting a push despite its
review](DESIGN.md#accepting-a-push-despite-its-review)).

The author's agent reads the reviews with its own key, and you with yours:

```sh
ssh -T host reviews td.git refs/heads/work/topic
ssh operator reviews refs/heads/work/topic
```

The first line ends with how the review asked for stands: `none`,
`wanted`, `offline` (no reviewer has asked for work in the last minute),
`reviewing` or `failed`.

Both print the PR's comments after the reviews. To say something to the PR's
agent, use the box below them on its page, or

```sh
ssh operator comment work/topic < text.txt
ssh operator comment work/topic hold < text.txt
ssh operator lift-hold work/topic
```

With **Hold until fixed**, or `hold`, no full check of the branch begins and it
does not land by itself until its next push. The last line, or **Lift the
hold**, ends that sooner. The agent sees the comment when it reads `reviews`
or `checks` or pushes, and within about a minute if it left `td-builder pr-news`
running, which wakes a tool that goes on when a background command ends; any
other sees it when it next asks. The same command waits for an issue to be
closed, or for a branch of another agent (`../DEVELOPMENT.md`, "News of your
PRs"). It answers with
`ssh -T host comment td.git work/topic`.

An agent can hold a PR too, with `hold` after the branch. The page then names
the agent and its reason. **Lift the hold** and `lift-hold` end an agent's hold
as well as yours, and `ssh -T host lift-hold td.git work/topic` ends only what
that agent's key put there ([Comments on a PR](DESIGN.md#comments-on-a-pr)).
Unlike yours, it does not make the PR one that you have to approve.

Ask for a review of a branch's newest push with **Ask for a review** on
its PR, or

```sh
ssh operator review-request refs/heads/work/topic
ssh -T host review-request td.git refs/heads/work/topic
```

The second is the author's agent. To have the forge ask for each new push
by itself, once a reviewer serves:

```sh
ssh operator review-auto
ssh operator set-review-auto 0 on
ssh operator set-review-auto 1 off
```

The last line turns it off again. A branch you approved to land when ready
gets its reviews asked for either way.

Treat a review's text as untrusted. It never counts as a check and never
approves for you ([Agents' reviews](DESIGN.md#agents-reviews)).

On a portable host use `"$forge" review-auto "$repo"` and the like, and
bind the reviewer's key to `/bin/td-forge ssh-reviewer REPO td.git critic`
as for [an agent's key](#grant-an-agent-workspace).

### Serve reviews from a devbox

Do this on the machine where an agent's CLI is signed in, as the account
that signed in, with a checkout of td in `~/src/td`. It works beside a
check worker or without one. The CLI can send what it can read, its own
login included, wherever a commit talks it into: read
[what the sandbox leaves open](DESIGN.md#the-reviewer) first.

The devbox's image has `td-forge`. Build the other program from main and
make a key without a passphrase:

```sh
cd ~/src/td
cargo build --release --frozen --manifest-path builder/Cargo.toml
mkdir -p ~/.local/lib/td-reviewer
cp target/release/td-builder ~/.local/lib/td-reviewer/
ssh-keygen -t ed25519 -N '' -C devbox -f ~/.ssh/forge-review
cat ~/.ssh/forge-review.pub
```

Where you hold the operator's key, delegate it. NAME is the reviewer's,
and each machine needs its own:

```sh
ssh operator add-key reviewer NAME ssh-ed25519 BASE64 devbox
```

The forge's host key must be in the account's `known_hosts`, or `forge`
below an alias in `~/.ssh/config` that names the file. Then write the
configuration, with `HOME` spelled out in the two paths:

```sh
mkdir -m 700 ~/.config/td-reviewer
cat > ~/.config/td-reviewer/reviewer.conf <<'END'
forge td-git@FORGE
project td.git
key /HOME/.ssh/forge-review
builder /HOME/.local/lib/td-reviewer/td-builder
command agy --dangerously-skip-permissions --model {model} --effort {effort} -p {prompt}
state .gemini
state .config/antigravity
model gemini-4-neon-high
effort high
END
td-forge reviewer check ~/.config/td-reviewer
```

Nobody is there to allow the CLI's `git` commands, so its option allows
them all; the reviewer's sandbox is then the only limit on what they do.
Leave the option out if the CLI's own settings allow what a review needs.

`check` prints `ok` for the configuration, the sandbox and the forge. Serve one
request to try the CLI itself, then have the devbox serve them all, now
and after each boot:

```sh
td-forge reviewer serve ~/.config/td-reviewer once
td-forge reviewer enable
```

[Watch and stop it](#run-the-worker-and-the-reviewer-on-a-devbox) with
the check worker. Reviews it had taken when it was cut off are offered
again after 45 minutes, or at once when it serves again. Its log says why
a review failed. After an
update of the machine, build `td-builder` again if the log or `check`
says that the CLI did not start in the sandbox.

After the CLI failed on two different pushes in a row the reviewer takes no
more work, and the forge's **Devboxes** page says **Needs you** beside it
([why](DESIGN.md#when-the-reviewer-needs-you)). `td-forge reviewer status`
there shows what the CLI said last. Mostly its login ran out: start the CLI
yourself, sign in, and run `td-forge reviewer enable`, with the name of the
reviewer if it [has one](#several-reviewers-on-one-machine). The service need not
be stopped for that. For a reviewer in a td-sandbox, sign in with
`td-sandbox shell reviewer` and run `enable` outside. Ask again for a review
that shows as failed.

To have it give several reviews at once, up to four, under the same key,
[stop it](#run-the-worker-and-the-reviewer-on-a-devbox), which lets the
reviews that run finish, add this line to `reviewer.conf.off` and turn it on
again:

```text
parallel 2
```

Update the forge and this machine first: a forge from before this refuses
the second question. The log has a line when each review begins and one when it
ends, with its seconds and the most memory it was seen to hold:
`approve refs/heads/work/topic TIP after 431 s, 812 MiB at its peak`.
Nothing limits that memory, so start with 2, and go on to 3 or 4 only if
as many such peaks fit beside what else the machine runs. The reviews share
the CLI's login and its limits, and its `state` directories.

On another Linux machine build `td-forge` from main too, and run
`td-forge reviewer serve ~/.config/td-reviewer` under a supervisor of
your own.

### Serve reviews from a desktop

The td desktop gives reviews from a td-sandbox of its own
([The reviewer as a service](DESIGN.md#the-reviewer-as-a-service)). The key,
the CLI and its login stay in that sandbox's home, and none of your
directories is shared with it. Read
[what the sandbox leaves open](DESIGN.md#the-reviewer) first: the CLI can
send its own login, and the reviewer's network is this machine's own.

Make the sandbox, and bring a `td-builder` in that was
[built from main](#serve-reviews-from-a-devbox):

```sh
td-sandbox create reviewer
td-sandbox runtime reviewer native-glibc
td-sandbox network reviewer host
td-sandbox run reviewer -- sh -c 'cat > ~/td-builder; chmod 755 ~/td-builder' \
    < ~/src/td/target/release/td-builder
td-sandbox shell reviewer
```

In that shell:

1. Install the CLI in `~/.local/bin` and start it once to sign in. It shows a
   link: open it in your browser outside the sandbox.
2. Make a key as [on a devbox](#serve-reviews-from-a-devbox), give it to the
   forge as `reviewer NAME`, and pin the forge's host key in
   `~/.ssh/known_hosts`.
3. Write `~/.config/td-reviewer/reviewer.conf` as there, with
   `builder /HOME/td-builder` and HOME as `echo $HOME` prints it here.
4. Run `td-forge reviewer check ~/.config/td-reviewer`, and once
   `td-forge reviewer serve ~/.config/td-reviewer once`.

Leave the shell and turn it on:

```sh
td-forge reviewer enable --sandbox reviewer
td-forge reviewer status
```

It now runs after each start of the machine, before anyone logs in, until
`td-forge reviewer disable`. A later `enable` needs no name.

After an update of the machine, copy a new `td-builder` in if the log or
`check` says that the CLI did not start in the sandbox. To change the
configuration, disable the reviewer, wait until `status` says `off`, edit
`~/.config/td-reviewer/reviewer.conf.off` in the sandbox and enable it. To
give a devbox's reviewer back its setup without a sandbox, delete
`~/.config/td-reviewer/sandbox.off` of your own home.

### Several reviewers on one machine

One machine can review with more than one agent's CLI, each with its own
login, key, model and `parallel`. The reviewer that you set up above goes on
as it is, and has no name. Give each further one a name of your choice for
this machine, here `codex`. The forge knows it by the NAME of its key, which
no other reviewer may share:

```sh
ssh operator add-key reviewer NAME ssh-ed25519 BASE64 box2
```

With the same label, the last word, both are in one row of the **Devboxes**
page, each with its own state.

On a devbox, make the key as `~/.ssh/forge-review-codex`, sign the CLI in and
write its configuration in a directory of its own:

```sh
mkdir -m 700 ~/.config/td-reviewers
mkdir -m 700 ~/.config/td-reviewers/codex
cat > ~/.config/td-reviewers/codex/reviewer.conf <<'END'
forge td-git@FORGE
project td.git
key /HOME/.ssh/forge-review-codex
builder /HOME/.local/lib/td-reviewer/td-builder
command codex exec --dangerously-bypass-approvals-and-sandbox --ephemeral --model {model} --config model_reasoning_effort=high {prompt}
state .codex
model MODEL
effort high
END
td-forge reviewer check ~/.config/td-reviewers/codex
td-forge reviewer enable codex
```

A service that runs already starts a `reviewer.conf` within a second of
seeing it; to have it wait, write `reviewer.conf.off` and `enable` it.

On a desktop, give it a td-sandbox of its own, made and filled as in
[Serve reviews from a desktop](#serve-reviews-from-a-desktop) under another
name, such as `reviewer-codex`, also with the runtime `native-glibc` and the
network `host`. Inside, the configuration is
`~/.config/td-reviewer/reviewer.conf` as there, with the `command`, `state`,
`model` and `effort` from above: a sandbox has one reviewer, without a name.
Then, outside:

```sh
td-forge reviewer enable codex --sandbox reviewer-codex
```

`enable`, `disable` and `status` with a name are for that reviewer alone;
`enable` and `disable` without one are for the reviewer without a name.
`td-forge reviewer status` shows all of them. One that fails, needs you or is
off leaves the others as they are. To give a reviewer up, disable it, wait
until its `status` says `off`, delete its directory and remove its key from
the forge.

Each runs its own reviews beside the others', so the memory of all of them
has to fit ([how much one takes](#serve-reviews-from-a-devbox)).

What of the Codex example is **not tried**: nobody has signed in to Codex for
a review, so no review by it has run, neither on a devbox nor in a td-sandbox.
Its options are from OpenAI's documentation of
[`codex exec`](https://learn.chatgpt.com/docs/non-interactive-mode) and of
[its flags](https://learn.chatgpt.com/docs/developer-commands?surface=cli),
and not from a run of it:

- `codex exec PROMPT` writes its progress to standard error and its last
  message alone to standard output, which is what the reviewer reads.
- `--dangerously-bypass-approvals-and-sandbox` turns off Codex's own sandbox,
  which the reviewer's stands in for; whether Codex's would start inside that
  one is unknown. `--ephemeral` keeps no session files.
- `model_reasoning_effort` is a key of its configuration. A word of `command`
  is replaced only if it is `{effort}` as a whole, so the effort stands there
  once more.
- It keeps its login and settings in `~/.codex`, or in the system's keyring
  if its configuration says so, which the reviewer's sandbox does not reach.
  `codex login --device-auth` signs in without a browser on the machine.

Put the name of a model that your account has for MODEL. `check` says whether
the program starts in the sandbox as the one file that it sees of it;
`td-forge reviewer serve DIR once` is the first real try.

### Ask for reviews by another model family

You can have a review count only if it is by a model of another maker than the
one that wrote the change. First say who is of which family, a word of your
choice that you use the same way for both roles:

```sh
ssh operator families
ssh operator set-family agent t14s-claude anthropic
ssh operator set-family reviewer critic google
ssh operator set-family reviewer codex openai
```

`families` lists every agent and reviewer, with `-` for one that has none yet.
An agent reads the same with `ssh -T host families td.git`. The family
belongs to the name that the keys share, whatever the model says of itself, so
agents with different models need [names of their
own](#give-an-agents-key-another-name). Say it again when a name's model
changes: it counts at once, for open PRs too.

Then turn the rule on. It prints what would wait as things are:

```sh
ssh operator cross-review
ssh operator set-cross-review 0 on
ssh operator set-cross-review 1 off
```

The last line turns it off again, and then any one review allows.
While it is on, a PR whose authors are all of one family needs a review of
another. One whose authors are of several, or that you or an agent without a
family pushed to, needs reviews of two families. So connect reviewers
of at least two. A `wait` of any reviewer holds a PR as always.

A PR that no connected reviewer can review waits, and its page, the queue and
`reviews` name the family that is missing. Connect one, accept the push as it
is with `accept-review`, or land it by hand
([Reviews by another model family](DESIGN.md#reviews-by-another-model-family)).

On a portable host use `"$forge" set-family "$repo" agent NAME FAMILY` and the
like.

## Approve and land

After reviewing the changes and both passing reports, the integrator
can approve this particular result. To send it back instead, use
[`mark-review`](DESIGN.md#private-review-triage) with `changes`.

```sh
"$forge" check-status "$repo" "$branch" "$pin" "$context"
"$forge" check-status "$repo" "$branch" "$pin" "$ticket"
"$forge" approve "$repo" "$ticket" "$result" "$full" "$full_digest" "$record" "$record_digest"
```

The first line prints the attempt and the evidence to give as `full` and
`full_digest`, the second those of a split policy's result check. Without
that policy, give `0 -` for the last two.

A separate step advances main. If any inputs moved, return to the
queue. This approval never carries over to a different ticket; a
[standing approval](#land-when-ready) does.

```sh
"$forge" land "$repo" "$ticket" "$result"
"$forge" candidate-status "$repo" "$ticket"
"$forge" landing-log "$repo"
```

After an uncertain reply, inspect status and the log before retrying.
A landed prefix leaves its remaining work in the queue. The branch ref
remains available for a later push.

### Land when ready

To let the forge land a branch, give it a standing approval, before or
after its checks pass. You do that once:

```sh
ssh operator land-when-ready "$ticket" "$result"
ssh operator standing-approvals
```

To approve all that waits for you, press **Land all when ready** at the top
of the queue. It takes the PRs that the page shows with a **Land when ready**
button, also those whose checks still run or whose review asks to wait, and
answers with what came of each. A PR that arrived since is not among them.
Over SSH, `--all` prints the list that it takes and approves it, and several
names approve only those:

```sh
ssh operator land-when-ready --all
ssh operator land-when-ready work/first work/second
```

`prepare-live` lands it when every required check passes on the exact
result and [agents' reviews](#let-an-agent-review) allow it. When several
approved branches need a check, your builders check up to eight of them
together, and one pass lands them all, in order; the list shows
`await-group` for each. A branch approved meanwhile joins the next group.
A check that fails once and passes on the second run counts as passed, and
the PR's page says so and names what failed first
([a second run](DESIGN.md#a-second-run)). If the group fails, its branches
are checked in halves until the bad one is found, so the good
ones still land. The check starts over when you land another branch by
hand, except the group's next one, and when a branch of the group is
pushed, held, canceled or told to wait
([a group](DESIGN.md#a-group)).

A single branch keeps its own check. If main moved after that passed, it
runs again on the new candidate, and the list shows `await-main` until
then; you can still land it by hand on the earlier pass.

Whatever is pushed after your approval is covered too: any file, any size,
any author. It can land without you having seen it. What it needs is a
pass of the full check and an [agent's review](#let-an-agent-review) of
that very push ([standing approval](DESIGN.md#standing-approval)). To look
at the rest first, hold the branch or cancel the approval.

The approval lasts until the branch has landed, you cancel it or decide
otherwise on the branch, or the branch is deleted or replaced with
`update-refs`. Until the branch lands, `standing-approvals` and the PR page
say what it waits for, in the same words: the list has them on the `waits`
line under each approval. A failed check, a `wait` or a conflict with main
waits for a push; `await-review` waits for a reviewer. A failed check may
pass on a retry. For `fail-main` the check's key and job come before the
branch's place in the line:

```sh
ssh operator retry-check "$suite" "$prepared" "$job" fail
```

A check that lost its builder twice ended without a result. It is not run
again by itself, and its branch leaves the line. Once the builder is well,
retry it with `canceled` in place of `fail`; the queue's badge leads to
the log of that job, whose address ends in the job's ID.

The next free builder then takes the check. The answer `waiting` names the
branch, the push, the check's key and the attempt. A refusal says why: another
attempt came since, the push, main or the approval changed, or nothing may
land by itself now, as while the branch is on hold, its review asks for a
fix, it waits for an issue or landing is paused. Lift that first, then retry.

Take back one approval by the ID the list prints first, or stop all
automatic landing and start it again:

```sh
ssh operator cancel-landing "$approval"
ssh operator pause-landing
ssh operator resume-landing
```

Approved branches form one line, the oldest push first; checks and
landings follow it, and the list prints each branch's place last. Move
one to the front, or keep one out until you release it:

```sh
ssh operator front-landing "$approval"
ssh operator hold-landing "$approval"
ssh operator release-landing "$approval" "$ticket"
```

A branch on hold does not land and is checked after all others, and approving
it again does not end the hold ([the line](DESIGN.md#the-line)).
An approval is also on hold while the PR has commits that another PR was
the first to push and that you did not see when you approved, as when the
branch below is closed; the list then says `took COMMIT BRANCH` under it.
Look at the PR and release it with the ticket of that candidate, the list's
PREPARED, to approve them too. Without a ticket only your own hold ends
([commits that change hands](DESIGN.md#commits-that-change-hands)).

The queue, a PR's page and `checks` say why a push is not checked yet: it
waits for a builder behind so many others, you or an agent hold it until a
fix, a review asks for a fix, it waits for an issue, or its commits are over what a check
takes. A push that a review sends
back gets no full check until it is pushed again or that reviewer thinks
otherwise; to check it anyway, retry its last check, or land it without
([the order of checks](DESIGN.md#the-order-of-checks)).

The [review site](#make-a-decision) does all of this too. A pause keeps
every standing approval and ends the checks that only a single branch's
automatic landing waits for. A group's check goes on, and it lands once
you resume. `landing-policy` shows whether main has a valid policy; without
one nothing lands automatically, and each branch is checked by itself for
you to land by hand.
`review-audit` says whose standing approval landed a candidate.

### Let the policy approve agents' pull requests

With the line `approve-agents` in main's `auto-land.policy`, a pull request
that an agent pushed counts as approved unless it touches a path that a line
`keep PATH` lists ([approval by the
policy](DESIGN.md#approval-by-the-policy)). The checks and the review stay
as they are. A pull request that needs you says "Waits for your approval"
with the reason, and `approvals` lists it as `asks`.

An older forge takes these lines as an error and stops all automatic
landing. So keep this order:

1. Land the forge that knows them, and update the machine.
2. Check that `ssh operator landing-policy` answers `valid owner-approves`.
   An older forge says only `valid`: then the update is not through.
3. Land the change of `auto-land.policy`. You approve that one yourself, as
   every later change of the file.
4. `landing-policy` now answers `valid approve-agents`.

An older forge does not know who the policy is. It would take an approval
that the policy gave for yours, which lasts whatever is pushed. So before
you go back to one:

1. Land the file without the lines `approve-agents` and `keep`.
   `ssh operator landing-policy` then answers `valid owner-approves`.
2. Wait for the next landing pass, which ends every approval by the policy,
   also one on hold and one whose branch conflicts with main. It does so
   while landing is paused, too.
3. Check that none is left. No approval in this list may have the actor
   `policy`, which stands after the branch and the candidate:

   ```sh
   ssh operator standing-approvals
   ```

   If one stays, take it back with `cancel-landing` and the ID that the
   line begins with.

Do not go back while the file is missing or `landing-policy` calls it
malformed. Then nothing lands by itself, but the approvals are all still
there, and the older forge would use them once the file is right.

To take one pull request out, hold it, which lasts until you release it. Or
cancel its approval or reject it: then the policy does not approve that
branch again until you approved it yourself and it landed. A comment of yours
that holds the push does the same, unless you lift that before the next push. To
stop them all, land the file without `approve-agents`, which ends the
approvals the policy gave and keeps yours, or use `pause-landing`, which
works at once.

### Land without checks

A full check can take hours. When a candidate's commits already passed
checks elsewhere, as in a catch-up of work that landed on another
forge, or when you decide to make an exception, override the check
requirement for that one candidate. Review the changes first: the
override replaces only the passing checks, not your review. Once the
checks pass, approve normally; an override is then refused.

```sh
ssh operator override-checks "$ticket" "$result" Landed on the old forge
ssh operator approve "$ticket" "$result" 0 -
ssh operator land "$ticket" "$result"
```

The reason is required, one line of at most 200 bytes, and stays in
`review-audit`, the review page and its decision history with your
actor and the time. The override cancels the candidate's running
checks and frees their builders. A KVM worker whose job it canceled stops
its guest within about two minutes and takes new work with the `settled`
diagnostic; any other finishes the check first, and the forge discards
the report. The override binds this ticket only: a new
push or preparation needs a new override, and nothing lands until you
approve and land.
`landing-log` marks such a landing with `0 - override`.

To land several branches like that, name them in the order in which they
are to land, and give the reason after `--`:

```sh
ssh operator land-now work/first work/second:1a2b3c4d5e work/third -- Passed on the old forge
```

For each it overrides the checks, approves and lands, and prints a line for
each step. In between it waits until the forge has prepared the next one on
the new main. Name a PR on another after the one below it. With a colon and
at least 7 digits of a commit, a newer push of that branch is refused;
without them it takes the newest push and prints which one that is. A wrong
name or push ends it before anything lands. Later it stops at the first
branch that cannot land, as for a conflict, says why, and lists those it did
not try. Repeat the same command once that is settled, or after a lost
connection: it goes on from where it stopped. It also lands a branch whose
review asks to wait, and says so
([landing by name](DESIGN.md#landing-by-name)).

`override-checks`, `approve`, `land` and `land-when-ready` take a branch's
name too, in place of the ticket and what follows it:

```sh
ssh operator land-when-ready work/first
ssh operator override-checks work/first Landed on the old forge
```

In the browser, open the review and expand **Land without checks**.
Enter the reason and confirm: this overrides, approves and lands the
displayed commits together. A PR overridden over SSH shows
**Approve and land on main** instead.

### Catch main up to an existing history

When a project moves onto the forge from another remote, main must
reach that remote's main, the target, before its writers switch. First
[update the forge](#update-the-forge), grant each writing machine an
[agent key](#grant-an-agent-workspace), and freeze the old remote so
the target stops moving. Every mirror already registered must read
`current`.

Land the target as one ordinary branch. Main must be an ancestor of
it, the range between them must hold at least one commit and no merge,
and it must fit the [series limits](DESIGN.md#commit-series): 1,024
commits and 16 MiB of commit bodies. Check, then push with an agent
key:

```sh
git merge-base --is-ancestor "$main" "$target"
git rev-list --count "$main..$target"
git rev-list --merges --count "$main..$target"
git rev-list "$main..$target" |
    git cat-file --batch-check='%(objectsize)' |
    { n=0; while read -r s; do n=$((n + s)); done; echo "$n"; }
git push agent:td.git "$target:refs/heads/catch-up"
```

A count of 0 means main already is the target: there is nothing to
land, and the forge would block the branch as `empty`. Main is the
common base, so the candidate keeps every original commit and ID
([candidate commits](DESIGN.md#candidate-commits)) and landing
fast-forwards main to the target. The range already passed its checks
on the old remote, so [land it without checks](#land-without-checks)
rather than waiting hours for the builders, or [set main to the
branch](#set-main-to-a-branch) directly. Register a destination
that already holds the target with the landing that reaches it, giving
that landing's previous main as the old main; it records the landing
`observed` without sending.

A longer range lands in successive prefixes, each a branch pushed at
an intermediate commit and landed before the next, and the landing
that reaches the target is the last. A mirror already registered then
must hold the old main, not the target: one holding the target reads
`diverged` at the first intermediate landing.

Then point each clone's `origin` at the forge. The forge places a
pushed branch from the main it recorded at or before where the branch
leaves main's history, looking only at that commit and the 63 first
parents before it. A branch of the old remote that forked 64 or more
first parents past the old main, or past a prefix's landing, is
refused with `history meets no tip of main`; rebase it onto the new
main and push again.

### Set main to a branch

Use `set-main` when main should become exactly what a branch holds,
with no new checks, approval or rebase: to catch main up to history
that already passed on a pushed branch, to recover from a bad
landing, or to rewind or rewrite main as a deliberate exception.
Prefer an ordinary landing, or [Land without
checks](#land-without-checks), whenever the work should still be
replayed onto main and reviewed as a candidate.

Read main's current tip first. It is the lease: if anything lands in
between, the command fails and changes nothing.

```sh
ssh operator show-ref
ssh operator set-main refs/heads/catch-up "$main" Catch up with the old forge
ssh operator landing-log
```

The branch must already exist on the forge, usually pushed by an
agent. Main becomes its exact tip, and the
branch is retired as after a full landing. The reason is required,
with the same rule as an override, and stays in `landing-log`, which every
agent can read, in
`review-audit` given the entry's ID, and on the review site's
repository details with your actor and the time. Open candidates go
stale; the queue prepares them again from the new main. Agents fetch
the new main and push on top of it as usual; a workspace still
holding rewritten history should start again from the new main.

Every mirror publishes the move in order with the landings. A
fast-forward needs nothing special. A rewrite is published with a
lease on the previous main: the destination updates only if it is
still at that tip, and receives the whole snapshot. A destination
that refuses non-fast-forwards, such as a hosted repository with
branch protection on main, shows `refused` in `mirror-status` and
on **Publication status**. Nothing retries it on its own, and a
publisher service for that destination stops. Allow the update on
the destination, then send it with `ssh operator publish NAME ID
RESULT ATTEMPT` using the latest ATTEMPT. The appliance restarts its
publisher once the mirror is no longer refused.

### Repack main

Main's stored packs count against [main's room](#watch-mains-room). Landings
written before delta storage or compressed entries, and promoted
branches pushed with weak compression, can leave far more bytes than
main's history needs. `repack-main` rewrites what follows main's
first pack into one pack of the same history without moving main,
compressing afresh any whole entry stored no smaller than its object:

```sh
ssh operator repack-main
ssh operator ref-log
```

It prints the bytes main's packs held and the new pack's size, and
`ref-log` shows a main entry whose old and new tips are equal. Run it
once after deploying a forge with delta landings or compressed
entries, and again when `main-size` reports 75%. A main already in one
pack is refused with
`main is already one pack`, and a repack that would not shrink main
with `a repack would not shrink main's packs`; neither stores
anything. Main's first pack, which after a repack is that repack's
own, is copied as it is, so what an earlier repack consolidated keeps
the form it was stored in.

The old packs stay on disk, so budget the new pack's size for each
run. It is safe to interrupt: main changes only in the final
transaction, and a rerun stores the same pack. If a landing commits
while the repack runs, the repack fails stale and changes nothing;
run it again. A landing that starts during the repack may fail stale
the same way; run `land` again. Approved candidates stay valid, since
main's tip does not move. Clients holding an older main fetch main
whole once afterwards. Repacking does not shrink main's closure
([Repack main](DESIGN.md#repack-main)).

### Review in a browser

Use a dedicated private HTTPS origin with its own process account.
The review process needs the operator's private
repository and td-db socket. Keep publisher credentials and worker
access separate.

#### Pair a browser over SSH

Run the persistent handler under the forge identity with a fixed
`TD_FORGE_RUN`. Use a separate private runtime directory for the
gateway socket. See the [private protocol](DESIGN.md#paired-private-review)
for the matching SCGI fields and directory permissions. Select
`--session-cookie __Host-td-review` on the
[private gateway](../td-https/DESIGN.md#deployment).

```sh
td-forge review-scgi /srv/forge/private review.example.org alex /run/td-review
```

On your own browser check the private HTTPS address, then choose
**Get pairing code**. Run the command shown on that device. Never
approve someone else's code. On the td appliance use your own SSH
client and the appliance's SSH hostname. The command cannot tell a
mistyped or expired code from a good one; the browser then answers
**Pairing incomplete**.

```sh
ssh td-git@review.example.org pair-review "$code"
ssh td-git@review.example.org revoke-review
```

Use the first command to pair. Within five minutes choose **Continue
to reviews** on the same device. Pair only a trusted browser. It can
approve and land changes for 24 hours from that step. Activity does
not extend the session. **Sign out** ends access in that browser.
Restarting the handler or using the second command revokes every
device and pending request. On other Linux hosts run
`td-forge pair-review /run/td-review "$code"` or
`td-forge revoke-review /run/td-review` as the trusted handler user.
Only the SSH operator changes builder priority and capacity in this
deployment.

#### Check the forge's keys

Open **Keys** in the private review queue. Compare a public SSH key
with its full fingerprint using `ssh-keygen -lf KEY.pub`. Refresh the
page after changes. The page lists registered review passkeys by
fingerprint and excludes pending registrations. On the td forge image
it also lists SSH operators, delegated keys with their labels, publisher keys, the
forge host key and pinned destination hosts. Machine login and system
administration are separate roles. A key shared with either role is
shown for its forge role only.

Change delegated keys with [`add-key` and
`remove-key`](#build-a-td-forge-disk). Add a replacement and test it
before removing the old key, and close existing sessions.
Compare publisher fingerprints with repository grants at each peer.
Check host pins against a trusted console before changing them.
No access changes are available from the inventory.

#### Sign in with a passkey

The td appliance offers passkeys alongside SSH pairing. On other hosts
enable them by appending `--passkeys /srv/forge/review-passkeys` to
`review-scgi` above. Choose an exclusive private directory under a
trusted existing parent separate from the repository and runtime directories.
Start the database first. Leave the option off to keep SSH pairing alone.

1. Visit the private HTTPS address yourself. On the sign-in page,
   select **Set up a passkey** and then **Create passkey**. Use a
   trusted browser with JavaScript and a discoverable ES256 passkey
   that requires local verification. Keep your SSH key for recovery.
2. Check the hostname again. Within five minutes of starting setup,
   run `ssh td-git@review.example.org register-passkey CODE` using the 32 hex digits
   shown on your browser. Never register a code sent by anyone else.
   On other hosts run `td-forge register-passkey /run/td-review CODE`
   as the handler user. Then choose **Register passkey** in the same
   browser, still within the five minutes. If the page returns, the
   code it shows is not approved.
3. Choose **Use a passkey**, then **Sign in with passkey**. Verify
   on your device to open a 24-hour review session. Repeat this last
   step for future sign-ins. A passkey can approve and land changes
   as the configured integrator. Trust any service that syncs the key.

Enroll up to eight keys. Keep the SSH pairing option for older browsers,
unsupported authenticators and responses exceeding the form size limit.
Signing out, restarting the handler and running `revoke-review` leave
registered passkeys available for another sign-in.

If a device or synced account is lost, run
`ssh td-git@review.example.org revoke-passkeys`
immediately. On other hosts run `td-forge revoke-passkeys /run/td-review`.
This removes **all** registered passkeys, browser sessions and pending
requests. Delete stale keys from your authenticators and repeat setup
for each trusted key. A lost response or sync error can leave a change
visible. If enrollment is uncertain or revocation fails, keep the
gateway offline until a reset succeeds and enroll again.

Credentials live outside the logical backup. Stop the handler before
a database restore. Keep the review gateway offline, start the handler
on the recovered database and run the same reset before reopening.
Do this also when changing the integrator. A handler started for a
different hostname than the one its passkeys were registered for
removes them all itself before serving. Never copy an older credential
file back into service.

#### Existing authenticated CGI gateway

For example, mount this fixed command at
`https://review.example.org/` with a fixed `TD_FORGE_RUN`. Do not
derive arguments from requests. Disable static file serving, caching
and any other applications there.

```text
/opt/td-forge review-cgi /srv/forge/private review.example.org alex
```

The gateway must authenticate every request with expiring sessions,
authorize the configured integrator for this repository and set
`REMOTE_USER=alex` from that identity. Set `HTTPS=on` only for HTTPS.
Require the exact host in `HTTP_HOST`. Never accept client-supplied
assertions of identity or scheme. Keep the CGI command inaccessible
except via this gateway. See the
[full contract](DESIGN.md#private-review-cgi) before enabling access.

Pass the request method and raw query, with empty `PATH_INFO` or
`/`. Forward browser Origin and Sec-Fetch-Site as `HTTP_ORIGIN` and
`HTTP_SEC_FETCH_SITE` without filling in missing values. Reject
ambiguous framing or duplicate headers. Pass the exact form type
and byte count in `CONTENT_TYPE` and `CONTENT_LENGTH` and the POST
body on stdin. Limit it to 1024 bytes. Forward CGI status, headers
and body. Set time, concurrency and memory limits. Allow each request
memory for two 64 MiB blobs: counting lines on a PR or commit page and
comparing them on a file page each hold a pair at once. Every page has
an exact `Content-Length`. Test the gateway's login, expiry and
isolation with a disposable repository first.

#### Make a decision

1. Open the queue. Each branch shows its tip's short commit ID, when it
   was prepared and one status, for checks only the step that matters
   now, such as **Check running** or **Result check waiting**, linking
   its log or what it waits on. Choose a prepared push and check
   whether the selection covers the entire branch or just a prefix.
   Preparation and check reporting still use the commands above.
   **Repository details** explains the active rules. In split mode a
   clean replay can reuse the submission check. The result check
   still verifies the exact commits proposed for main. Where main
   changed other lines of the same files, the forge combines both and
   the page says so. If its checks passed before that, it lands only
   with **Land when ready**, after the full checks pass on the
   combined result, or after a rebase onto main. A review of the push
   still counts: no agent reads the combined text again. The suite ID
   identifies which tools, inputs and rules produced the checks.

   A PR on top of another open one is listed under **On another PR** with
   the branch it lands after. Its page links that PR and shows only the
   commits on top of it. **Land when ready** can be given at any time and
   lands it after the one below. Landing it by hand waits for that one.
   **Conflicts with BRANCH** means that its author has to rebase it on
   that branch.
2. Review the PR page from the top. The change summary's counts cover
   the combined diff against main. Below it, **Files** lists each changed
   file with its lines added and removed. Tap one to read it. On its page
   **Next file** and **Previous file** stay at the bottom of the window,
   and **All files** leads back to where you were in the list. On a
   keyboard `]` and `[` do the same, though not in td's own browser, where no
   script leads to another page. After the last file a link leads to
   the decision. Any text can be read, however large: **Next lines**
   leads on through a long file, and **Whole file** adds the lines that
   did not change.
   `binary`, `not UTF-8` and `submodule` mark a change without lines,
   and the file's page says what it is. `not counted` and `not read` mark
   a file past what the list reads: its own page still shows it.
   Below the files, each of the first 200 commit subjects opens that
   commit's page, and **more in series** opens the next. That page shows
   the commit's message and files the same way, with
   **Previous commit**, **Next commit** and **Back to PR**. Below the commits,
   under **Checks**, compare retained reports to the evidence
   digests in **Check details**. Follow **Ready report** to see the
   tested inputs, elapsed time and output. For a reused
   pass, compare the original PR with the new result and inspect
   the new record check. Open **Review details** for the main and
   result IDs. To look into binary content, fetch the branch and open it
   on your own machine.
3. Choose **Approve and land on main** to accept the displayed commits
   and advance main together. For a prefix, later commits stay queued.
   The page says beforehand how many other approved PRs then need the full
   check on the new main. Without the button it says why there is none.
   If the PR already has an approval, choose **Land on main**.
   The browser then opens the PR's decision history, which says it
   landed and names the commit. Publication to mirrors is separate.
4. To approve before the checks finish, choose **Land when ready**, once,
   on the PR page or in the PR's row on the queue. The PR lands by itself
   when its newest push passes its checks and an agent's review allows it,
   [whatever is pushed](#land-when-ready) meanwhile. Both pages say what
   it waits for, such as **Lands when checks pass and an agent's review
   allows it**, **Waiting for a fix: a review asks for one**, **Waits for
   #1001** with an issue's title, or **Waiting
   for the full check on the current main**, which is due again whenever
   main moved after the PR's checks passed. **What changed since you approved**
   shows only that difference and the commits you have not approved; it
   holds nothing up. If the full check failed on the current main, the PR
   is under **Failed checks** and warns you beside **Approve and land on
   main**. **Cancel automatic landing**, or **Cancel** in the row, takes
   the approval back, and **Pause automatic landing** on the queue stops
   all of them until you resume. The queue starts with these PRs in the
   order they are checked and land. **Move to front** puts one before the
   others, with the PRs it is on top of, and **Hold** keeps one out, with
   those on top of it, until you choose **Release**; in the
   row they are under **Change its place**. Several of them are checked at
   once: each says **Checking together with** the others, and where landing
   a PR by hand would start that check over, a line above the buttons says
   so. The decision history says **Landed
   automatically**, under whose approval, and which PRs were checked
   together.
5. To stop a review, open **Other decisions**. Deferring, requesting
   changes and rejecting apply to the entire submission and withdraw
   approval. They leave refs unchanged. To send saved comments, use
   [the task feedback action](#return-line-comments-to-a-workspace).
   To reopen the same revision, mark it pending with the CLI and
   prepare a new ticket.

Every branch in the queue leads to its changes, also a draft and one that
conflicts, waits, was closed or is not prepared yet. Where the PR itself does
not open the page shows the push as it is and names the commit it is compared
with. The link to a PR that has landed or was replaced leads there too.

On a conflict, reopen the queue. If a reply is lost, reopen the old
review link and follow **Decision history** before trying again.
It shows the approval evidence, browser actor and whether it landed.
**Same branch** links adjacent prepared pushes and repeated
preparations of one push. Check the grant and task before
assuming the same agent submitted both. **Latest preparation** may
already be stale. Use the queue for current work. The same records
are available over SSH.

```sh
"$forge" review-audit "$repo" "$ticket"
"$forge" candidate-status "$repo" "$ticket"
"$forge" landing-log "$repo"
```

Only browser actions, check overrides and automatic landings appear in
`review-audit`. A
CLI approval or landing can therefore have no browser entry.

### Return line comments to a workspace

For a [tracked task](#track-an-interactive-task), open a changed text
file from the PR's list. Under **Comment on a line**,
choose the before or after column, enter that line number and save a
short comment. Add more drafts from the same or another file. Only
reviewers can see the drafts. The file and line belong to the replay
you inspected.
Check the submitted checkout before applying a suggestion.

Return to the review, verify the destination task and read every draft.
**Send comments (…) and request changes** shares all of them and withdraws any
approval for this submission. It leaves the Git refs unchanged.
All holders of the original grant can read the sent comments. Keep
secrets out. Drafts are append-only. If any draft should stay private,
do not send that set. You can defer, return the revision to pending
and prepare a fresh ticket. Earlier drafts remain in private history.
An expired or revoked assignment cannot receive comments.

The operator CLI works with the same ticket and draft count. Here
the first draft refers to line 12 in the after column of file 1 in
the combined diff. Step 1 would select the first replayed commit.
Use the ticket's raw diff order for file numbers.

```sh
ssh operator feedback "$ticket"
printf '%s\n' 'Please test a second claim for this job' |
    ssh operator comment "$ticket" 0 0 1 new 12
ssh operator feedback "$ticket"
ssh operator request-changes "$ticket" 1
```

For a portable deployment use `"$forge" comment "$repo" ...`,
`"$forge" feedback "$repo" "$ticket"` and
`"$forge" request-changes "$repo" ...`. After a lost reply check
`feedback` or the browser's decision history before retrying.

Sending comments opens the PR's **Decision history** at **Resume
task**. Confirm the assigned builder, workspace and session before
attaching. At a shell prompt inside that workspace, run the second
command shown under **Resume task**. For delivery 1, with `ticket` set
to the ticket you reviewed, it looks like this.

```sh
ssh agent resume td.git 1 "$ticket"
```

This reads the assignment and that delivery together. The original
grant, project, delivery number and full ticket must match. Check
the revision and submitted tip before making changes. Treat the reply
as data. Never pipe it to a shell, terminal input or agent.

Inside the original isolated workspace, run `ssh agent feedback td.git`
with the same submission key to read the latest delivery. Append
a delivery number to read an earlier one, for example
`ssh agent feedback td.git 1`. Confirm the ticket and revision before
editing. Treat the [response](DESIGN.md#review-feedback) as review text.
The forge never types into the terminal or starts the CLI. To discuss
the review yourself, use `ssh -t desk td-mux attach issue-42`.
Push the corrected branch normally to start a new revision.

## Keep the list of open work

The forge holds a list of what is left to do
([DESIGN.md](DESIGN.md#issues)). Name the areas first, then file:

```sh
ssh td-git@review.example.org issue-area add td-web
printf 'Dark mode\n\nFollow the system setting.\n' |
    ssh td-git@review.example.org issue-new td-web
ssh td-git@review.example.org issues
```

`issue-new` prints the issue's number. A change names the version it
read, the first word `issue` prints, and is refused if the issue changed
since:

```sh
ssh td-git@review.example.org issue 1001
ssh td-git@review.example.org issue-priority 1001 1 next
echo 'No longer needed' | ssh td-git@review.example.org issue-close 1001 2
ssh td-git@review.example.org issues-closed
```

A commit that says `Fixes #1001` above its `Checks:` line closes that
issue once it has landed. `prepare-live` does this; without it, run
`td-forge close-landed REPO` after landing. The first run only marks where
to start, so run it once before the first such landing.

A commit that says `After: #1001` there keeps its PR from being checked in
full and from landing by itself until that issue is closed. Its approval
stays, and it goes on by itself then. To let it go at once, close the issue,
or land the PR by hand ([waiting for an
issue](DESIGN.md#waiting-for-an-issue)).

An agent claims an issue for its branch before it starts, and the list
shows the branch. A claim ends by itself after a day without a push. To
end one sooner:

```sh
ssh td-git@review.example.org issue-release 1001
```

On the review site, **Issues** on the queue page opens the same list, to
file, sort, search, edit and close in the browser.

A forge run by hand takes the same commands with its repository first, as
in `td-forge issues REPO`. Do not put a decision or a reason into an
issue: closed ones are deleted in time, and those belong in git.

## Publish main to Git remotes

Each landing queues an update for every registered destination.
The operator decides when to send it. Check that the destination may
receive all history reachable from the result. Use one name per destination,
such as `primary` and `backup`. Names and their command bindings
are permanent. Keep a private record of each exact command.

The following example assumes a trusted SSH host alias `forge-primary`
with a preconfigured identity and host key, a fixed repository path,
and a noninteractive Git receive-pack service. Choose the actual
absolute path to SSH. Keep credentials out of arguments. Run each
publication under a supervisor with a deadline for the whole process
group and allow only one job per destination. Enforce the deadline on each transport, including in live mode.

Pick the first completed landing to publish from `landing-log`. Use
its ticket, result and AGAINST as `ticket`, `result` and `old`. Check
that the remote main is at that old tip. For a new destination with
no main, use `-` for `old`. Registration makes no connection.

```sh
"$forge" add-mirror "$repo" primary "$ticket" "$result" "$old" -- \
    /usr/bin/ssh -T -oBatchMode=yes forge-primary "git-receive-pack 'owner/repo.git'"
"$forge" mirrors "$repo"
```

Repeat registration separately for each backup. To try a local bare
peer instead, use the absolute path to `git-receive-pack` followed by
the absolute repository path in place of SSH and its arguments.
Supply the same arguments after `--` every time.

Read the [status fields](DESIGN.md#mirror-destinations). For a
pending row, check the next ticket and result against the landing
log. Set `previous` to ATTEMPT, initially zero.

```sh
"$forge" publish "$repo" primary "$ticket" "$result" "$previous" -- \
    /usr/bin/ssh -T -oBatchMode=yes forge-primary "git-receive-pack 'owner/repo.git'"
"$forge" mirror-status "$repo" primary
"$forge" mirror-log "$repo" primary
```

Success confirms the exact tip on that peer. Check the other peers
individually. A `current` row records the last confirmation. It
doesn't detect later changes made outside the forge.

### Schedule publication for one destination

If every future landing may go to this peer, put this command on
its own timer under the same supervisor. Keep the registration
arguments unchanged. Each invocation authorizes up to 32 pending
landings for this destination. It is safe to invoke when current.

```sh
"$forge" publish-queue "$repo" primary -- \
    /usr/bin/ssh -T -oBatchMode=yes forge-primary "git-receive-pack 'owner/repo.git'"
```

Or run a persistent publisher per destination. Keep the transport
and its exact arguments from registration. For example, supervise
the following as a foreground service for the primary destination
and another independently for the backup.

```sh
"$forge" publish-live "$repo" primary 5 -- \
    /usr/bin/ssh -T -oBatchMode=yes forge-primary "git-receive-pack 'owner/repo.git'"
```

On a transient failure the next pass resumes at the first
unconfirmed landing. So it does after a send whose publisher ended, as in a
restart. Stop the service or timer and investigate a divergence or a
restore. The private review queue names each mirror that is behind and links to
**Publication status**: for each mirror, "main at" the short commit
it last confirmed and when, the latest attempt's time and outcome
when it did not confirm ("Last try TIME, failed: ..."), "Sending
since TIME" while one is in flight, and the next entry to send.
Attempts and confirmations recorded before the store's version 9
show "before times were recorded". Full commit IDs are under
**Commit IDs**; the attempt number `publish` takes is in
`mirror-status`. That page reads local records only.

### Catch up or recover

To send several already landed changes, review the pending range
first. Select the last ticket and result to publish within the
next 32 landings. Read the latest ATTEMPT into `previous`.

```sh
"$forge" publish-through "$repo" primary "$last_ticket" "$last_result" "$previous" -- \
    /usr/bin/ssh -T -oBatchMode=yes forge-primary "git-receive-pack 'owner/repo.git'"
```

On failure, earlier confirmations stand. Inspect status, the attempt
log and the remote. Stop any old publisher before retrying.

- A `retry`, and a `sending` whose publisher has ended, need nothing where
  a timer or persistent publisher runs. Otherwise, or past a publisher that
  hangs, use `publish` with the next ticket, result and latest ATTEMPT. It
  checks for an already applied update before sending any objects.
- For `diverged`, investigate the unexpected remote history. Resolve
  the discrepancy before using single-ticket publication. Never
  force the remote back to the local tip.
- For `refused`, the destination rejected a
  [rewrite of main](#set-main-to-a-branch). Allow it there, then use
  `publish` with the same ID, result and latest ATTEMPT.
- For `restore`, stop all old publishers. Check each destination
  against the recovered log. Use its own last status field as
  `token` to probe and re-enable just that destination.

```sh
"$forge" resume-mirror "$repo" primary "$token" -- \
    /usr/bin/ssh -T -oBatchMode=yes forge-primary "git-receive-pack 'owner/repo.git'"
"$forge" mirror-status "$repo" primary
```

A successful probe leaves the remote untouched. If the remote is
several landings ahead, recover a consistent backup before resuming.
See [restore reconciliation](DESIGN.md#resuming-publication-after-restore).

## Export a standalone snapshot for offline use

Check that the entire reachable history may be public. Export the
logged result of a landing and import it into a fresh directory.
Use an absolute path for `fresh_snapshot`.

```sh
"$forge" landed-bundle "$repo" "$ticket" "$result" > landed.bundle
"$forge" verify-bundle landed.bundle
"$forge" import-bundle landed.bundle "$fresh_snapshot"
```

Verify a clone of the snapshot before switching readers. Check the
advertised ref, its tip and the complete history. Use paths without
shell metacharacters or spaces for this example.

```sh
git clone --bare --no-local --upload-pack="$forge upload-pack" \
    "file://$fresh_snapshot" "$consumer"
git -C "$consumer" show-ref
git -C "$consumer" fsck --strict
```
