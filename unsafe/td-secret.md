# `td-secret` — the credential portal client

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The explicit `check-portable-token --create-test-credential` diagnostic
adds one function-scoped syscall instruction in `pin_sys.rs`. It admits
Linux x86-64 only. Its safe wrappers borrow a live terminal descriptor and
own all kernel buffers until return. `ioctl(16)` has exactly TCGETS
(0x5401) and TCSETSF (0x5404), each operating on the kernel's 36-byte
termios layout, not libc's structure. TCSETSF flushes pending input on
entry and restoration; it can wait for terminal output to drain. The PIN
reader clears echo, canonical processing, signals and input transforms,
checks the accepted mode, and restores the exact saved mode. Restoration
is attempted on every normal error and Drop; process termination or a
failed terminal driver cannot guarantee restoration or bounded teardown.
This is host-owned input, not secure attention or a td authorization path.

`poll(7)` receives one eight-byte repr(C) pollfd, requesting only POLLIN
with a fixed 50 ms timeout. Disconnect/error events refuse. The safe reader
uses O_NONBLOCK and checks the original operation deadline around input;
poll readiness alone grants no secret release. `prctl(157)` is fixed to
PR_SET_DUMPABLE(4, 0), followed by PR_GET_DUMPABLE(3) requiring zero.
Unused syscall argument registers are zero. There is no restore-to-dumpable
API. The diagnostic calls this before PIN/crypto work and also requires
td-secret's memory rule: no swap on storage (zram without a writeback
device keeps its pages in memory) and a zero core soft limit. A trusted
host kernel, root and
terminal are prerequisites; suspend/hibernation integration and
ordinary-account Guix use are not admitted by this diagnostic. The portable
vault's standalone host adapter calls the same protection, under the same
swap and core-limit requirements, before any PIN or vault key enters an
ordinary desktop account's process; it adds no syscall or request.

The private notebook service uses that same process protection through
`portable_host.rs`, after its immutable service-identity and inherited
root-owned socket admission. It accepts no storage-swap override. Its
`notebook_wire.rs` framing, private token-result adapter and service engine
use only safe std and add no syscall or descriptor-adoption site. The shared
`frames.rs` endpoint helper also admits an explicitly reserved non-root
service UID; the token and storage workers require UID zero.
The notebook startup additionally verifies GIDs, supplementary groups and
zero effective capabilities before duplicating stdin.

Only `pin_terminal.rs` calls the terminal wrappers; only `token_check.rs`
and `portable_host.rs` call process protection. No descriptor adoption,
mapping, signal handler or general request interface is added. Tests pin
the raw surface and use real PTYs for echo, cancellation, timeout and
restoration. Those real PTYs come from the test-only fixture
`unsafe/td-secret-pty-fixture.md` records.

td-secret is a library with a binary that only calls its `run`. The
library's one other public module, `pass`, the notebook API td-pass
links (`td-secret/PORTABLE.md`), reaches these surfaces only through the
portable host adapter's process protection and token worker, and the
host-event watcher's descriptor receive below; linking it adds no
syscall, request or allowance. td-pass itself forbids unsafe code, and
its confinement test confines td-secret to its backend file, which holds
the vault thread and the host-event watch, and its worker dispatch.

The client compiles the td-portal surface's `td-secret/src/sys.rs` directly: the
same three-syscall instruction and exact descriptor-adoption allowance.
`client.rs` and the host-event watcher below are its only descriptor
receivers. Each D-Bus frame retains at most one SCM_RIGHTS descriptor;
an owning guard closes it on every refusal and drop. An authenticated
`td.Secret1.Retrieve` reply transfers that one descriptor through the
shared exact adoption function. The file must be regular, unlinked, and
at most 4096 bytes. The client reads it positionally from zero, checks
for growth beyond its advertised extent, and writes the credential to
its stdout pipe, which td-mail captures directly without a shell.
Applications import no cryptographic implementation.

The receive loop reads exactly the current D-Bus frame, negotiates descriptor
transfer, checks the declared descriptor count, and never assigns a descriptor
from another frame to a reply. One deadline bounds the whole exchange and a
32-frame limit bounds unrelated traffic. Confinement tests pin the shared
module, sole receive/adoption sites and disposal guard.

The portable vault's host-event watcher, `portable_events.rs`
(`td-secret/PORTABLE.md`), reads the system bus through the same receive
wrapper after negotiating descriptor transfer. A frame keeps at most one
descriptor under an owning guard that closes it on every refusal and
drop; any more are closed as they arrive and the frame is passed over.
Only an `Inhibit` reply whose one `h` argument names it gives up its
descriptor, through the same exact adoption function: logind's
sleep-delay inhibitor, held until its owner drops it. It adds no
syscall, request or allowance; confinement tests pin its sole receive,
adoption and disposal sites and these two files as the crate's only
receivers.

The td-portal surface also has one additional send caller in `td-portal/src/secret.rs`.
It sends only a read-only descriptor for an already-unlinked regular file,
after obtaining the requester application identity from the broker and
reading that application's named credential. Secret bytes are written only
after unlinking. The credential method accepts no incoming descriptor.

After fd negotiation, the portal's bus reader also uses the shared receive
wrapper. It adopts every received fd at receipt through the one adoption
function, each number leaving the received list before its adoption; if an
adoption is refused, the numbers not yet adopted are disposed of through the
crate-visible helper and the reader stops. The frame carries the adopted
`File`s with its count for bounded D-Bus decoding. Only OpenURI.OpenFile
keeps one, which it reads with positional reads and drops after copying it
for Firefox (`applications/portals.md`, OpenURI); every other
descriptor-carrying call drops them and is answered with InvalidArgs
rather than terminating the service. Oversized frames take the bounded
drain. This is a production caller of the adoption function and adds no
syscall, ancillary kind or allowance. This receive, adopt and dispose
set is confined to secret.rs and pinned in tests.
