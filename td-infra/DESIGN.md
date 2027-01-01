# td-infra

td-infra is a host CLI for an agent operating a td deployment: a forge on
Google Cloud, which this document describes, or a [mail server on
Azure](MAIL.md). To run it as
an agent, see [Run td-infra as an agent](OPERATING.md). Its profile
module validates inputs and renders bounded provider requests. The CLI
owns the files, standard streams and local VM check. Build from the root
of a trusted checkout with `cargo build --release --frozen --manifest-path
td-infra/Cargo.toml`. Use the binary under `td-infra/target/release/`.

Start with the [qualification runbook](QUALIFY.md). Check [enrollment
and disk layout](PREFLIGHT.md) before packaging. See [logical
backups](BACKUP.md) and [monitoring](MONITOR.md) for recurring jobs.

## Named contexts

```sh
td-infra context create forge-test td-infra/rehearsal.example.json
td-infra context list
td-infra context show forge-test
td-infra context use forge-test
td-infra context show
td-infra plan forge
td-infra --context forge-test plan forge
```

Use a trusted operator account. `create` validates and copies one
profile under `$TD_INFRA_HOME/NAME/context.json`. The default root
is `$HOME/.td-infra`. Its parent must already exist. Choose an absolute
path with no dot or empty components, on a filesystem that supports
directory locks. The links in `$HOME` are followed first, as td's `/home` is
one; a root that `TD_INFRA_HOME` names is taken as it stands. Ancestors must be real directories owned by root or
the operator and writable by neither group nor others. The CLI creates
its own directories private and requires private, singly linked regular
files inside. Keep other data out of the registry.

Create never overwrites or selects a context. It refuses duplicate
buckets, conflicting DNS origins, or shared identities, images and
overlapping disk names in the same project. This checks the local
registry at registration. Never edit registered files by hand. Creation cannot
detect deployments managed elsewhere. Choose a new name and new resources
for a replacement. Use the original context to operate on existing state.

`list` writes one JSON object per registered context. `show` with no
name reads the current selection. `use` atomically replaces that
selection. A command resolves it once. Pass `--context NAME` first to
override it without changing other processes. Always use this form for
automation. Missing or malformed selections fail closed. A context
serves one deployment, `forge` or [`mail`](MAIL.md). This word in the profile
position selects the registered context. Use `./forge` for a local
file of that name. Bare profile paths work for local operations and
certificate probes. Only registered contexts can use cloud credentials.

For a private production installation omit `dns` at creation. To add
the zone later, use its verified lowercase ID once.

```sh
td-infra context attach-dns prod cloudflare "$zone"
td-infra --context prod plan forge
```

This local operation takes exclusive locks on the registry and named
context. It adds only the provider and zone to the existing JSON,
revalidates the resulting profile and checks for conflicts with other
registrations before atomic replacement. The profile must still fit
the 4 KiB storage limit. Rehearsals, an existing DNS configuration
and the all-zero example ID are refused. Inspect the plan to resolve
an interrupted command. Retain a private copy of the updated profile.
Attachment changes the profile digest. End any operator session before
attachment and start a new one if needed. No credential or current
selection changes. No provider request, firewall change, DNS write or
certificate order occurs. Verify the zone independently before use.

To follow a forge whose operator renamed its review origin, set the
registered review hostname.

```sh
td-infra context set-review prod code.tdlinux.org
td-infra --context prod plan forge
```

It takes the same locks, replaces only `forge.review`, drops a
`public` field left from the retired public origin, then revalidates
and checks conflicts before atomic replacement. The host must lie
under the profile's domain. Repeating it changes nothing. A context
that still names `public` refuses every other use and names this
command. The conflict check reads other such contexts as this command
would set them, so their review names still conflict. The review
name drives the published A record, the certificate probe and
preflight's comparison with an enrollment. Instance, disk, address,
firewall and bucket names do not depend on it, so the plan differs
only in that name. Publication creates the new record; an existing
record for the name must already match it. The old record stays. The
profile digest changes as with attachment: end any operator session
first. No provider request occurs.

The registry lock protects installation, DNS attachment and selection. Independent
contexts can run concurrently. Cloud writes take an exclusive lock on
the selected context. A conflict fails without waiting. These locks
coordinate a single local registry. Retain one operator across hosts.

