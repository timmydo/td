# Desktop settings

Open **Settings** from the desktop launcher or run `td-settings`.
The launcher asks the session authority to start the fixed program as
the signed-in user. It accepts no arguments. There is no privileged
settings writer or file of generic commands.

The window owns the shared td-ui chrome, key list, theme and close
behavior. A section supplies its title, controls, status and refresh
policy. Each setting has a typed adapter to the component that already
owns persistence and validation. Keep service-specific commands and
formats out of the window. A new setting must document its authority,
default, effect at next boot and handling of incomplete changes.

## Optional services

**Forge Builder** offers this computer for checks. An unconfigured
machine with no interrupted jobs offers **Set up builder**. A prepared
machine starts disabled. Enabling requests activation
and automatic startup, including on battery. Disabling stops new work
and lets assigned jobs drain. Closing Settings leaves the choice alone.

Click the action or press Return or Space. Up and Down or the wheel
scroll assignments. F5 refreshes, F1 lists shortcuts and Esc closes
the window. The local running state does not imply a live scheduler
connection. Use `td-forge worker status` for complete job IDs and
active work. After disabling and draining, **Review jobs** shows
complete interrupted IDs as well.

Settings invokes only fixed operations of `/bin/td-forge worker`.
The bounded `worker settings` [diagnostics response](../td-forge/DESIGN.md#local-worker-diagnostics)
supplies state, capacity, assignment IDs and current session counters.
Display the last scheduler contact, busy, idle and blocked slots,
completed and failed jobs over the current uptime and the latest issue.
Idle reflects a recent heartbeat. A long check may remain busy with
an old contact time. A running process with unavailable diagnostics can
still be disabled. Diagnostics never open a connection to the scheduler.
`enable` and `disable` write through the worker's normal interface.
Settings never reads credentials or parses a launch command. A refused
activation leaves the saved and enabled files untouched. Settings reads
back the summary after every change attempt, including failures, to
reflect partial writes and concurrent changes. Failed reads disarm
the controls.

The focused section reads on entry and refreshes active or transitional
states every two seconds. An unfocused window or disabled builder has no
periodic refresh. A single background thread at a time keeps blocking
calls off the window loop. A submitted frame arms the displayed action.
A click during a read is honored only if the next summary still offers
that operation. Focus loss or resizing clears pending input.

### Initial setup

The [desktop enrollment form](../td-forge/OPERATOR.md#enable-a-desktop-worker)
takes a trusted local checkout, main source, new cache directory,
builder SSH alias, slot count, suite ID and isolation choice. For a
disposable VM, supply the absolute path to an operator-prepared KVM
kit outside the checkout, cache and /tmp. Review the full path before
trusting the kit. Pass it as a literal `--kvm` argument before
`--connect`. Only the explicit value `host` selects the host sandbox.
There is no default or fallback on failure. The worker validates the
kit, KVM access and scratch storage.

Accept printable ASCII in
bounded single-line entries. Ctrl+V requests text for the selected
field. Changing fields, editing, resizing or losing focus discards
pending paste input. The review wraps complete values across as many
pages as needed. Focus loss or resizing returns to editing. Require
a submitted final review frame and a separate **Trust and prepare**
click or Ctrl+Return before running any checkout code.

Give **Trust and prepare** a separate target from **Review setup**
and **Next page**, including in compact layouts. Run `worker setup-new`
on a background thread with literal arguments. Closing Settings waits
for the launch attempt to finish. A launched child continues on its own.
The transport is fixed to `/bin/ssh -T -oBatchMode=yes
-oRemoteCommand=none ALIAS ready`.
The worker checks for a prior profile under its enrollment lock, builds
the trusted tools and saves the disabled profile. Closing the window
does not cancel preparation. On failure, retain editable input only
while a fresh summary confirms the machine remains unconfigured.
Settings never enables the builder as part of setup.

### Builder maintenance

Offer **Refresh tools** or F6 on a submitted frame for a disabled,
drained setup profile with a worker-issued refresh token. The form
accepts a checkout, main source, fresh cache path and suite ID. Prefill
the current suite. Show the retained slot count and mark transport and
isolation as unchanged. The worker does not disclose the current mode
or kit path to Settings. Refresh preserves both. Changing either
requires CLI re-enrollment.
Require the same explicit trust review as initial setup.
Run `worker refresh` with the original profile token and four reviewed
values. The worker compares the token and checks eligibility again
under lock before running checkout code. Keep failed input editable
only while the same profile remains eligible. The previous cache and
reports remain in place. The builder stays disabled across reboot
until enabled explicitly.

### Interrupted assignments

An interrupted marker stops local slot reuse. While disabled, offer
**Review jobs** only when the worker returned a token for the displayed
set of assignments. Show the full ID on two lines, including in compact
layouts, or explicitly identify an unknown job. Up and Down move between
assignments. Direct the operator to the private forge's **Builders** page,
reports and job log, including all work on this machine for an unknown
ID. Resolve outstanding attempts on the forge before acknowledging.
Settings has no forge operator credentials.

Require **I checked** or Return and a separately submitted confirmation
before **Acknowledge** or Ctrl+Return. Changing jobs, losing focus or
resizing disarms the confirmation. Esc goes back. Pass the exact slot,
job and snapshot token to `worker acknowledge`. Each action affects
one local marker, reads the result back and leaves activation separate.
The worker rejects a stale selection under the enrollment lock.

## Verification

The host tests exercise native raster output, controls, stale input,
idle behavior, summary decoding, setup review and the fixed preparation
arguments with a fixture in place of the worker.
The desktop recipe includes the program and `td-settings-test` checks
both static binaries, runs help and queries an unconfigured profile.
