# Site processes

The browser owns one pool per window. The window never performs a
blocking exchange. Its renderer opens documents, calls the child, and
reaps released documents after dropping sessions and changing privacy
mode. The renderer keeps a pool handle until shutdown. A nested browser
callback may inspect the active document but cannot drive the pool.

## Ownership

A site is a URL scheme and canonical host. Ports share one process,
while subdomains and schemes are distinct. The grouping gives no
authority to access another origin's data. The browser selects a
document and all its grants before dispatching. A callback uses only
the chosen document's host and validates the operation and payload.
No incoming identifier selects a browser object.

At most four site processes run. Opening a fifth closes and reaps
the least recently shown site before launching a replacement. Among
unshown sites the oldest goes first. Only displaying a document
updates recency. Tabs retain handles, never
their own process owners. A route holds a reference to the exact
site instance, including a window generation. Evicting a site makes
all its routes dead even if a new process serves the same host.
Entering or leaving private mode revokes all routes synchronously
and schedules renderer cleanup. A subsequent open also closes all
older generations before admitting a site.

Each site accepts up to 32 live document routes including work in
flight. The last handle marks the document released without locking.
Before resuming a parked tab, the window tries to poll the child's
exit status. If the renderer owns the registry, the window uses the
last known state. It never waits for the renderer. Each renderer
cleanup and admission also polls for exit before reusing a stream.
Loss of a child invalidates all its routes. Restoring a lost tab uses
normal navigation, including any form resubmission prompt.
Renderer cleanup asks the child to forget each started document and
waits for acknowledgement. Each site's cleanup pass has one second
to finish. An idle process can then serve other tabs at the site.

## Exchange

The launcher and its single stream follow
[the content process contract](../td-web-content/DESIGN.md).
One renderer transaction runs at a time across the pool. The browser
writes a call or release. Each callback in a call waits for its
matching answer before the handler proceeds. A terminal done, failed
or released frame ends the transaction.

Every message starts with a 32-byte header, with these fields in order.

| Bytes | Meaning |
| --- | --- |
| 4 | ASCII `TDS1` |
| 4 | Tag |
| 8 | Document identifier |
| 8 | Transaction serial |
| 4 | Callback ordinal |
| 4 | Body length in bytes |

Numbers are unsigned little endian. Browser-generated identifiers and
serials are nonzero and never reused in a pool. Callback ordinals start
at one in each call, advance by one and are echoed in answers. Other
messages carry zero in this field. The browser sends call (1), stop
(2), release (3) and answer (4). The child sends callback (5), done
(6), failed (7), pulse (8) and released (9). Only call, answer,
callback and done may have bodies, up to 16 MiB each. Messages must
match the exact transaction, direction and protocol state before any
body allocation or callback. A malformed or incomplete exchange
discards the entire site. A handler failure or callback refusal
retires the document, allowing siblings to continue after a complete
terminal response.

One child thread reads commands and answers. A second executes the
handler, including release. Both serialize writes through one lock.
A 50 ms stream poll retains partial frames. The browser allows ten
seconds per incoming frame. While the handler runs without waiting on
a host callback, the reader sends a pulse every half second so long
scripts can use the browser's ordinary warning and stop action.
Each outgoing frame has a ten-second limit.

On cancellation the renderer finishes an in-progress write if possible,
sends a stop for the current transaction, suppresses callbacks and
discards the result. The reader sets the handler's interrupt flag and
wakes a waiting callback. A stop racing a completed call cannot cancel
the next call. Native browser callbacks must themselves be bounded and
observe cancellation. The renderer checks again before sending any
answer. From detection, one second is allowed for a terminal response,
including time to finish any partial write. Thereafter the browser
closes the stream and reaps the process through the launcher's bounded
shutdown path, even if pulses continued. The child exits on loss of
the parent stream without waiting for the handler to return.

## Storage and tasks

Each child has a 128 MiB td-alloc root for handler state and all message
storage. The launcher independently caps its address space at 512 MiB
or the lower inherited limit. Four sites thus account for at most
512 MiB of charged child storage and eight tasks including the four
8 MiB handler stacks. Code, runtime, stacks and kernel buffers are
outside the td-alloc totals.

Pool tables, shared handles, retained stale routes and copied hosts
charge the browser-supplied pool budget. A child adds one stream and
one process descriptor in the browser, with the temporary child end
during launch as specified by the launcher. The renderer borrows the
request and reuses two vectors charged to the caller's task budget
across callbacks. Incoming storage holds at most one 16 MiB body and
becomes the result. Answer construction shares that task budget,
including simultaneous old and replacement layouts on growth.
Oversize answers are refused before transmission. No per-site
message buffer remains in the browser between calls.

In an x86-64 release exercise with the confined launcher, four sites
with 32 live routes apiece and 16–17 byte hosts charged 14,267 bytes
in total including the root metadata and the harness's handle vector.
Revoking all routes and reaping returned that charge to 696 bytes for
the root and empty pool. The budget covers longer names and retained
dead handles too.
