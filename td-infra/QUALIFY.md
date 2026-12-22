# Qualify a private forge VM

For a private two-machine trial, start with the [operator steps](PRIVATE.md).

Run the local checks first. Keep separate results for KVM, a disposable
Google Cloud deployment and any later production installation. Keep a
private record of the checkout revision, profile, public key fingerprints,
plan, image digest and receipts. Never save bearer tokens in transcripts.

## Local rehearsal

Use a trusted checkout on a machine with KVM. Follow the
[offline check](PREFLIGHT.md) with fresh keys, two local receivers
and synthetic HTTPS enrollment. Use names under `.invalid` and a test
directory URL. Never grant the VM authority over a real repository.
Build an unbooted disk, then package it using the profile's image name.
In this example the image is `forge-test-001`. In a new private directory
use GNU tar to verify the old GNU sparse archive.

```sh
td-infra package profile.json dist/forge.raw forge-test-001.tar.gz
mkdir -m 700 unpacked
tar -xzf forge-test-001.tar.gz -C unpacked
cmp dist/forge.raw unpacked/disk.raw
TD_TEST_TRUSTED_ROOT=private cargo test --frozen --manifest-path td-infra/Cargo.toml
```

Run the [logical restore drill](BACKUP.md#rehearsal) and the
[forge VM check](DESIGN.md#disposable-appliance-rehearsal). For
additional coverage of boot, DHCP, SSH host identity, candidate
activation and rollback, run the server fixture with the same tools.

```sh
target/release/td-builder build-with-budget "$PWD/target/release/td-recipe-eval" native-boot-server "$PWD/td-vmm/target/release/td-vmm"
```

These fixtures build their own private guests. Neither boots the
unpacked archive. The provider and CLI tests use simulated replies.
Remove the local test keys, disks, archive and extracted copy when done.

## Disposable GCE run

Obtain approval for the project, zone, maximum spend, finish time,
teardown authority and a private staging bucket. Start with
[rehearsal.example.json](rehearsal.example.json). A shared project
requires distinct credentials, names and buckets. Never retire a
shared project to clean up a rehearsal. Check billing,
quotas, API access and the project's inherited policies independently.
Choose a machine and disk large enough for a source build if testing
updates. Limit SSH to the test operator's address. Use a fresh VM name,
image, empty test repositories, identities and test-only hostnames.
Provision the keys in the image. A forge does not read GCE instance
metadata for them ([Cloud metadata](../td-svc/DESIGN.md#cloud-metadata)).
Keep the disk private and unbooted.

Use the [cloud driver](DESIGN.md#cloud-driver). Set PROFILE to the
isolated profile and TD_INFRA_NET to the absolute path of the matching
td-net. Set CLIENT to the absolute path of the private desktop client
file for [Google login](LOGIN.md). Run one
command at a time. Stop on any error, unexpected resource or receipt.
There is no Cloudflare token, web firewall opening or DNS publication
in this rehearsal. If [project bootstrap](BOOTSTRAP.md) already
registered the profile, skip the create command.

```sh
td-infra context create forge-test "$PROFILE"
td-infra --context forge-test login "$CLIENT"
td-infra --context forge-test plan forge
td-infra --context forge-test preflight forge
td-infra --context forge-test apply forge upload forge-test-001.tar.gz
td-infra --context forge-test verify-upload forge forge-test-001.tar.gz
```

Confirm the planned names, bucket, network and source range before
upload. Require the same generation on both receipts. Maintain exclusive
write control throughout. Provision only after verification.

```sh
td-infra --context forge-test apply forge
td-infra --context forge-test status forge
```

1. Check the reserved IP and the actual VM, disk and image identifiers
   against the project inventory. Verify the firewall and absence of
   an attached service account. Record the instance ID. Read the
   [serial console output](https://docs.cloud.google.com/compute/docs/reference/rest/v1/instances/getSerialPortOutput)
   of that instance over the trusted control plane. Require first boot,
   the current deployment and a writable state volume. Match the
   `TD-FIRSTBOOT-HOSTKEY SHA256:…` fingerprint to the presented SSH
   key before pinning it. Stop if it is missing or ambiguous.
2. Verify SSH from the allowed network and the [administrator](ADMIN.md),
   operator and primary login bindings. Verify DHCP, DNS and outgoing
   connectivity in the guest. Import only disposable main. Follow the
   [operator drill](../td-forge/OPERATOR.md#deploy-and-replace-a-cloud-vm)
   through one authorized submission and both test mirrors. Sample
   [health](MONITOR.md) and inspect each measurement. With a synthetic
   origin, external issuance and HTTPS service health remain untested.
3. Save the deployment ID, fingerprints and repository tips. With
   sufficient budget, stage `td-infra admin --apply forge-admin
   update-from-source --no-reboot`. This follows trusted upstream main.
   Check job status and revision before issuing the separate reboot.
   Verify the selected deployment, same host key and unchanged data
   after reconnect. Repeat with rollback to exercise recovery.
4. Quiesce the appliance following the operator procedure. Confirm it
   has stopped before taking a [cold snapshot](DESIGN.md#backups).
   Recover to a new detached disk. Check its source identity. Only
   boot a recovered copy in isolation with the original fenced. Compare
   keys, saved refs, reports and repository health. Record a separate
   result for any [daily schedule](DESIGN.md#daily-disk-backups) test.
   Without a completed automatic snapshot and recovery, record the
   schedule as unqualified.

## Close the rehearsal

Time-box even a failed import. Use [inventory and teardown](CLEANUP.md)
with the separately authorized project administrator. Check the project
and recorded IDs before changing
deletion protection. Account for the VM, retained boot and restored
disks, snapshot schedules, manual and automatic snapshots, reserved
address, image, staging object versions and bucket, firewall rules,
subnet and network. Check retained or pending deletions and ongoing
charges independently. Retire the credentials and local copies.
Report failures and incomplete cleanup explicitly.

Opening public traffic, accepting real CA terms and changing Cloudflare
records require a separate deployment decision.
