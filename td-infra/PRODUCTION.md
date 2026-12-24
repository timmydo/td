# One forge with local builders

To run these commands as an agent, see
[Run td-infra as an agent](OPERATING.md).

Use [production.example.json](production.example.json) for the first
private deployment in `git-forge-1`. It requests one `e2-standard-2`
in `us-central1-a`, a 100 GiB balanced boot disk and one static external
IPv4 address. No cloud worker is in this plan. The machine stays
reachable by SSH only from the configured IPv4 range until publication.
The review DNS name points to that address.

## Check the monthly target offline

```sh
td-infra plan td-infra/production.example.json
td-infra plan td-infra/production.example.json budget td-infra/production-budget.example.json
```

The [budget file](production-budget.example.json) is an editable USD
planning scenario. Compare local prices and projected usage before
deployment and after changing machine size, retention or public access.
The estimate covers 744 hours, rounds each component up to cents, and
counts no credit, free allowance or discount.

| Assumption | USD |
|---|---:|
| One VM at an assumed $0.07/h | 52.08 |
| IPv4 in use at $0.005/h | 3.72 |
| 100 GiB balanced disk | 10.20 |
| One custom image budgeted at the full disk size | 5.14 |
| 50 GiB of billable incremental snapshots | 2.57 |
| 100 GiB total outbound at $0.12/GiB | 12.00 |
| Reserve for staging, storage operations and other costs | 5.00 |
| **Total** | **90.71** |

