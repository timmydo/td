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

**Forge Builder** offers this computer for checks. Prepare a trusted
checkout first using [worker setup](../td-forge/OPERATOR.md). An
unconfigured machine has no enable action. Enabling requests activation
and automatic startup, including on battery. Disabling stops new work
and lets assigned jobs drain. Closing Settings leaves the choice alone.

Click the action or press Return or Space. Up and Down or the wheel
scroll assignments. F5 refreshes, F1 lists shortcuts and Esc closes
the window. The local running state does not imply a live scheduler
connection. Use `td-forge worker status` for complete job IDs and
interrupted work.

Settings invokes only `/bin/td-forge worker` with one fixed operation.
The bounded `summary` response supplies state, capacity and assignment
IDs. `enable` and `disable` write through the worker's normal interface.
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

## Verification

The host tests exercise native raster output, controls, stale input,
idle behavior and summary decoding with a fixture in place of the worker.
The desktop recipe includes the program and `td-settings-test` checks
both static binaries, runs help and queries an unconfigured profile.
