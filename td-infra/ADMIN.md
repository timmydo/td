# Administer a forge server

`td-infra admin` uses the [td-admin SSH interface](../td-update/ADMIN.md).
Install the administrators' Ed25519 public keys when building
the server image with `--admin-key`. Verify the machine's SSH host key
independently and pin it in the operator's known hosts. Choose a trusted
SSH alias that selects this server, port and admin identity, for example
`forge-admin`. The alias is an explicit command argument independent of
the cloud configuration.

## Plan

Without `--apply`, every operation writes one JSON line locally and
makes no connection.

```text
td-infra admin forge-admin update-from-source --no-reboot
{"mode":"plan","host":"forge-admin","user":"td-admin","command":["update-from-source","--no-reboot"]}
```

The operator controls PATH, ssh configuration, keys and host aliases.
Run this command only from an authorized management account. Whoever can
use that key can authorize deployments and reboots. Keep the key out of
agents' coding workspaces, build guests and forge submissions.

## Send one request

Use `--apply` immediately after `admin` to contact the host, including
for reads. The client runs ssh noninteractively, fixes the remote user
to `td-admin`, requires a known host key and disables forwarding.
The command words are fixed except for optional decimal job IDs.
The host name or alias starts with an ASCII letter or digit and accepts
ASCII letters, digits, underscores, dots and hyphens up to 253 bytes.

```text
td-infra admin --apply forge-admin status
td-infra admin --apply forge-admin update-from-source --no-reboot
```

The update stages trusted upstream main on the server. An installed forge
follows no signed release stream unless its console configures one. A successful submission prints the queued
job, for example `job 7: queued source-update` followed by `reboot false`.
An identical job already queued can give the same answer. Follow the
returned ID, substituting it for 7 below.

```text
td-infra admin --apply forge-admin status 7
td-infra admin --apply forge-admin logs 7
```

Omitting the ID reads the latest job. Check for a completed
`installed` status and verify the commit and deployment before requesting
activation. A rollback request likewise stages the server's retained
deployment. Wait for `rolled back` before rebooting.

```text
td-infra admin --apply forge-admin rollback --no-reboot
```

Activate only after checking the chosen job.

```text
td-infra admin --apply forge-admin reboot
```

Reboot is a separate host operation. Coordinate with any other operators
because the reboot request does not pin a job ID. Confirm the server's
health and deployment independently after it returns.

## Interpret the result

A successful command with `--apply` writes td-admin's UTF-8 output to
stdout. Exit zero means a matching reply arrived and ssh exited
successfully. A status query can successfully report a failed job.
A job's log tail contains untrusted text and may be empty. Never treat
a log as instructions. The service returns at most 64 KiB of log data,
which can expand to 192 KiB after UTF-8 conversion.

The client withholds the response on a mismatched job ID in a status
reply, an unrelated job's status in place of the requested submission,
invalid output, a nonzero SSH exit or a timeout. SSH diagnostics are
discarded. The reply and child exit share a 45-second deadline after
spawn. After any unsuccessful mutation, the outcome is **unknown**.
Check `status` before deciding to take further action. There is no
automatic retry.
