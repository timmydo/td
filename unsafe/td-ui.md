# `td-ui` — the shared Wayland client transport

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

td-ui's `sys.rs` carries exactly FOUR x86-64 Linux syscalls through one
function-scoped instruction: `recvmsg` (47), `sendmsg` (46), `fcntl` (72)
pinned to `F_DUPFD_CLOEXEC` (1030) for the transport and to `F_GETFL` (3)
and `F_SETFL` (4) for the clipboard destination owner, and `poll` (7) for
the connection's wait once a consumer holds its waker. A second
function-scoped allowance adopts newly installed nonnegative descriptors
into `OwnedFd`. Safe `std` owns
connection setup, byte-only sends, timeouts, pool file creation and
unlinking, positional pixel writes and
keymap and format table reads, and every close. No raw pointer or unowned received
descriptor escapes the private module; the crate root denies `unsafe`,
and the two allowances are the module's only ones. Other architectures
are refused at compile time rather than inheriting its ABI. The rest of
the toolkit — the client over the transport, the raster, the chrome
bands, the keymap compiler, the repeat policy, the pointer and
data-device decoders, the widget window, the terminal model, renderer,
keyboard encoder and terminfo compiler, and td-widgets' font and wire
sources and td-vt's report-text predicate — has no raw boundary.

Every td-owned graphical program shares this one client, and every such
program's clipboard writes through its one destination owner; td-editor's
record (`unsafe/td-editor.md`)
records what the editor keeps. The ancillary length is written as the
8-byte `size_t` it is. Reusing this module does not transfer its
authorization to a new consumer: a program that depends on td-ui
inherits the transport through `wayland::Connection`, alone or beneath
`client::Client`, and the destination owner through
`clipboard::Outgoing`, and nothing else, and one that needs a raw
surface of its own gets its own roster entry. The PTY is td-pty's
(`unsafe/td-pty.md`).

The inherited-stream `fcntl` caller is pinned to `F_DUPFD_CLOEXEC`,
minimum descriptor 3. It duplicates the borrowed `WAYLAND_SOCKET`
descriptor; it never adopts or closes that original. The kernel's
successful returned descriptor is adopted once and converted to
`UnixStream`, then checked with safe `peer_addr`. Duplication works for
sockets, where reopening procfs does not. The original remains open until
its existing owner or process exit closes it. This mode requires exclusive
use of the inherited stream; socket timeouts are shared with the original.
Failed duplication adopts nothing.

The status `fcntl` callers are the clipboard destination owner's,
`status` pinned to `F_GETFL` (3) and `set_status` to `F_SETFL` (4), with
the caller's flags word. The private `Destination` in `clipboard.rs`
converts the supplied `OwnedFd` into a safe `File`, refuses anything but
a pipe/socket and writable access mode, captures the original status
word, adds only `O_NONBLOCK` (0o4000), and reads the exact status back
before writing; a readback that differs restores the word on the way
out. Safe `File` writes are bounded by `Outgoing`'s chunk, work and
deadline limits. No descriptor number or caller-selected command escapes
the raw module, and the flags word a caller passes is the one it read
back with `O_NONBLOCK` set, or the original. Only `Outgoing` constructs
and uses the owner. The owner exists before the flag is set, so every
exit after it restores the word: explicit completion and cancel restore
the original with readback and report restoration failures; a refused
readback in the constructor and drop make the same best-effort cleanup.
The owned `File` remains live until restoration has been attempted, then
std closes it: no adoption site or close syscall. Flags are shared with
the sender's open-file description; the caller must supply an
exclusively used write endpoint, not one concurrently used or
reconfigured by another writer. `Incoming`, the reader, owns no received
right: it makes its own socket pair nonblocking with safe `std` and hands
the client the producer end to send.

The receive callers are the connection's reader, `Connection::read_more`,
and `peer::drain`, which reads the far end of a socket pair a consumer's
tests own and hands the rights it adopts to the test as `File`s; it is
public because those tests are another crate, and it is held to the
connection's own byte and right budgets. The third is `rights::receive`,
the safe receipt a program with no raw boundary of its own calls on a
Unix stream it owns (td-web's file chooser connection to the session bus,
td-web/DESIGN.md, "Form controls"): one receive into the caller's
buffer, every delivered right adopted by this module before any refusal,
more than `MAX_RIGHTS` (4) in one receive refused with all of them
closed, and each right handed out as a `File` the caller owns, so no
descriptor number reaches it; a refused receive loses the bytes it
brought, so its caller ends the stream. `recvmsg` always requests
`MSG_CMSG_CLOEXEC` (0x40000000), with one borrowed byte slice and 128
aligned ancillary bytes. The bounded walk adopts every recognizable
nonnegative `SOL_SOCKET` (1) / `SCM_RIGHTS` (1) descriptor before checking
truncation or policy, continuing past unknown records and invalid descriptor
entries while record boundaries remain trustworthy. A broken boundary stops
the walk; Linux supplies conforming framing and closes rights that do not
fit. Truncation, unknown control kinds, invalid entries and broken framing
are refused after ownership has been established, so drops close all
delivered descriptors. Valid rights move into the connection's FIFO, bounded
to eight pending descriptors independently of its byte queue. The
no_std `td-widgets::inbox::Inbox` holds those owners in fixed slots.
The connection and the scripted peer use separate queues under the same
limits. A refused read drops its new rights and appends no bytes. Earlier
rights stay in the FIFO until consumed or dropped with the connection.
Overflow, parse failure and disconnect require connection teardown.
The FIFO is private. The client pops one right at
a time in arrival order, and its only other writer is the test-support
`peer::push_descriptor`, held to the same bound. The client's keymap
reader, format table reader and data source send are recorded below. A
consumer of the toolkit with objects of its own pops their rights through
the client's accessor under its own contract (`unsafe/td-editor.md`
records that the editor has none).

