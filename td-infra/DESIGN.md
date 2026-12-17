# td-infra

td-infra is a host CLI for an agent operating a td forge. Its profile
module validates inputs and renders bounded provider requests. The CLI
owns the files, standard streams and local VM check. Build from the root
of a trusted checkout with `cargo build --release --frozen --manifest-path
td-infra/Cargo.toml`. Use the binary under `td-infra/target/release/`.

## Plan

```text
td-infra plan td-infra/forge.example.json
```

The example is inert. Supply a private project, a unique image name,
a pre-existing private staging bucket, a GCE zone, an IPv4 SSH source
network that includes the operator and builders, and the Cloudflare
zone ID. Use separate names under that zone for public Git and private
review. Keep secrets out of this file. The profile is a regular JSON
file of at most 4096 bytes. All example fields are required. Duplicate
and additional keys are errors. Use one machine per dedicated network.
The example uses a documentation address and the zone ID is a placeholder.

Plan writes a versioned header and one JSON object per resource, in
dependency order. Each includes a read URL, creation URL and desired
body. The literal `$ADDRESS` stands for the reserved address. A plan
describes a fresh installation and never consults the cloud. Use the
exchange below for observed state. Consume output only after checking
exit status. Diagnostics go to stderr.

## Provider exchange

```text
td-infra exchange PROFILE provision
td-infra exchange PROFILE status
td-infra exchange PROFILE publish CONFIRMED_IPV4
td-infra exchange PROFILE snapshot TAG
td-infra exchange PROFILE recover TAG
```

This interface is for a trusted driver on the other end of pipes.
The CLI only emits requests. It has no HTTP credentials, cloud SDK,
HTTPS sender or access to a DNS or GCE account. The included driver
is a test fixture in `tests/cloud.rs`. Run it using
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
Use a [forge disk](../td-forge/OPERATOR.md) with its own SSH public
inputs and both DNS names configured. Require `direct` in `profile/listen`
so the dual-origin router actually accepts the two standard ports. The
requested custom image uses
UEFI and gVNIC. Its dedicated VPC has MTU 1500 and a single
10.42.0.0/24 subnet. The VM requests no service accounts, a retained
balanced boot disk, deletion protection and Secure Boot off.

Provision reads each named resource before issuing a create. It never
patches or deletes. For asynchronous GCE writes wait for the operation's
successful DONE result or stop and reconcile from the start. Readback
is required even after a successful insert. Only reuse a matching
resource. A surviving web firewall rule makes provision read-only. Never
boot a previously attached disk through provision. Replacement requires
manual recovery and fencing of all old writers. Provider-added object fields are permitted, configured lists
retain their exact order and length. Status checks only the resources in the provision phase.
It omits the web firewall rule and DNS records. RUNNING establishes VM state only. Verify the host
key and guest health independently before publishing.

Publish requires the same observed IP, a matching active Cloudflare
zone and an initial check of both names. It opens 80 and 443 and
requests two DNS-only A records. Each record is checked again before
creation. A name with other records, ambiguous results or conflicting
content stops the operation. This sequence is not atomic. If a reply
is lost, inspect outstanding provider operations before restarting.
Never blindly repeat a POST. Check DNS propagation, certificates and
the separately authorized public Git snapshot independently.
See the [Cloudflare records API](https://developers.cloudflare.com/api/resources/dns/subresources/records/methods/create/).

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
td-infra package td-infra/forge.example.json forge.img td-forge-001.tar.gz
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
alias and dedicated administrator key independent of the provider
profile. Staging an update or rollback and requesting a reboot are
separate actions.