## Plan

```text
td-infra plan td-infra/forge.example.json
```

The [production example](forge.example.json) includes DNS. The
[rehearsal example](rehearsal.example.json) uses git-forge-1 with
a synthetic origin. Both use documentation SSH addresses. Replace
placeholders before use. Keep secrets out of these regular JSON files.
Each fits in 4096 bytes. Duplicate and additional keys are errors.

* `provider` selects the hosting implementation and with it the kind of
  deployment: `gcp` for the forge described here, `azure` for a
  [mail server](MAIL.md). The `gcp` section names a project, zone, private
  staging bucket and service account belonging to the project.
* `namespace` names the VM and its dedicated network. Use distinct names,
  service accounts and buckets per environment. Project-wide grants
  can cross namespace boundaries. Review effective permissions separately.
* `forge` describes the deployment. Choose a machine type, an image
  starting with the namespace followed by a hyphen, a disk size and an
  IPv4 SSH range that admits the operator and builders. Supply the
  review hostname under the configured domain.
* The optional `dns` section selects Cloudflare and its zone ID. Only
  `production` can configure DNS. A `rehearsal` requires a domain ending
  in `.invalid`. Without DNS the plan omits publication, including the
  web firewall, and DNS operations fail before the first request.

These profiles describe fresh deployments only. No existing fleet
is being converted. Preserve the creating tool and configuration for
any VM outside this naming scheme. Renaming resources or changing
the expected image can break status and recovery. The plan's service
account is the intended identity. For a supplied bearer token verify
that identity independently before use.

The hosting implementation owns provider-specific lifecycle steps,
URL construction, readback and asynchronous operations. Cloudflare
owns DNS record construction and result interpretation. The CLI
chooses the hosting implementation once from the validated input.

Plan writes a version 2 header and one JSON object per resource, in
dependency order, each with the phase whose `apply forge` step creates it:
`provision`, `schedule` or `publish`. Each includes a read URL, creation
URL and desired body. The literal `$ADDRESS` stands for the reserved address. A plan
describes a fresh installation and never consults the cloud. Use the
provider exchange or the built-in cloud driver for observed state. Consume output only after checking
exit status. Diagnostics go to stderr.

### Monthly estimate

Use `td-infra plan PROFILE budget FILE` or
`td-infra --context NAME plan forge budget FILE` to price one always-on
forge offline. See the [local builder deployment](PRODUCTION.md).
The caller supplies a separate bounded JSON object for the exact
provider, region and machine. Use the keys in the
[example](production-budget.example.json). All numbers are unsigned
32-bit integers. Rates and limit must be positive. Hourly rates use
millionths of a US dollar. Egress uses cents per GiB. The reserve
and limit use cents. Supply total billable snapshot storage in GiB
and total outbound GiB per month.

Use 744 hours for the machine, one address, a balanced disk and a
single custom image at the profile disk size, and the snapshot storage.
Round each charge up to cents before summing. A successful command
emits a single estimate including `within_limit`, true only for a
total strictly below the limit. The estimate grants no authority and
sets no spending cap.

## Project setup

Follow [project bootstrap](BOOTSTRAP.md) to provision the Google
services, deployment account, private staging bucket and role bindings.
The operator must name the context and sign in separately for this
operation. A local plan lists the permissions and their intended scopes.
The deployment service account is trusted across its project.

## Fresh deployment checks

Run `td-infra --context NAME preflight forge` before creating a new
VM. Append `dns` for the optional Cloudflare check.
Use `td-infra exchange PROFILE preflight [dns]` for a pipe driver.

