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
No step above pushes to GitHub or another mirror.
