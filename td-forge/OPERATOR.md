# Review and land a private submission

This walkthrough starts with an imported `refs/heads/main`, the private
td-db server running, and one agent topic. See
[repository setup](DESIGN.md#local-branch-transactions)
and [topic pushes](DESIGN.md#local-topic-pushes). For a local trial,
use an ordinary trusted Git client in place of an agent. The operator
runs the forge commands. Keep the database socket and pack directory private.
Keep the agent and worker away from both. The operator can use an
SSH terminal on the server. There is no web login yet.

Use a trusted private directory for the files below. Run one step at a
time, stop on errors and discard incomplete output. Lowercase names in
the commands stand for values selected from the preceding steps.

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
[`topic` or `candidate`](DESIGN.md#protecting-main).

## Pick one item

```sh
"$forge" queue "$repo"
```

Update `base` to the current main ID on the first line.
Pick a pending row. Copy the full branch into `topic`, the `REV:TIP`
field into `pin` and the preparation number into `previous`.
Select the last original commit to include as `through`. This can
be an earlier commit on a rolling branch.
Use the integrator's Git identity, Unix time and offset
for `who`, for example `I. Example <i@example.org> 1760000000 +0000`.

```sh
"$forge" prepare "$repo" "$topic" "$pin" "$base" "$through" "$who" "$previous"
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

## Collect the reports

Check the latest attempts first. Use zero as the previous attempt
only for an unchecked key. For a clean replay with an eligible full
pass, retain its attempt and evidence and skip both `start-check`
and `finish-check` for `context`. Always run the ticket check.
Starting a retry immediately invalidates the previous pass.

```sh
"$forge" check-status "$repo" "$topic" "$pin" "$context"
"$forge" check-status "$repo" "$topic" "$pin" "$ticket"
"$forge" start-check "$repo" "$topic" "$pin" "$context" "$previous_full"
"$forge" start-check "$repo" "$topic" "$pin" "$ticket" "$previous_record"
```

Use `previous_full` and `previous_record` for the latest attempts of
those two keys respectively. Use the returned attempt numbers as
`full` and `record`. If reusing a pass, take `full` and `full_digest` from
the verified existing report.

Set `bundle` to the absolute path of the transferred file. In a clean
disposable worker checkout with the exact base present, verify and
fetch the candidate. Compare HEAD and its tree with the
IDs from the preparation before running checks.

```sh
git bundle verify "$bundle"
git fetch --no-tags "$bundle" refs/heads/candidate
git checkout --detach FETCH_HEAD
git rev-parse HEAD 'HEAD^{tree}'
git log --reverse --stat "$base..HEAD"
git diff "$base" HEAD
```

For td, follow [the reuse rules](../DEVELOPMENT.md#rebasing-after-ready).
Run the trusted builder's `ready --base "$base"` for the full check.
Run `ready --base "$base" --record-only` on each prepared result for
the fresh record check. A record-only pass cannot replace a full run.
Preserve the tested inputs, toolchain, verdict and output for each.

Back on the operator side, verify each report and compute its SHA-256.
Only finish attempts you started. Report the actual verdict for each.
Use `pass` for success and `fail` for failure.
The forge records digests and verdicts. Retain the original reports.

```sh
"$forge" finish-check "$repo" "$topic" "$pin" "$context" "$full" "$full_verdict" "$full_digest"
"$forge" finish-check "$repo" "$topic" "$pin" "$ticket" "$record" "$record_verdict" "$record_digest"
"$forge" candidate-status "$repo" "$ticket"
```

For a current ticket awaiting approval, the first status field
follows the full check until it passes. Then `await-record`
means the ticket check is outstanding. Inspect the later fields for
its individual state.

## Approve and land

After reviewing the changes and both passing reports, the integrator
can approve this particular result. To send it back instead, use
[`mark-review`](DESIGN.md#private-review-triage) with `changes`.

```sh
"$forge" approve "$repo" "$ticket" "$result" "$full" "$full_digest" "$record" "$record_digest"
```

A separate step advances main. If any inputs moved, return to the
queue. Approval never carries over to a different ticket.

```sh
"$forge" land "$repo" "$ticket" "$result"
"$forge" candidate-status "$repo" "$ticket"
"$forge" landing-log "$repo"
```

After an uncertain reply, inspect status and the log before retrying.
A landed prefix leaves its remaining work in the queue. The topic ref
remains available for a later push.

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
group and allow only one job per destination. The forge provides
neither scheduling nor a timeout.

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

- For `retry` or an interrupted `sending`, use `publish` with the
  next ticket, result and latest ATTEMPT. It checks for an already
  applied update before sending any objects.
- For `diverged`, investigate the unexpected remote history. Resolve
  the discrepancy before using single-ticket publication. Never
  force the remote back to the local tip.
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

## Stage a public snapshot

Check that the entire reachable history may be public. For a public
landing, export the logged result and import it into a fresh directory.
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

Keep the private repository, ticket log and check reports off the public host.
Staging this snapshot leaves all mirror positions unchanged.
