# Close a Google Cloud rehearsal

Use an administrator on the trusted operator computer. With a desktop
client file each command asks for fresh Google consent. To sign in once,
start an [operator session](LOGIN.md#reuse-administrator-sign-in)
and replace the client path in both commands with `--session`.
Neither command uses the deployment account token or accepts delegated
SSH commands. Use a dedicated rehearsal
context with the [bootstrap](BOOTSTRAP.md) bucket labels, uniform
access and public access prevention. A production context cannot
enter this workflow.

## Inspect

End any [delegation](DESIGN.md#delegating-to-an-agent), including
authenticated SSH connections. Stop all other writers, scheduled
actions and agents that can change these resources. Wait for pending
Google operations to settle. Keep exclusive control of the project
resources and bucket through verification. Save any data you need
elsewhere. Teardown destroys the retained boot disk.

```sh
td-infra --context forge-test inventory forge /private/desktop.json
```

Check the JSON receipt and require exit zero. Review the project and
number, zone, names, numeric IDs and live archive generation against
independent records. An ID or generation of zero means absent.

* `blocked` reports a running or inconsistent deployment or extra
  resources. Quiesce the appliance and shut down the guest. Confirm
  Compute reports TERMINATED. Resolve any other dependencies separately.
* `empty` means no managed resources or detected leftovers remain in
  this scan. Bootstrap resources remain in place.
* `review` includes a `confirm` SHA-256 over the emitted observations.
  This also works for a partially created or partially deleted rehearsal.
  Only authorize the exact set you reviewed.

Mismatched project, bucket, deployment description, attached disk,
service account or resource users, unexpected disk policies and incomplete
inventory can stop the command with an error. Investigate those cases in
the Google console. Never relabel an unknown resource to force cleanup.

## Apply

Only after review, copy the 64-character confirmation into DIGEST.
Do not automatically pipe an inventory into teardown.

```sh
td-infra --context forge-test apply forge teardown /private/desktop.json "$DIGEST"
```

Teardown repeats the inventory and requires an exact match. It rechecks
the name, description and ID before each Compute write. It can disable
[deletion protection](https://docs.cloud.google.com/compute/docs/reference/rest/v1/instances/setDeletionProtection)
on a stopped VM with its single non-auto-deleted boot disk. It checks the
result and identity again before deleting that VM. The remaining steps
remove only the now-unattached disk, SSH firewall, address, subnet,
network, image and [staged archive generation](https://docs.cloud.google.com/storage/docs/json_api/v1/objects/delete).
Compute replies must identify the target, reach successful completion
and pass readback. A final scan must find no remaining targets or
detected leftovers.

**Exclusive access is essential.** Compute mutations use names.
Rechecking IDs cannot make a read and a subsequent delete atomic.
An operator with sufficient rights can also copy deployment markers.
The confirmation is a comparison against observations, not a secret,
authorization credential or proof of ownership. The CLI cannot exclude
a concurrent replacement or stop a remote operation already requested.

If a request fails or is interrupted, inspect pending operations and
verify their targets before taking a fresh inventory. A surviving VM
may have lost its deletion protection. Restore protection independently
if keeping it. Changes already made are not rolled back.

## Scope of the scan

Besides the exact planned resources, inventory checks for the named
web rule and daily schedule, matching manual and automatic snapshots,
[zonal instant snapshots](https://docs.cloud.google.com/compute/docs/disks/instant-snapshots),
recovery disks in the configured zone and extra versions or objects in
the staging bucket. These block the automatic path and are never deleted.
Snapshot and disk detection uses deployment naming and source links.
Instant snapshots disappear when their source disk is deleted, so the
CLI also checks for them again immediately before deleting the disk.
The fixed lists examine up to 100 items each and refuse a continuation
marker. Check other zones, unrelated names, other backups and external
dependencies independently. This is not a project-wide billing audit.

The service account, custom roles, IAM grants, APIs, staging bucket
and project survive cleanup. The inventory reports the bucket's
`soft_delete_seconds`. [Soft-deleted data](https://docs.cloud.google.com/storage/docs/soft-delete)
can incur storage charges after the live object disappears. Check
retention, pending deletions and billing independently. Remove unused
access and local files separately.

For a local simulation use `td-infra exchange PROFILE inventory` and
`td-infra exchange PROFILE teardown DIGEST`. Both use the trusted
[operator pipe protocol](BOOTSTRAP.md#apply-and-verify). The tests
exercise the real CLI with disposable resources and no cloud access.