This tests a set of Compute Engine permissions using the
[project IAM query](https://docs.cloud.google.com/resource-manager/reference/rest/v1/projects/testIamPermissions)
and staging object create and read access using the
[bucket permission query](https://docs.cloud.google.com/storage/docs/json_api/v1/buckets/testIamPermissions).
The project query uses POST and changes no state. It also checks that the
zone is up, the machine type is present, and each planned Compute name is
free. With DNS requested, require access to the active zone and no records
at the review name. Use status for an existing machine.

These checks cannot reserve resources, detect every conditional grant,
prove quota or billing, verify bucket privacy or establish DNS write
access. Ensure exclusive control of the names and private bucket.
A subsequent operation still requires its own readback and authorization.

## Cloud driver

Build [td-net](../net/INFRA.md) from the same trusted checkout with
`cargo build --release --frozen --manifest-path net/Cargo.toml --bin td-net`.
Set `TD_INFRA_NET` to the absolute path of a trusted helper. The default
is `/bin/td-net`. Keep the executable, registry, environment, credentials
and archives under the operator's control throughout. Give this account
no untrusted build or submission work. An agent operating td-infra here
runs as the operator and works outside untrusted builds
([trade-off](OPERATING.md#the-trust-trade-off)). Use
[desktop login](LOGIN.md) to install a short-lived Google bearer in
`NAME/gcp.token` and place
a separate Cloudflare bearer for DNS
in `NAME/cloudflare.token` under the registry. See the token format in
[td-net](../net/INFRA.md). Production writes require an explicit context.
Only the `apply` verb can write provider state. For forge without an action it
runs the provision phase. Inspect the plan before any writes.

```text
td-infra --context NAME apply forge upload IMAGE.tar.gz
td-infra --context NAME verify-upload forge IMAGE.tar.gz
td-infra --context NAME apply forge
td-infra --context NAME status forge
td-infra --context NAME apply forge publish CONFIRMED_IPV4
td-infra --context NAME apply forge snapshot TAG
td-infra --context NAME apply forge recover TAG
```

These commands contact real providers and may incur charges. Use the
offline plan and disposable rehearsals first. Only publish after
checking SSH, guest identity, enrollment and the private review policy.
Use an exclusive operator session. Do not give untrusted automation
access to the account, executable selection or token paths.

The helper runs once per request with a cleared environment. Only it reads the
token selected for that provider. Upload uses the package basename and
a create-only generation precondition. Keep the private archive and
directory stable. Upload checks the returned bucket, object name,
generation, size and [CRC32C](https://docs.cloud.google.com/storage/docs/data-validation)
against the local file. Verify-upload reads the live object's
[metadata](https://docs.cloud.google.com/storage/docs/json_api/v1/objects/get)
and performs the same checks without writing. Both operations require
a checksum and reject a stored Content-Encoding. Use a staging bucket
that returns the checksum. Both read the whole local file.

Verify again before import and compare the generation with the upload
receipt. After a lost upload reply check the object with verify-upload.
On any inconsistency stop. Do not provision from an unverified object.
CRC32C detects accidental corruption. It cannot authenticate a writer.
The import URL names the live object. Maintain exclusive control of the
bucket and image throughout, including between verification and import.

Status inspects the provisioned Compute resources and, in production,
the [daily backup](#daily-disk-backups). The DNS token
is used only for optional DNS checks and publication. Successful operations emit a single
JSON receipt. On error, check provider state before any further writes.
There is no automatic deletion, credential refresh or rollback.
[Rehearsal inventory and teardown](CLEANUP.md) use a separate
administrator session and require an explicit context. The optional
[foreground operator session](LOGIN.md#reuse-administrator-sign-in)
holds a user token in process memory for up to 45 minutes of use,
without refresh. A private mode-0600 Unix socket inside the selected
context carries status, logout, inventory and digest-confirmed teardown.
Only an explicit launch grant adds bootstrap for a fixed user. Trust
root and same-UID processes. The listener owns an exclusive lock on its
private directory and removes only its own socket on normal exit.
Each cloud command reacquires the context lock, checks the original
profile digest against both caller and registry and uses the same
provider checks as a single invocation. Check elapsed and wall time
before each helper call. Clients can supply neither a helper path nor
a raw provider request. The delegated agent has no session commands.

Compute
descriptions include the environment, project, namespace, image
and bucket. Older deployments without the environment marker do not
qualify for adoption or cleanup.

## Delegating to an agent

This section is unattended delegation, with no human present. An agent
whose every live step the human approves holds an ordinary login
instead ([Run td-infra as an agent](OPERATING.md)).

No service is installed or started. Use a dedicated restricted SSH key
on the operator computer to run one command per SSH session. For an
account with the default registry, trusted binaries installed under
`/bin` and a controlled login environment, an authorized key could be

```text
restrict,command="/bin/td-infra --context forge-test agent" ssh-ed25519 BASE64
```

The SSH server must enforce the fixed command, disable forwarding,
PTY and user startup scripts, and set `SSH_ORIGINAL_COMMAND` itself.
Do not accept client environment overrides or allow untrusted writes to
the home directory, binaries or login environment. Give the agent no
other access to this account. The agent never supplies a path, context,
provider, credential or flags. Log in locally to the named context
before delegating network requests. To end delegation, remove the key,
close existing authenticated SSH connections for that key and inspect
outstanding jobs and provider operations. A single connection can open
additional sessions after key removal. Complete revocation before a new
login or teardown. Logout alone leaves the key authorized for future
logins.

The three exact commands are

```sh
ssh -T operator-alias plan forge
ssh -T operator-alias preflight forge
ssh -T operator-alias status forge
```

Plan exposes the deployment configuration, including the project,
identity, staging bucket, hostnames and SSH range. Status can return
the external IP. Preflight checks fresh deployment permissions and names
without probing DNS. Restrict even a read-only key accordingly. Production
delegation always stops here.

For a disposable rehearsal only, the operator can also authorize
`ssh -T operator-alias apply forge`. First review the plan, upload the
archive and independently verify the generation. Append the literal
`--allow-provision /private/forge-test-001.tar.gz 77` to the **fixed
command** inside the quotes, substituting the absolute path and verified
generation. This permits billable resource creation. Keep the archive
and bucket under exclusive control until the import finishes. The helper
checks the archive against the live object and pinned generation, runs
fresh preflight, then provisions under one exclusive context lock. It requires each
name to be unused again immediately before requesting its creation.
No agent command uploads, publishes, changes DNS, accesses backup data
or repairs an existing deployment. A failed or interrupted run needs
operator inspection. The key can make repeated requests while authorized.
End delegation before reusing resource names.

## Provider exchange

```text
td-infra exchange PROFILE provision
td-infra exchange PROFILE status
td-infra exchange PROFILE publish CONFIRMED_IPV4
td-infra exchange PROFILE snapshot TAG
td-infra exchange PROFILE recover TAG
```

This interface is for a trusted driver on the other end of pipes.
The exchange command uses no network or credentials. A disposable
provider fixture lives in `tests/cloud.rs`. Run it using
`cargo test --frozen --manifest-path td-infra/Cargo.toml --test cloud`.
It drives the actual binary, including interruption after a provider
has committed a write. A passing fixture proves local behavior only.

Each stdout request line has `type=request`, a diagnostic `kind`,
`method` (GET or POST), `url` and, for POST, a JSON `body`. Answer
one request at a time on stdin with a compact LF-terminated JSON
object containing numeric HTTP `status` and the parsed provider
`body`. Each reply may use at most 65536 bytes, 4096 tokens and 32
container levels. A successful exchange ends with one `type=verified`
line and exit zero. EOF, a refused operation, a pending result or an
observation outside the supported profile ends the exchange with exit
one. Never interpret a partial stream as success.

Pending Compute inserts cause GET requests for the named operation
within the same project and scope. The caller must never follow
response links. The CLI allows 450 polls. The built-in transport waits
two seconds between polls and stops starting polls after 15 minutes.
The pipe driver owns its own pacing. A completed operation still needs
a successful resource readback.

Any driver that sends requests must independently restrict project,
zone, resources, operation and hosts, authenticate each provider
separately, disable redirects, validate TLS and bound total runtime.
Only pass an authoritative missing-resource result as GCE 404.
Credentials stay outside the CLI, guest and transcript. Keep exclusive
writer control of the deployment and both DNS names throughout.
Use the configured fields and description to check compatibility.
These checks do not establish ownership or audit unrelated resources
or inherited permissions.

The [GCE image](https://docs.cloud.google.com/compute/docs/import/import-existing-image)
comes from a new immutable object named IMAGE.tar.gz. The plan includes
a conditional upload URL for that object. Stage and independently verify
the object before provisioning. Never reuse an image name for new bytes.
Build with `./build-server-image --size GIB` using exactly `disk_gib`.
The guest GPT backup header must remain at the end of the block device.
It may be composed [from a signed release](../td-svc/DESIGN.md#an-image-from-a-signed-release).
Releases carry no provider's format: `td-infra package` wraps the raw
image for this import on the operator's machine.
Use a [forge disk](../td-forge/OPERATOR.md) with its own SSH public
inputs and the review DNS name configured. Enrollment preflight requires
`--defer-acme` for that name. Verify deferred status over SSH on
the actual guest. Cloud operations, including publish, grant no
certificate authority. Only the separate [operator activation](../td-forge/OPERATOR.md#enable-https-on-the-forge-disk)
allows the gateway to contact its issuer. Require `direct` in `profile/listen`
so the review gateway actually accepts the two standard ports. The
requested custom image uses
UEFI and gVNIC. Its dedicated VPC has MTU 1500 and a single
10.42.0.0/24 subnet. The VM requests no service accounts, a retained
balanced boot disk, deletion protection and Secure Boot off.

GCE can return an empty string for the imported raw disk URL. Accept
only the requested URL or that explicit empty string with TAR, the
exact deployment description (including image and bucket) and guest
features. A fresh insert must also report the configured image target
and one consistent ID from operation through readback. A restart relies
on exclusive control of immutable names and the matching description.
Readback alone cannot prove which archive GCE consumed. Require a disk
to identify the observed image by ID. For this ordinary private subnet,
an omitted state requires the expected gateway. Request a regional
external address with the provider default and verify IPv4 on readback.

Provision reads each named resource before issuing a create. It never
patches or deletes. For asynchronous GCE writes wait for the operation's
successful DONE result or stop and reconcile from the start. Readback
is required even after a successful insert. Only reuse a matching
resource. A surviving web firewall rule makes provision read-only. Never
boot a previously attached disk through provision. Replacement requires
manual recovery and fencing of all old writers. Provider-added object
fields are permitted. Configured lists retain their exact order and
length. Status fails only on the resources in the provision phase. It
omits the web firewall rule and DNS records. RUNNING establishes VM
state only. Verify the host
key and guest health independently before publishing.

Publish requires the same observed IP, a matching active Cloudflare
zone and an initial check of the review name. It opens 80 and 443 and
requests one DNS-only A record. The record is checked again before
creation. A name with other records, ambiguous results or conflicting
content stops the operation. This sequence is not atomic. If a reply
is lost, inspect outstanding provider operations before restarting.
Never blindly repeat a POST. Check DNS propagation and certificates
independently.
See the [Cloudflare records API](https://developers.cloudflare.com/api/resources/dns/subresources/records/methods/create/).

## Daily disk backups

```text
td-infra --context NAME apply forge schedule
td-infra --context NAME status forge
td-infra --context NAME schedule-status forge
```

The plan's `schedule` phase is a regional
[snapshot schedule](https://docs.cloud.google.com/compute/docs/disks/scheduled-snapshots)
named MACHINE-daily and its attachment to the forge's disk. Google then
takes one snapshot of that disk each day, starting between 04:00 and
08:00 UTC, and deletes it after 14 days, so 14 daily copies remain. The
forge runs no backup job and holds no key for it. Copies stay in the
project's default snapshot location, apart from the disk's zone. They
incur [storage charges](#monthly-estimate).

The VM has a single disk, the boot disk, which holds the system, the
database, the repository objects, the keys and the settings. Its snapshot
is therefore a whole copy, taken at one instant while the forge runs. It
is what a power cut at that instant would leave. td-db keeps every
acknowledged commit through a crash and replays its log at the next start
([crashes and recovery](../td-db/README.md#crashes-and-recovery)), and the
forge makes objects durable before the transaction that names them. Only
work in flight at that instant is missing. A copy of a damaged store is
damaged too: keep a [logical backup](BACKUP.md), which verifies the store,
where that matters.

`apply forge schedule` is a separate step, approved like the others. It
only inserts the policy and adds it to the disk. An existing policy must
match the plan and the disk must carry no other one, else the command
stops. No td-infra command replaces, detaches or deletes a policy, and
none deletes a production disk or any snapshot. Changing the retention or
the hour of an attached policy is an administrator's work in the Google
console together with a change of the plan here. A lost reply requires
checking pending operations before another run. Deleting the disk leaves
its snapshots, which then no longer expire by themselves.

On a production context, `status forge` adds a `backup` object to its
receipt: the `state`, the retention, the disk and policy IDs, and the
`newest` finished snapshot of that disk by that policy with its name, ID
and `age_hours`. It counts neither manual snapshots nor unfinished or
failed ones.

* `current`: the newest copy is at most two days old.
* `pending`: no copy yet, and the policy is at most two days old.
* `stale`: neither holds. The schedule runs but makes no copies.
* `missing`: no policy is attached to the disk.
* `drift`: the policy or the disk's attachment differs from the plan.
* `unknown`: Google refused a read or its answer was unusable, or the
  clocks disagree. An attached schedule reads so while the deployment
  account lacks the `backup` role ([bootstrap](BOOTSTRAP.md)).

Every state but the first two adds a `warning` to the receipt and prints
`WARNING, daily backup STATE` on stderr. `status forge` still exits zero,
since its exit answers for the machine. `schedule-status forge` checks the
backup alone on any context, prints a receipt of type `verified` or
`alert` and exits nonzero on an alert. Nothing runs either by itself: they
need a [login](OPERATING.md#how-long-one-sign-in-lasts). Since the copies
expire after 14 days, act on a stale schedule well before that.

Turning it on and trying a copy are in
[Daily disk snapshots](OPERATING.md#daily-disk-snapshots).

```text
td-infra --context NAME apply forge recover-daily SNAPSHOT SNAPSHOT_ID DISK_ID POLICY_ID
```

This creates a fresh, unattached disk named MACHINE-r-SNAPSHOT_ID from a
READY automatic snapshot, after checking all three identifiers, even if
the source disk is gone. It starts no writer. The deployment account's
roles do not cover it: it needs `compute.snapshots.get` and
`compute.snapshots.useReadOnly`, which would let that account read every
copy. The pipe exchange accepts `schedule`, `schedule-status` and
`recover-daily` too.

## Backups

Use a fresh label per backup, starting with a lowercase letter and
at most 16 letters, digits and internal hyphens. Reusing one verifies
the existing snapshot against the source disk ID. Coordinate a cold
snapshot using the [forge recovery procedure](../td-forge/OPERATOR.md#deploy-and-replace-a-cloud-vm).
A running-disk snapshot alone cannot certify application consistency.
Recover checks the named snapshot and requests a separate, unattached
disk in the same zone. It refuses a disk with prior attachment history,
checks the snapshot ID on readback, never
boots the disk or cuts over a publisher. Keep an independent
[logical export](../td-forge/DESIGN.md#backing-up-a-repository) as well.
Only restore with the original writer fenced and egress blocked.

The independent [vault](BACKUP.md#pull-from-a-forge-over-ssh) can pull
a [logical export](../td-forge/DESIGN.md#remote-logical-export) with a
dedicated SSH identity and fixed store ID. Apply the same history,
verification, publication and retention rules as for a local source.
Require the expected ID, bounded fields, exact framing, successful
SSH exit and complete digest and inventory checks before publication.
Use [backup protocol 2](../td-forge/DESIGN.md#remote-logical-export).
Always receive current metadata. During a pull compare each batch
of object names with the latest verified copy under the vault lock.
Request missing bodies and copy matching files into independent new
inodes. Charge both sources to the size limit. The same SSH deadline
covers both directions. Verification covers the resulting full copy
before and after publication, independent of the previous copy.
A missed deadline, extra file, stale commit or unsuccessful transfer
cannot authorize pruning. Restore verifies a named copy, stages a new
database and object directory as a pair and publishes them under a new
name with td-db's restore barrier still set. Never enable a service or
resume publication as part of restore.

## Disposable appliance rehearsal

Build the host tools from a trusted tree and run with local KVM access.

```sh
cargo build --release --frozen -p td-builder -p td-recipe
cargo build --release --frozen --manifest-path td-vmm/Cargo.toml
td-infra rehearse-vm "$PWD"
```

This executes tools from that exact checkout. Do not give it an agent
submission as the trusted checkout. It runs the existing
[native-boot-forge](../INTEGRATION.md#forge-qualification) check under
the builder's resource grant. The fixture owns a fresh disk, test
identities, names and mirrors. It exercises SSH, storage exhaustion,
eight landings, a power cut and recovery from a cold copy. The CLI
forwards diagnostics to stderr and writes one success object to stdout.
This does not boot a GCE image or prove live DNS, certificate issuance,
provider permissions or support for a particular cloud API response.

## GCE image archive

```sh
td-infra package td-infra/forge.example.json forge.img forge-001.tar.gz
```

Start with a fresh, unbooted, offline raw image. Use the exact profile
disk size and the profile image name with a .tar.gz suffix. This command
takes a shared advisory lock and compares the source file version across
two passes. The first records a bounded sparse map. The second streams
one old GNU sparse member named disk.raw in gzip stored blocks, including
extension maps and GNU binary fields for large files. Storage is bounded
independently of disk size. The output directory must be trusted, support
hard links and have room for the nonzero tiles and framing. Publication
uses a private staged file and refuses to replace an existing name. Check
the destination before retrying an interrupted publication.

The command verifies length and stability. It does not inspect partitions,
guest configuration, keys, DNS settings or the guest's bootability. Treat
the archive as private and stage only images you trust. The KVM rehearsal
and GNU tar interoperability checks do not certify GCE import.

## Remote administration

Use [td-infra admin](ADMIN.md) for a provisioned machine. The command
plans locally by default. The explicit SSH operation uses an operator
alias and an enrolled administrator key independent of the provider
profile. Staging an update or rollback and requesting a reboot are
separate actions.

## Enroll an agent sandbox

`td-infra --context NAME enroll forge [--apply] SANDBOX AGENT
OPERATOR_ALIAS` gives one td-sandbox account its own forge key and
delegates it to `agent AGENT`. It runs in the human's account, which
holds the operator alias; the sandbox cannot read that account's
`~/.ssh`, and the private key never leaves the sandbox. Without
`--apply` it prints its plan. With it:

1. Each sandbox step is `td-sandbox run SANDBOX -- PROGRAM ARG...` with
   exact arguments and no shell. It reads `HOME`, then keeps
   `~/.ssh/td-forge.pub` or makes the key with `ssh-keygen -t ed25519`
   and an empty comment.
2. It reads `list-keys` and refuses a key delegated to another role,
   before changing anything in the sandbox.
3. It reads the forge's host key with `ssh OPERATOR_ALIAS host-key` over
   the operator connection, itself strictly pinned, and writes
   `REVIEW ssh-ed25519 KEY` alone to `~/.ssh/td-forge-known_hosts`, where
   REVIEW is the context's review host.
4. It puts this alias first in `~/.ssh/config`, replacing an earlier
   block whose only pattern is `td-forge` (in any case or quoting,
   `Host td-forge` or `Host=td-forge`), so no other block's values win.
   Lines before the first `Host` or `Match` applied to every host; they
   move under a `Host *` line after the alias, so they still do. Every
   other line stays.

   ```text
   Host td-forge
       HostName REVIEW
       User td-git
       IdentityFile HOME/.ssh/td-forge
       IdentitiesOnly yes
       HostKeyAlgorithms ssh-ed25519
       UserKnownHostsFile HOME/.ssh/td-forge-known_hosts
       GlobalKnownHostsFile /dev/null
       StrictHostKeyChecking yes
       BatchMode yes
   ```

5. Unless `list-keys` already showed the key as `agent AGENT`, it runs
   `add-key agent AGENT KEY SANDBOX`, the sandbox name as the label.
6. It checks `git ls-remote td-forge:td.git refs/heads/main` in the
   sandbox.

A file is written only when its content differs, through a sibling and
`mv`, so a repeated run changes nothing. A config `cat` cannot read but
`stat` finds is refused, never taken for empty. `--apply` is a change:
on a production context it needs `--context NAME`. The agent name needs
a grant first (`set-agent`, td-forge OPERATOR.md, "Grant an agent
workspace"). Without operator access, `--pin FILE` takes the host key
from a `REVIEW ssh-ed25519 KEY` line verified on the forge's console.
Steps 1, 3 and 4 run as above, then the command prints the exact `ssh
operator add-key` line and the check for an operator to run.
