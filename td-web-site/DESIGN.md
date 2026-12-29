# td-web-site

This host prototype implements the child end of the
[content channel](../td-js-web/DESIGN.md#content-channel). The
[launcher](../td-web-content/DESIGN.md) is a test dependency only.
The library uses no operating system services. No browser recipe
depends on it. The [process model](../td-js/DESIGN.md#process-model)
still governs admission and rollout.

Site handles one decoded command at a time. The trusted window
admits only documents eligible for inline scripts without a response
policy, sends loads in increasing order and supplies the final URL.
Read addresses up to the browser's 64 KiB limit under the site budget.
The first load binds the process to a scheme and host even if that
load fails or all documents are released. Ports share a process.
Each document has a separate Session, immutable display, timer queue
and child budget. The caller supplies the site budget, a document
ceiling and 1 to 32 slots. The site reserves one shared paint scratch
buffer against the root before admitting any document. The buffer
starts at 65,536 entries and can grow to 262,144, charged to the
same root. Releasing a document keeps that capacity for reuse. A refusal to start, lay out or paint a
document returns Failed and retires that document. A protocol error
ends the channel.

The caller supplies a PageHost for the current document with fresh
entropy, a monotonic clock, a deadline and cancellation. A private
adapter uses UTC, disables string compilation and dynamic import
and grants no optional page features. The caller also supplies a
cancellation flag polled by script and the renderer. Deadline and
host cancellation checks between stages discard late replies.
Snapshotting, hit testing, the combined cascade and layout pass,
and painting can finish bounded work before the next deadline check. A window still needs a process termination deadline. No
requests to the window are implemented. External sources, storage,
navigation and images are outside this prototype. The window
dispatches timer wakes, which can be early. Clicks are hit tested
against the last layout. A dirty task takes a snapshot sharing
unchanged blocks and lays it out again. Paint emits commands into
the caller's buffer. The window validates them before replay. The
pane starts at zero with unit scale, no inset or scrolling, cell
metrics and a fixed size throughout the process.

Stop and Release name the last request. Either removes the document
without a reply. Release can follow Stop or Failed. A caller must
separately interrupt an active task or end an unresponsive process.
The serial command loop alone cannot interrupt a running script.

The session test uses two confined processes. It checks independent
tabs and sites, admission at capacity, a click, a timer, validated
paint, EOF during a request, stale routes and fresh load after a
failed child. The retained test, run in release mode with
TD_WEB_CORPUS set to td-web/tests/fixtures, measures the site budget
in process on the reading queue and synthetic pages. It excludes
the transport, command buffer and executable. Its charges after load
and click do not measure peak memory.

## Interrupting a busy child

The controller owns a queue under the transport's byte budget with
room for 1 through 128 commands. The reader validates the direction
and lengths before reserving body storage. Submit only a complete
command. A truncated frame, protocol error or queue refusal ends
the connection. On EOF close the queue, wake the renderer and end
the child. The window still owns the termination deadline.

Use one Activity per controller. Under one lock, the reader submits
commands and the renderer takes one at a time. Stop and Release set
the cancellation flag for an active command with matching document
and request, and mark a matching queued command. The renderer calls
Site::handle outside the lock with the flag wired to the host. A
cancelled command still enters the site in order with its flag set.
Suppress its reply. Take resets the flag for the next command.

The host reports each task phase on the same monotonic clock the
reader uses. Suspension keeps the current start time. A fresh task
starts its own interval. The reader checks for a warning during
partial reads and on timeouts. Use a polling interval of at most
one second. Emit at most one warning per request.
Serialize each warning and the final reply with their respective
controller transitions under the same lock. The window must keep
draining the channel, even for cancelled requests.

The interrupt integration test shortens the warning interval and
holds a native callback in script. The control thread warns the
parent, receives another tab's load, then stops the busy tab. The
same child completes the queued load and exits cleanly on EOF.
