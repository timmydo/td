# Monitor an enrolled forge

Use a trusted operator machine to sample one enrolled td forge with
both mirrors registered. The command runs once. An external scheduler
can collect its JSON and alert on exit failure. Check its local plan first.

```sh
td-infra monitor forge-operator forge-observer 8192 1
td-infra monitor --apply forge-operator forge-observer 8192 1
```

The aliases must be distinct and reach the same VM. Pin that machine's
host key independently in known hosts for each alias. Bind a dedicated
identity to each alias in trusted SSH configuration. The first uses
`td-git` with the [operator key](../td-forge/OPERATOR.md). Set the
second alias's User to the provisioned primary login, which has
[observer access](../td-svc/DESIGN.md) to service status. The operator
is responsible for both bindings. The CLI cannot prove two aliases
reach the same machine.

Keep the account, keys, configuration and executable search path out of
coding workspaces. The two keys carry broader privileges than these
read-only calls. Run the poller as a trusted task and let other agents
consume only its status output.

## Interpreting the result

Without `--apply` the command prints a plan and opens no connection.
With it, each command uses a separate noninteractive SSH process with
strict host key checking, no forwarding, bounded output and a 25-second
deadline after spawn. Allow at least 200 seconds for a full sample.
There is no automatic retry or remediation. The probes are independent.
A single line of JSON has `type` equal to `monitor` and contains the
two aliases, thresholds and observations.

- `services` reports each required daemon from `/bin/td-svc status`.
  It checks sshd, td-admin, the database, preparation and mirror workers,
  both receivers and the review SCGI handler and HTTPS gateway. Each must be
  ready with a PID and a zero failure counter. `ready-with-failures`
  raises an alert even while the process is running. The supervisor
  retains earlier failures across readiness until a sufficiently long
  run exits cleanly or the counter is explicitly reset. A skipped unit
  on a machine without the review origin counts as unhealthy. This is a
  supervisor check. Test TLS and sign-in independently.
- `free_mib` comes from `/bin/df -k --output=avail /var`, rounded down.
  The first threshold sets the minimum. The example requests 8 GiB.
  A filesystem estimate cannot guarantee enough Btrfs metadata space.
- `mirrors` uses `mirrors` to read the appliance's primary and backup
  in one snapshot. Both must be current at the same acknowledged
  generation and tip. Pending, sending, retry, divergence, a refused
  rewrite of main and restore all need attention. Even a short
  publication in flight can trip this check. One that stays `sending` or
  `retry` over several samples with the same `primary_ack` or
  `backup_ack` has a destination that does not answer
  ([a stalled send](../td-forge/OPERATOR.md)). The report contains no
  binding hashes or recovery tokens. It describes recorded publication
  and makes no remote Git comparison.
- `builders` checks `builder-status` between two identical `builders`
  reads. Configured slots total the policy limits. Online slots count
  fresh idle sessions plus busy jobs, capped per builder by that limit.
  Idle reports the slots that could take new work. Busy includes jobs
  finishing after a drain. The second threshold sets the minimum online
  slots (0 to 1024). Use zero when running without builders.
- `database` reads the operator's `db-stats`
  ([database headroom](../td-forge/OPERATOR.md#watch-the-databases-headroom)).
  `full_percent` is the share of the store's grid at its cap,
  `size_max_bytes` less the superblocks and log, that `headroom_bytes`
  (what ordinary writes can take now plus what growth can still add)
  no longer covers; the reserve counts as full. It alerts at
  `max_full_percent`, 75, leaving a quarter of the cap to add
  retention or to deploy a larger cap while the forge can still write.
  A `grow_state` of `waiting`, the filesystem having refused a growth,
  or `off` also alerts, whatever `full_percent` says: the store cannot
  reach the cap its headroom counts on. `size_max_bytes` and
  `space_refusals` are reported beside them. The refusals count since
  the database started and do not alert.
- `main` reads the operator's `main-size`
  ([main's room](../td-forge/OPERATOR.md#watch-mains-room)).
  `full_percent` is the larger of two shares: of the memory the forge
  allows a complete verification of main, `memory_allowed_bytes`, what
  one takes now, `memory_needed_bytes`; and of the 2 GiB of packs that
  main may hold on any machine, `pack_bytes`. It alerts at
  `max_full_percent`, 75. At 100
  every push and landing is refused, so act on the alert: `repack-main`,
  then a machine with more memory if the memory is what runs out. For
  the 2 GiB only a new version of the forge helps. A forge without the
  command reads null; update the forge before the monitor.

On a failed or malformed probe, the corresponding field is null or
a service state is unknown. No raw remote diagnostics are included.
An applied sample exits zero only when `healthy` is true. Treat a
nonzero exit, a missing line or an invalid result as an alert. Samples
can cross independent state changes. Avoid treating a sample as
authorization for publication, backups or failover.

## Daily disk copies

The sample above does not see them: `td-infra status forge` reports the
age of the newest [daily snapshot](DESIGN.md#daily-disk-backups) and warns
past two days, and `schedule-status forge` fails then. Both need a login.

## Certificate renewal alerts

From a machine that reaches the review HTTPS listener, run the following
after DNS and certificate issuance. No operator or provider keys are used.

```sh
td-infra certificates PROFILE --apply /absolute/path/to/td-net 14
```

Alert on nonzero exit. The review host's `valid` is true if the server
authenticates now and the same chain verifies 14 days out, false if it
fails the future check, and null if the probe failed (including an
already expired certificate). Choose a horizon from 1 through 365 days.
This observes the certificate served to this client. It does not
exercise login, read an ACME account or predict successful renewal.
The helper bounds the connection and TLS exchange. Give the scheduled
job a separate wall-clock limit including name resolution.
