# Private forge and one Google Cloud worker

The first milestone is one trusted push, a `td-builder ready` report from
a second VM and an individual decision by SSH. Keep production remotes,
DNS, public HTTP and service account keys out of this exercise. Both
machines have external addresses with SSH restricted to the operator.
The builder connects to the forge over the internal network.

Use only a trusted test submission. Select disposable guests explicitly
on the worker. Enabling nested virtualization alone leaves the worker
in host sandbox mode. Keep the local submission gate in place until
the remote path is qualified and the repository workflow changes.

## Prepare locally

Run on a trusted operator machine from a clean checkout including these
changes. Keep this checkout and your private directory away from agents.
Use a fresh directory and stop on any error. The two disk builds need
space for the actual contents and a filesystem supporting sparse files.
The commands create fresh keys as an example. To reuse keys, supply
the [public key lists](PREFLIGHT.md#inputs) instead of generating new
pairs. You may use the same public file for login, admin and operator.
Use `ssh-keygen` below only in protected storage. These disposable keys
have no passphrase. Keep all private keys out of the enrollment.

```sh
umask 077
w="$HOME/forge-trial"
mkdir -m 700 "$w" "$w/enrollment"
cargo build --release --frozen --manifest-path td-infra/Cargo.toml
cargo build --release --frozen --manifest-path net/Cargo.toml --bin td-net
t="$PWD/td-infra/target/release/td-infra"
export TD_INFRA_NET="$PWD/net/target/release/td-net"
cp td-infra/rehearsal.example.json "$w/forge.json"
ssh-keygen -q -t ed25519 -N '' -f "$w/login"
ssh-keygen -q -t ed25519 -N '' -f "$w/admin"
ssh-keygen -q -t ed25519 -N '' -f "$w/operator"
ssh-keygen -q -t ed25519 -N '' -f "$w/worker"
cp "$w/operator.pub" "$w/enrollment/operator.pub"
echo 'local sha1' > "$w/enrollment/primary"
echo 'local sha1' > "$w/enrollment/backup"
echo local > "$w/enrollment/known_hosts"
echo direct > "$w/enrollment/listen"
echo 'code.example.invalid ops@example.org https://ca.invalid/directory --defer-acme' > "$w/enrollment/public"
echo 'review.example.invalid ops@example.org https://ca.invalid/directory --defer-acme' > "$w/enrollment/review"
```

The issuer and hostnames are synthetic. No real terms are accepted and
issuance cannot succeed. Both test mirrors share the forge disk.

Edit `$w/forge.json` before registration. Replace `192.0.2.42/32` with
your operator's actual public IPv4 /32. Verify the bucket is available,
the project is `git-forge-1`, and the zone is `us-central1-a`. Keep the
other example values for these instructions. Set `recipient` to the
operator's lowercase primary Google email. Inspect both offline plans.

```sh
"$t" preflight "$w/forge.json" "$w/enrollment" "$w/login.pub" "$w/admin.pub"
"$t" context create forge-test "$w/forge.json"
"$t" --context forge-test plan bootstrap "$recipient"
"$t" --context forge-test plan forge
```

Build the forge appliance and a separate td builder server. Its
[`--builder` profile](../td-svc/DESIGN.md#profiles) gives every session
of the primary account KVM access. Use only trusted login keys, including
any supplied through instance metadata. The builder and forge each use
`td-admin update-from-source` for system updates.
The second profile is only for local packaging. Never register or apply
it as a forge. Verify its image name and disk size after substitution.

```sh
./build-server-image --forge "$w/enrollment" --user forgeops --authorized-keys "$w/login.pub" --admin-key "$w/admin.pub" --size 100 --out "$w/forge.raw"
"$t" preflight "$w/forge.json" "$w/enrollment" "$w/login.pub" "$w/admin.pub" "$w/forge.raw"
"$t" package "$w/forge.json" "$w/forge.raw" "$w/forge-test-001.tar.gz"
sed -e 's/forge-test-001/forge-test-builder-001/' -e 's/"disk_gib": 100/"disk_gib": 500/' "$w/forge.json" > "$w/pack.json"
cat "$w/pack.json"
./build-server-image --builder --user buildops --authorized-keys "$w/worker.pub" --admin-key "$w/admin.pub" --size 500 --out "$w/worker.raw"
"$t" package "$w/pack.json" "$w/worker.raw" "$w/forge-test-builder-001.tar.gz"
```

Keep both images unbooted. Verify the archives and run the
[local rehearsal](QUALIFY.md#local-rehearsal) before any cloud writes.
Use separate extraction directories. The worker archive has no forge
enrollment. Packaging checks size. Verify bootability separately.

## Deploy only after approval

Agree on spending, quotas, end time and cleanup. Review the
[bootstrap grants](BOOTSTRAP.md) first. Compute permissions extend to
the whole project, including any production resources. Prepare a
[Desktop OAuth client](LOGIN.md#set-up-the-project) in `git-forge-1` and set
`client` to the absolute path of its private JSON file. Use a trusted
browser on this same machine. Review every receipt before continuing.
Stop on any error. The following commands **change cloud state**.

```sh
"$t" --context forge-test apply bootstrap "$client" "$recipient"
"$t" --context forge-test login "$client"
"$t" --context forge-test preflight forge
"$t" --context forge-test apply forge upload "$w/forge-test-001.tar.gz"
"$t" --context forge-test verify-upload forge "$w/forge-test-001.tar.gz"
```

Require matching object generations, size and checksum. Keep exclusive
control through provisioning.

```sh
"$t" --context forge-test apply forge
"$t" --context forge-test status forge
```

Verify the [first boot](QUALIFY.md#disposable-gce-run) using the machine
ID and serial console. Record both internal and external IPs. Confirm
the `TD-FIRSTBOOT-HOSTKEY` fingerprint before accepting any SSH key.
Apply that same check separately to the worker and on its connection
to the forge. Configure SSH alias `trial-operator` for user `td-git` on
the forge's external IP with identity `$w/operator` and `IdentitiesOnly
yes`. Use the appropriate absolute path in SSH configuration.
Check `ssh trial-operator https-status` for `deferred` and the two
synthetic origins. Leave issuance deferred for the whole rehearsal.

## Add one builder

The current `td-infra` driver provisions the forge only. Use the Google
Cloud console and the linked API Explorer forms for this temporary
worker. Record resource IDs and wait for each operation to reach DONE
without errors. Inspect each created resource before continuing.
Select project `git-forge-1` throughout. Keep a separate cleanup list.

1. Upload `forge-test-builder-001.tar.gz` with the console to a fresh
   private bucket in `us-central1` with uniform access and public access
   prevention. Do not reuse the forge bucket. Verify the generation and
   compare a downloaded copy to the local archive with `cmp`. Allow no
   other writers. In [images.insert](https://docs.cloud.google.com/compute/docs/reference/rest/v1/images/insert)
   replace BUCKET and use this request body.

```json
{
  "name": "forge-test-builder-001",
  "rawDisk": {
    "source": "https://storage.googleapis.com/BUCKET/forge-test-builder-001.tar.gz",
    "containerType": "TAR"
  },
  "guestOsFeatures": [{"type":"UEFI_COMPATIBLE"},{"type":"GVNIC"}]
}
```

2. Verify the subnet has `10.42.0.10` free. Substitute an available
   internal address in both requests if needed. The existing
   `forge-test-ssh` rule allows the operator /32 to reach VMs tagged
   `forge-test`. Confirm that it is the only applicable ingress rule.
   In [instances.insert](https://docs.cloud.google.com/compute/docs/reference/rest/v1/instances/insert)
   use zone `us-central1-a`. Check quota and
   [nested virtualization support](https://docs.cloud.google.com/compute/docs/instances/nested-virtualization/overview).
   Start with one slot. Keep Secure Boot off for the td image. Verify
   that the VM has no attached service account.

```json
{
  "name": "forge-test-builder",
  "machineType": "zones/us-central1-a/machineTypes/n2-standard-16",
  "advancedMachineFeatures": {"enableNestedVirtualization":true},
  "tags": {"items":["forge-test"]},
  "disks": [{
    "boot": true,
    "autoDelete": true,
    "initializeParams": {
      "diskName": "forge-test-builder",
      "diskSizeGb": "500",
      "diskType": "zones/us-central1-a/diskTypes/pd-balanced",
      "sourceImage": "projects/git-forge-1/global/images/forge-test-builder-001"
    }
  }],
  "networkInterfaces": [{
    "subnetwork": "projects/git-forge-1/regions/us-central1/subnetworks/forge-test",
    "networkIP": "10.42.0.10",
    "nicType": "GVNIC",
    "accessConfigs": [{"type":"ONE_TO_ONE_NAT","name":"External NAT"}]
  }],
  "shieldedInstanceConfig": {"enableSecureBoot":false},
  "serviceAccounts": []
}
```

3. In [firewalls.insert](https://docs.cloud.google.com/compute/docs/reference/rest/v1/firewalls/insert)
   allow SSH from the builder's internal address. Replace FORGE_IP
   with the verified internal IPv4 address of the forge. Check both
   ends of the rule. Do not open a web port.

```json
{
  "name": "forge-test-worker-ssh",
  "network": "projects/git-forge-1/global/networks/forge-test",
  "direction": "INGRESS",
  "sourceRanges": ["10.42.0.10/32"],
  "destinationRanges": ["FORGE_IP/32"],
  "targetTags": ["forge-test"],
  "allowed": [{"IPProtocol":"tcp","ports":["22"]}]
}
```

## Prove the path

On the worker, log in as `buildops` with the worker key. Check the VMX
flag, KVM device permissions and a real nested guest boot separately
before relying on KVM. Generate two separate Ed25519 key pairs there.
Send only their public halves to the operator. Configure SSH aliases
`trial-reader` and `trial-builder` for `td-git` at the forge's internal
IP with the respective identities and pinned host key.

```sh
grep -x VARIANT_ID=builder-server-x86-64 /etc/os-release
grep -m1 -w vmx /proc/cpuinfo
ls -ln /dev/kvm
test -c /dev/kvm && : <>/dev/kvm
ssh-keygen -q -t ed25519 -N '' -f "$HOME/trial-reader"
ssh-keygen -q -t ed25519 -N '' -f "$HOME/trial-builder"
```

On the operator computer, use a clean trusted td checkout with a local
`main` at the agreed SHA-1 revision. Review the entire history before
transferring it. Use a fresh, disposable repository on the forge.
Choose `suite` as the 64-character SHA-256 of the reviewed
[check definition](../td-forge/OPERATOR.md#set-the-policy-once).
Include the pinned source and tool versions, environment and reuse rules.

```sh
base=$(git rev-parse refs/heads/main)
git bundle create "$w/main.bundle" refs/heads/main
ssh trial-operator init sha1
ssh trial-operator import < "$w/main.bundle"
ssh trial-operator show-ref
```

Require an exact match with `$base` before protecting main. Only enroll
a trusted test writer. The SHA-1 receiver lacks collision detection.

```sh
ssh trial-operator protect-main "$base" 0 split "$suite"
ssh trial-operator set-builder cloud 0 20 1
ssh trial-operator set-agent alpha 0 refs/heads/work/trial trusted-sha1
ssh trial-operator agents
```

Create `$w/keys` with the three lines below. Substitute the exact grant
from the second column and three distinct public keys. Generate the
agent key separately on the trusted submitter. Installing this file
replaces all delegated keys. Use only this new test forge.

```text
restrict,command="reader" ssh-ed25519 READER_BASE64
restrict,command="builder cloud" ssh-ed25519 BUILDER_BASE64
restrict,command="agent alpha GRANT" ssh-ed25519 AGENT_BASE64
```

```sh
ssh trial-operator keys < "$w/keys"
```

On the worker clone only the trusted main and verify its exact ID
against the operator's base before executing anything from the checkout.
Build the CLI on the plain server. Set `suite` to the same digest.
Allow time and disk space for the first cache warm. Leave the foreground
worker connected during the test.

```sh
git clone --single-branch --branch main --no-tags trial-reader:td.git td
cd td
git rev-parse HEAD
```

After checking the ID, continue in the checkout. Test a nested boot
as `buildops` before offering a slot. The
[kernel probe](../INTEGRATION.md#the-integration-tier) can require
a cold kernel build.

```sh
cargo build --release --frozen --manifest-path td-vmm/Cargo.toml
cargo build --release --frozen -p td-builder -p td-recipe
target/release/td-recipe-eval native-boot-kernel "$PWD/td-vmm/target/release/td-vmm"
cargo build --release --frozen --manifest-path td-forge/Cargo.toml
forge="$PWD/td-forge/target/release/td-forge"
```

Prepare the [guest kit](../td-forge/OPERATOR.md#run-checks-in-disposable-td-guests)
with the verified td kernel and set `kit` to its absolute path. Include
the selected kit and VM execution limits in the suite definition on
the forge and worker. Continue as the same user.

```sh
"$forge" worker setup-new 1 "$suite" "$PWD" trial-reader:td.git "$HOME/trial-cache" --kvm "$kit" --connect /bin/ssh -T -oBatchMode=yes trial-builder ready
"$forge" worker enable
"$forge" worker serve
```

On the trusted submitter use a dedicated `trial-agent` SSH alias for
`td-git` and the agent identity. Push an independently reviewed test
branch based on the same main, with the required review trailers.
Keep the existing origin unchanged.

```sh
git push trial-agent:td.git HEAD:refs/heads/work/trial
ssh trial-operator builder-status
ssh trial-operator queue
ssh trial-operator submission-log refs/heads/work/trial
```

Use the operator machine for the SSH commands. From the queue and
submission log select the topic, `REV:TIP` pin and full context or
candidate ticket as [key](../td-forge/OPERATOR.md#recover-a-check).
Read the job ID from the log and verify that `cloud` ran it.

```sh
ssh trial-operator job-log "$topic" "$pin" "$key"
ssh trial-operator job-builder "$job"
ssh trial-operator check-report "$job" > "$w/report"
```

Inspect the report, exact candidate and status
using the [review procedure](../td-forge/OPERATOR.md#build-a-td-forge-disk).
Approve and land individually only on the disposable repository.
Do not configure real mirrors, change DNS or accept real CA terms.

## Remove the extra resources first

Disable the worker with `"$forge" worker disable` from another login.
Let it drain. Revoke the trial delegations and end active sessions.
Before deleting anything, confirm IDs and retain any needed reports.
Remove the extra SSH rule, worker VM and its auto-deleted boot disk
(verify both are gone), worker image, object generations and worker
bucket. Confirm release of the ephemeral address. Check retention and
billing. The forge teardown command cannot do this part for you.
Stop the forge cleanly. Require exclusive access and follow
[inventory and teardown](CLEANUP.md) with a freshly reviewed digest.
Verify remaining bootstrap grants and storage independently.