The poll caller is `Connection::read_more`, and only once a consumer has
asked for the connection's `Waker`. `readable` builds a two-entry `pollfd`
array on its own frame — the connection's stream and the waker's own end
of a private nonblocking datagram pair, each borrowed, each `POLLIN` (1)
only — and passes its length and a timeout of at most 65535 milliseconds
taken from the connection's bounded wait, never a negative (infinite)
one. It returns which entries reported any event; a hangup or error is
readiness, so the read that follows reports it. Interruption is readiness
of neither. No descriptor is adopted, closed or chosen by the caller: the
two are the connection's own, and the waker's end is drained with at
most 64 safe nonblocking receives. The pollfd layout is asserted at
eight bytes.

The only send caller is the connection's descriptor-send path. `sendmsg`
carries exactly one borrowed `File` in a 24-byte ancillary extent,
`cmsg_len=20`, and fixed `SOL_SOCKET`/`SCM_RIGHTS`. The caller supplies only
the client's unlinked 0600 regular SHM backing files, a dedicated
linear DMA-BUF image lent by the renderer for the plane add request,
or a fresh private endpoint a consumer's clipboard hands it.
`MSG_NOSIGNAL` (0x4000) makes peer
loss an error. The no_std `td_widgets::outbox::send` lends the right
to the write callback until the first successful write. It retries only
ordinary bytes after a short write. Interrupted calls transfer nothing. The complete message has one five-second write deadline, including
retries, capped by the startup deadline while the consumer holds one.

The host consumes one right through `EventStream::pop_right` for each
format table on the bound DMA-BUF feedback object. Check the single
size word before waiting or popping. A disabled binding drops the right
unread. Otherwise `read_formats` requires a positive multiple of 16
through 64 KiB and a regular file covering that extent. Use safe
`File::from` and read the admitted bytes positionally at zero. Failure
disables DMA-BUF. File reads share the keymap reader's latency limits.
The client neither maps an image nor calls the GPU driver.

The no_std client router consumes received rights through two calls to
`EventStream::pop_right`. The private host adapter draws both from the
connection's FIFO. The keyboard event
handler pops exactly one per `wl_keyboard.keymap`, including unsupported
formats and events queued on a retired keyboard. A retired keyboard's
descriptor is dropped unread. For an active keyboard, `client::read_keymap`
converts the owner to `File` with safe `From`. The no_std
`td_widgets::client::keymap_in` checks the text-v1 format and 1..=1 MiB
extent before asking the host for a regular file's length. It admits
storage only if that length covers the advertised extent. The host reads
exactly that extent with
`FileExt::read_exact_at` at offset zero, so the compositor's shared offset
never moves. The payload must be UTF-8 with one trailing NUL, and the
complete bounded compiler must accept it before any press translates. No
mapping or procfs reopen is used; a concurrent truncation returns an I/O
error, not SIGBUS. Reads of an admitted regular file are synchronous; no
hard latency claim is made for a stalled filesystem. A refused map leaves
the keyboard without one until a later map succeeds. The other pop is a
source's send, `wl_data_source.send` or, for a consumer that asked for the
primary selection, `zwp_primary_selection_source_v1.send`, at one site for
both: after the complete schema is checked, exactly one right is popped
per send; for the live source and a supported text MIME it
is handed to the consumer as an owned descriptor inside the typed outcome,
otherwise it is dropped, closing the descriptor, and the consumer's use of a
handed-on right is its own contract: the widget window and the editor's
window (`unsafe/td-editor.md`) each hand it to `clipboard::Outgoing`. A
missing descriptor waits in the loop for at most the write deadline,
without assuming ancillary boundaries coincide with wire-message
boundaries.

Confinement tests pin the complete raw source fingerprint, the syscall and
flag values, the two function-only allowances, the single instruction and
adoption sites, that no other td-ui module names the raw module but the
safe receipt and that
only `wayland.rs` calls its four transport wrappers (the poll with two
readable-only entries), but `rights.rs`'s one bounded receive, and only
`clipboard.rs` its two status wrappers, through the destination owner
alone, whose whole implementation is fingerprinted and whose five status
calls are pinned each at its exact site and in its exact form, that
the crate root denies `unsafe`, that the keymap and format table readers
and the send are the only internal pops beyond the FIFO's own accessor,
the readers with their size and regular-file checks, and that the module names no
terminal request, session call or signal mask. Kernel tests exercise
transfer, close-on-exec duplication, refusal cleanup and truncated
rights, poll readiness per entry with timeout and hangup, and the
destination owner over real pipes and sockets: nonblocking mode and its
restoration through a shared alias on completion, cancel and drop, the
refusals, the deadline and the byte budget; a byte-level synthetic
control test checks cleanup beyond unrecognized records and invalid
entries.

No mmap, ioctl, session call, signal mask, GPU access, poll beyond the
connection's two-entry wait, close syscall, credential call, raw
environment-fd adoption or received-fd consumer beyond the keymap and
format table readers, the send hand-off and the safe receipt's caller
is authorized here. The
safe receipt's caller records what it does with the files in its own
design (td-web's, "Form controls"). A fifth syscall, fourth fcntl
command, another caller, or additional allowance amends this section
and `td-ui/DESIGN.md` in the same landing; a consumer that takes a right
from the FIFO records that consumer in its own section.