Check [Compute pricing](https://cloud.google.com/products/compute/pricing)
and the [Iowa E2 breakdown](https://compute.info/providers/google-cloud/e2-standard-2/).
The VM rate above includes a small cushion. Check the
[disk and image rates](https://cloud.google.com/compute/disks-image-pricing)
and [network rates](https://cloud.google.com/vpc/network-pricing)
for the actual region and traffic destinations. The egress assumption
uses North American pricing. Count clones, mirrors, builder traffic
and every off-host backup. Include fresh vaults, changed packs and
daily metadata transfers. At 200 GiB total egress the estimate reaches
$102.71. See the [full td measurements](SIZING.md) for how pack
checkpoints affect fetches and daily exports. Measure export size
before selecting frequency. Measure snapshot churn separately.
Recovery disks, overlap with a replacement,
extra images, detached addresses, taxes, local vault expenses and other
project resources may exceed the reserve.

An automation must check exit status and `within_limit`. A valid
estimate exits zero even when spending would reach or exceed the
target. Missing rates or a machine, region or provider mismatch fail.
The estimate never contacts a billing API or blocks cloud operations.
Set spending alerts in the billing account and monitor actual usage.
Confirm the credit and its renewal independently.

## Prepare the private installation

1. Make an operator-owned copy of the profile. Replace the documentation
   SSH address with the trusted public source range. The first profile
   allows one range. Builders and the independent backup host must be
   able to use that route, for example through a common trusted egress.
   For a private start remove the entire `dns` member. Alternatively
   supply the verified Cloudflare zone ID before registration. Never
   register the example zone ID.
   Review the project-wide access of any trial principals and fence
   old writers. Confirm that the bucket, account, image and compute names
   are unused. Keep the rehearsal context separate.
2. Register once and review the two offline plans from the named context.

   ```sh
   td-infra context create prod /absolute/path/to/production.json
   td-infra --context prod plan forge budget td-infra/production-budget.example.json
   td-infra --context prod plan forge
   ```

3. Follow [enrollment and disk verification](PREFLIGHT.md) with real
   mirror destinations, verified host keys and the review HTTPS origin.
   Build a fresh, unbooted disk with `--defer-acme` on the review enrollment
   line. Check for `"acme":"deferred"` in the offline input receipt.
   Creation boots the machine. An older disk or an activated snapshot
   could start issuance immediately. The receipt cannot check this.

   After authorization follow [bootstrap](BOOTSTRAP.md) and the
   [cloud driver](DESIGN.md#cloud-driver) through private status.
   Leave publication closed. Do not launch the trial builder.
4. Verify the host key. Check `ssh operator https-status` for
   `deferred` and the expected review settings. Keep
   issuance deferred throughout private operation. Then
   [import trusted main](../td-forge/OPERATOR.md).
   For td choose SHA-1, a reviewed suite covering the guest inputs and
   split policy. Keep agent submissions on their delegated branches.
   Use one slot per host to start. For new builder names run

   ```sh
   ssh operator protect-main "$base" 0 split "$suite"
   ssh operator set-builder workstation 0 30 1
   ssh operator set-builder laptop 0 20 1
   ssh operator builder-status
   ```

   These are initial grants. Check current versions before subsequent
   edits. Delegate distinct reader and builder keys with `add-key`.
   Use [disposable guests](../td-forge/OPERATOR.md#run-checks-in-disposable-td-guests)
   on each enabled machine. The higher number wins among available
   workers. A running laptop offers its slot on battery too. With both
   offline, submissions wait. Checks never run on the forge.
5. Turn on the [daily disk snapshots](OPERATING.md#daily-disk-snapshots).
   Verify individual approval, mirror reconciliation and an independent
   [backup and restore](BACKUP.md) before switching writers. Monitor
   [storage, mirrors and worker availability](MONITOR.md) with zero
   minimum online slots when local machines may sleep. Review the
   monthly estimate again before separately authorizing publication of
   `code.tdlinux.org`.
6. If you deferred DNS configuration, verify the Cloudflare zone ID
   for `tdlinux.org`. Close any operator session. Add the zone to
   the original context and inspect the plan offline.

   ```sh
   td-infra context attach-dns prod cloudflare "$zone"
   td-infra --context prod plan forge
   ```

   Save the [updated profile](DESIGN.md#named-contexts) privately.
   Confirm the hostname and the unchanged provisioning resources.
   Follow the [cloud driver](DESIGN.md#cloud-driver) for the separately
   authorized publication.

7. After authorized publication verify public DNS and TCP reachability
   on 80 and 443 for the review name. The gateway's launcher binds both
   ports while the gateway waits, so connections can open without an
   answer. Check `ssh operator https-status` again. Verify the name,
   contact and issuer directory. Only after accepting the terms and
   authorizing the order, use
   [operator activation](../td-forge/OPERATOR.md#enable-https-on-the-forge-disk)
   with that digest. Verify the certificate, HTTP-01 responses and
   SSH-approved browser pairing. This approval survives reboot and
   whole-disk restoration. Fence recovery copies before starting them.

## Move the review hostname

The review hostname is operator state on the running forge. Rename it
in place: the repository, reviews, queue, builder enrollments,
publisher keys, SSH host key and Git remotes stay. An agent runs each
command below on the operator computer. The human approves each step
that contacts the forge, the cloud or DNS, accepts the CA terms and
signs in with passkeys. [OPERATING.md](OPERATING.md) describes that
division of work.

1. Update the forge to trusted main and reboot it, following
   [Administer a forge server](ADMIN.md). Check the job's `installed`
   status, commit and deployment before the reboot.

   ```sh
   td-infra admin --apply forge-admin update-from-source --no-reboot
   td-infra admin --apply forge-admin status 7
   td-infra admin --apply forge-admin logs 7
   td-infra admin --apply forge-admin reboot
   ```

   A disk enrolled with the retired public origin boots without a
   conversion step ([older disks](../td-forge/OPERATOR.md#update-a-disk-that-served-a-public-origin)).
2. Read the HTTPS state.

   ```sh
   ssh operator https-status
   ```

   A disk enrolled with the retired public origin reports `deferred`:
   its old approval covered both origins. An already approved forge
   reports `enabled`, which the rename turns into `deferred`. Expect
   `listen direct 80 443`. A `listen forwarded` line means the disk
   lacks the direct listener setting; stop and have the human route
   ports before continuing.
3. Rename the origin. The reply ends with `renamed OLD NEW`, or with
   `unchanged NEW` when repeated. After a lost reply check
   `https-status` and repeat the rename if the old name remains.

   ```sh
   ssh operator set-review-host code.tdlinux.org
   ```

   Within five seconds both review services restart for the new name;
   a reboot also works. Keep the printed digest.
4. End any operator session, then update the registered context. This
   also drops a retired `public` field. Inspect the plan offline: only
   the review name changes.

   ```sh
   td-infra --context prod operator-logout
   td-infra context set-review prod code.tdlinux.org
   td-infra --context prod plan forge
   ```

   Save the [updated profile](DESIGN.md#named-contexts) privately.
5. Check DNS for the new name. If it already resolves to the forge's
   static address through a DNS-only (unproxied) record, skip
   publication. Otherwise the human authorizes the
   [publication](DESIGN.md#cloud-driver), which creates the record and
   refuses one that differs in address, TTL, proxying or td-infra's
   comment. Removing the old name's record is optional; publication
   never deletes one.
6. Verify that the new name resolves, unproxied, to the forge's static
   address and that TCP 80 and 443 reach it. Check
   `ssh operator https-status` again for the name, contact and issuer
   directory. After the human accepts the terms and authorizes the
   order, approve that digest.

   ```sh
   ssh operator enable-https "$digest" --accept-terms
   ```

   Verify the certificate with [`td-infra certificates`](MONITOR.md).
7. The human registers each trusted passkey again at
   `https://code.tdlinux.org/` and pairs each browser over SSH.

The rename invalidates everything bound to the old name:

- The approval digest covers the hostname. `https-status` reports
  `deferred` with a new digest until `enable-https` approves it.
- The gateway discards the old name's certificate checkpoint, with its
  account key and certificate, and orders a fresh one once approved.
- Passkeys are scoped to their hostname. The handler requires the
  origin `https://HOST` and the SHA-256 of that host as the relying
  party ID, so no passkey made for the old name can sign in. The
  handler removes every registered passkey when it starts after a
  rename. Renaming back does not restore them.
- Session cookies are host-only and pairings live in the handler.
  Pair each browser again.

A replacement disk built later must enroll the new name: preflight
compares the enrollment's `review` with the context. A whole-disk
restore of a snapshot taken before the rename brings back the old name;
rename it again after restoring.
