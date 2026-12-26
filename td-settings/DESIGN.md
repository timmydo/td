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

Select a tab or use Ctrl+1 through Ctrl+6. Up and Down, Tab and
Shift+Tab or the wheel move the selection outside Forge.
Click a row or press Enter or Space to choose it. F5 reads the current
settings. The status row shows the result. Leaving Forge blurs the
section, including its paste and trust review, and stops periodic reads.
Changing tabs discards an unsent name or time edit. A focus or size
change cancels any press and pending paste. A request needs a matching
press and release or a fresh Ctrl+Return on a submitted editing frame.
A pending paste blocks review until it arrives, fails or is cancelled.
A paste failure or refused edit leaves the entry unchanged. The window
shows the problem and lets the user request review of the unchanged
value once that frame has been submitted. Closing waits for a theme
write or client launch to finish. The client can continue independently.

## System

This page takes a read-only snapshot on opening. It shows the running
hostname and kernel from procfs, the OS label in os-release, td-netd's
current report and the first available BAT0 or BAT1 charge percentage.
The network summary stops before a lease's netmask. An absent or invalid
reading is unavailable. Refresh after a network or power change.

Sound, Recorder, Disk Usage and Task Manager open their existing windows
under the same account. The only programs here are /bin/td-mixer with
no argument or --recorder, /bin/td-dua and /bin/td-taskmgr. Disk Usage
starts in Settings' working directory, the account home for a launcher
start. A missing tool is offline. Each has at most one outstanding
launch per Settings window. Closing Settings leaves the tools running.

## Themes

Choose a colour sample or cycle a row to change one desktop program's
saved palette. Compact layouts offer cycling alone. Settings uses
[td-ui theme files](../td-ui/DESIGN.md#themes) under the signed-in
account, defaulting to Sand for a missing file. F12 still changes the
active program. A saved palette applies the next time that program
opens, including after a restart. A failed read disables that row.
A failed write reports the error and reads the choices again. Settings
does not inspect an application's private home.

## Time

Computer name is the saved hostname for the next boot. Time zone
and automatic mode persist across boots. Automatic sync defaults on
and uses unauthenticated two-source NTP. UTC at refresh is a snapshot.
A manual UTC request takes the exact entered instant at consent.
Automatic sync may adjust it again. The clock service owns the RTC
write and reports its outcome through [td-time status](../td-time/DESIGN.md).

Settings reads /etc/hostname and bounded output from /bin/td-time
status. A missing value or unavailable intake disables editing. Select
a row, edit the value and select **Request review** or Ctrl+Return.
Automatic sync proposes the opposite of the displayed mode. The only
requests are /bin/td-authd request-hostname with a single name, and
/bin/td-authd time with timezone, automatic or set and one literal value.
A hostname cannot carry the shared dispatcher's space-separated words.

The client validates the request and waits for [secure attention](../td-authd/DESIGN.md#elevation-operations).
Press Ctrl+Alt+Escape, then H. Check the exact operation and value
before approving it there. Switching pages or closing Settings does
not cancel a request already handed to the client. It can still time
out. An unsuccessful client exit leaves the outcome unconfirmed.
Settings reads the values again after each attempt and never retries
a write by itself. Observation and these changes run off the UI thread.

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
The builder page never reads credentials or parses a launch command. A refused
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

## Wi-Fi

The Wi-Fi tab starts with saved networks. Choose **Scan** or press s
to discover nearby networks. **Saved** or l returns to the saved list.
F5 repeats the displayed read. The network status comes from the same
report as System. Show a likely password failure even when the full
report would be clipped. A long valid status uses a bounded preview.
Settings runs the installed owner's `/bin/td-netd
wifi` client for list, scan, join and forget on a background thread.
It never opens the watcher's private file. An unavailable service,
failed command or oversized report leaves no old choices armed.

Show at most 64 rows from a report shorter than 32 KiB. Keep the exact
name within quotes for printable ASCII names the client reports
without escapes. Flag skipped names, including escaped names and rows
beyond the cap. Keep unsupported security visible but refuse a join.
A click or Enter on a nearby row reviews a join. On a saved row it
reviews forgetting that network, which may disconnect the computer.
The operation takes just the chosen SSID after a literal `--`. No
operation to forget every network is available.

An open network requires explicit review as unencrypted. For WPA2
Personal, type the key in a masked entry. No clipboard, argument,
environment variable or status message carries it. Pass the validated
line to td-netd alone through a pipe ending at EOF. Drop the entry
after writing. The client derives the key for the watcher.
This is ordinary session input. Only the physical attention menu can
provide a trusted path for elevation.

A new network is saved before association and can displace the last
of 16 entries. Ethernet takes precedence. A successful request may
therefore mean only that the network is saved for later. The watcher
uses the saved list again after boot. Read the list and status again
after any change attempt. A failed join may leave a saved network.
See the [Wi-Fi client contract](../td-install/INSTALLER.md).

## Updates

**Software and shared folders** opens `/bin/td-software` with the
installed primary user's fixed compositor control socket. Use f there
for a Flathub application's folder grants. The software manager retains
its control and confirmation policy, including for application updates,
data removal and new grants. Settings makes none of those requests.

Show the first line from `/bin/td-admin status` when available. The two
system choices ask the installed settings client for [local consent](../td-update/ADMIN.md#local-consent).
The entire request operand is fixed to `admin-update update --no-reboot`
for a signed release or `admin-update update-from-source --no-reboot`
for trusted main. No revision or other argument is accepted. Review
source and restart policy with Ctrl+Alt+Escape, then H. Approval queues
the job. It selects the revision later and leaves restart to the user.
An uncertain result never retries. F5 checks the latest job, which
may also have come from another client. Brightness and physical menu
shortcuts are instructions only. The compositor owns those operations.

Wi-Fi and system updates each require their own submitted review frame
before a separate confirmation click or Ctrl+Enter. Changing tabs,
resizing or losing focus drops the review and any key being typed.
Leaving a page or closing Settings cannot revoke an operation already
sent to a client. Closing waits for a confirmed operation to launch
and any key to be handed over. The two tabs each run at most one
background request at a time. Neither retries a failed write.

## Verification

The host tests exercise the page controls, palette samples, bounded
observations, typed requests, native raster output, stale input,
idle behavior, summary decoding, setup review and the fixed preparation
arguments with a fixture in place of the worker.
The desktop recipe includes the program and `td-settings-test` checks
both static binaries, runs help and queries an unconfigured profile.
