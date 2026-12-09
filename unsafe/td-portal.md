# `td-portal` — the shared credential-descriptor module

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

`td-secret/src/sys.rs` carries exactly THREE syscalls through one x86-64
`syscall5` instruction: `recvmsg(2)`, `sendmsg(2)`, and `close(2)`, plus one
function-scoped `File::from_raw_fd` adoption. Safe `UnixStream` carries every
descriptor-free message; the raw layer carries only descriptors. This
record is this module's canonical record: td-portal, td-secret
(`unsafe/td-secret.md`) and td-open (`unsafe/td-open.md`) all compile
the same physical source with `#[path = "../../td-secret/src/sys.rs"]`
and none has an independent copy. The message headers, the bounded
ancillary parser and the receive and send loops are its safe child
`scm.rs`, which names no syscall, number, flag or adoption and reaches
the kernel only through this module's `recvmsg` and `sendmsg` wrappers.
td-compositor's raw module (`unsafe/td-compositor.md`) mounts the same
child under its own wrappers, flags, capacity and adoption; that shares
the parser, not this module, so td-compositor is no caller of it. It
borrows the stream and the descriptor it sends; no socket creation,
connection, path lookup, or caller-selected ancillary type enters the
surface.

The FileChooser dialog runs over the shared `td_ui::client`, whose own
transport module owns the keymap fd and the SHM pool descriptor passing
(`unsafe/td-ui.md`), so td-portal passes no Wayland descriptor. Its use
of the module is in `td-portal/src/secret.rs`: the secret store's one
send caller, whose exact provenance td-secret's record
(`unsafe/td-secret.md`) details, and the bus reader's one receive with
its one adoption call and one disposal call. The bus reader adopts each
received descriptor at receipt, so OpenURI.OpenFile's descriptor has a
single `File` owner until the frame's consumer drops it. The second send
caller is FileChooser's delivery to td-web in `td-portal/src/main.rs`
(`deliver_chosen`; `applications/portals.md`, "Caller authentication"):
one borrowed descriptor of a `File` the portal itself opened read-only
from the home view, one a message, its frame declaring one `UNIX_FDS`;
the `File` stays the portal's and closes when the choice is answered.
No received descriptor is forwarded.

Every receive requests `MSG_CMSG_CLOEXEC`, parses at most 128 ancillary bytes,
accepts only `SOL_SOCKET`/`SCM_RIGHTS`, and records a content or policy refusal
while valid framing remains walkable. It closes every recognizable installed
descriptor before returning that refusal. A structural framing error closes
everything collected through the last trusted boundary and returns because
later records cannot be identified; Linux closes descriptors that do not fit
the supplied control buffer. The one adoption allowance calls
`File::from_raw_fd` after refusing a negative number; its caller removes
the descriptor from its sole raw disposal queue before adoption, and
File owns every subsequent close. This is a source-pinned provenance
contract, not authority conveyed by a raw integer, and it avoids a
procfs reopen and its second inode permission check across UIDs.

The send path emits exactly one descriptor with a 24-byte control buffer and
fixed `SOL_SOCKET`/`SCM_RIGHTS`. `sendmsg` pins `MSG_NOSIGNAL` so a peer
departure is an error rather than a process-wide signal, and carries the first
bytes and descriptor atomically; a short body write continues through safe
`UnixStream` and the descriptor is not sent a second time. `close_raw` is
private to the raw module; its crate-visible disposal helper takes descriptor
numbers for refused or unused ancillary data, and its callers pass only numbers
returned in a connection's `Received` value or moved into its bounded pending
queue. That provenance is a source-level contract, not something the helper's
raw-fd type can express.

Confinement tests inventory every portal source file and pin the three syscall
numbers, the instruction and exact adoption body with two scoped allowances,
both ancillary constants, and `MSG_CMSG_CLOEXEC`/`MSG_NOSIGNAL`; the secret
store's own send, receive, and discard call sites are pinned in `secret.rs`.
There is no general descriptor-forwarding API, raw descriptor owner, mmap,
fcntl, ioctl, credential call, or network socket in td-portal beyond this. A
fourth syscall, a second ancillary kind, a third scoped allowance, another
production caller, or another raw descriptor adoption is an amendment here and
in `APPLICATIONS.md` in the same landing. A raw module other than this one and
td-compositor's mounting `scm.rs`, or a name added to `scm.rs`'s one pinned
`use super::` import, is an amendment here.
