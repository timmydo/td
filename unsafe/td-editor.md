# `td-editor` — the Wayland scratch editor

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The editor's `sys.rs` imports two safe wrappers from `td-fs/src/entry.rs`.
That shared module carries five x86-64 Linux syscalls through one
function-scoped instruction. The editor uses `flistxattr` (196) and
`renameat2` (316). td-web uses `linkat` (265) and shares `fstatfs` (138)
with td-db-server. Only td-util uses `utimensat` (280).
The shared module adopts no descriptor.
The Wayland transport — `recvmsg`, `sendmsg`,
`fcntl` pinned to `F_DUPFD_CLOEXEC` and the one adoption site — and the
clipboard destination owner's `fcntl` pinned to `F_GETFL` and `F_SETFL`
are td-ui's (`unsafe/td-ui.md`), which the editor depends on by path and
reaches only through the toolkit's connection and its
`clipboard::Outgoing`. Safe `std` owns file creation/unlinking and every
close. No raw pointer escapes this private module. Other architectures
are refused at compile time rather than inheriting its ABI. The core,
layout, renderer and controller have no raw boundary.

`flistxattr` is the file adapter's attribute query. `files.rs` alone calls
`has_attributes` with a borrowed, opened regular file: the destination before
replacement and the prepared/published temporary inode. Copy also queries
its already-opened parent directory before and after its permission probe.
A minimal default ACL can override umask and collapse into ordinary mode
bits on the child, so inspecting only that child cannot exclude inheritance.
Confinement pins both parent inspections and the shared query helper.
The wrapper fixes
both list pointer and size to zero, returns whether the kernel reports any
listable names, and propagates every query error. No name, value, allocation,
attribute mutation, descriptor adoption or caller-selected pointer crosses
this boundary. Stable `std` has no extended-attribute query. File ownership
and mode use safe `fchown`/`File::set_permissions`, with readback; ordinary
open/read/write, replacing rename, hard-link fallback, unlink and sync use
`std` too.
An unsupported query refuses saving, not just replacement. Attributes hidden
from the calling credentials are not proven absent by Linux's listing API;
the exact supported-file boundary is recorded in `td-editor/DESIGN.md`.

td-web alone calls `publish_unnamed` to publish a synced O_TMPFILE.
It checks the file descriptor names a regular file with zero links,
borrows it across the call and builds its absolute /proc/self/fd/N path
in 32 stack bytes. A separate buffer holds exactly one Unix basename
of up to 255 bytes and its trailing zero. Reject empty, dot, dot-dot,
slash and NUL. The fixed AT_FDCWD source base and AT_SYMLINK_FOLLOW
resolve the descriptor link without the capability required for
AT_EMPTY_PATH. The final component under the borrowed destination
directory must be absent. Neither name outlives the call. No C pointer
or descriptor is returned. On error no weaker publication is tried.
Only td-web and td-db-server call `space`: for the free space that saves and
site storage leave, and for the room of the store's disk in the server's
statistics. It borrows an opened file across the call and lends the
kernel fifteen words of the caller's stack, `struct statfs` with its
tail padding; it returns two sizes and changes nothing.
The editor's confinement test pins the entire module and its constants.

td-util's `touch` calls `touch_path` to update timestamps without opening
the target for I/O. The wrapper rejects interior NULs and reserves the
last byte of a zeroed 4096-byte stack buffer for the terminator.
It builds two Linux x86-64 `timespec` values in access then modification
order, each a pair of signed 64-bit seconds and nanoseconds. Each time
comes from the corresponding reference metadata or uses `UTIME_NOW`
or `UTIME_OMIT` in the nanoseconds field. Both buffers live through the
synchronous call. `syscall3` passes `AT_FDCWD`, the path and the times
to `utimensat`, zeroing the flags in r10 so the final symlink is
followed. Callers supply no pointers, descriptors or flags.

The td-util tar writer also queries the opened archive and staged file for
attributes before replacing a regular archive. It uses the same size-only
wrapper.

The editor file adapter, td-util tar and gzip writers, td-ssh-keygen signature
publisher, td-db-server external object copier and td-forge public
store initializer call `rename_entry`, borrowing opened source and
destination directories and two literal Unix basenames. The forge
moves the complete `store` directory from private staging to the
requested name beneath the opened publisher-owned parent.
The file adapter calls it for a rename and to give a new file or copy its
name: there both directories are the one opened parent, the source its own
temporary file, and `EINVAL` or `ENOSYS`, a filesystem or kernel without
`RENAME_NOREPLACE`, falls back to a `std` hard link, which cannot replace
either.
The wrapper rejects empty, dot, dot-dot, slash-containing,
NUL-containing and over-4096-byte names,
owns both C strings across the call, pins the first and third arguments
to those borrowed descriptors, and fixes flags to `RENAME_NOREPLACE` (1).
It cannot overwrite, exchange, follow a final symlink, or adopt a
descriptor. The file adapter permits cross-parent moves only for regular
files; cross-filesystem moves fail without copying or deleting anything
as a fallback. Both parent handles are checked before publication and
synced and checked afterward. The
one instruction accepts five arguments (r10/r8 for the last two); the
three-argument callers pass zero for both extra registers. Unsupported
kernels/filesystems return an error; there is no fallback to overwriting
std rename or a copy/unlink sequence. Source observations and no-follow
O_PATH handles use safe std; they detect stale entries but cannot provide
a source-inode compare-and-swap against a same-authority racer. After
kernel success the worker always reports publication and updates file
paths, even when sync/readback fails. See the editor rename contract.

The clipboard destination owner and its `fcntl` status commands are
td-ui's (`unsafe/td-ui.md`), reached as `td_ui::clipboard::Outgoing`, which the
editor's `transfer` module re-exports as its `Outgoing`; the editor
keeps `transfer::Incoming`, the receiver over a private socket pair
this process makes nonblocking with safe `std`. The window hands
`Outgoing` the send right td-ui's client delivers typed and passes the
client a fresh private socket endpoint for receiving selected UTF-8
text.

Received rights reach the editor only through td-ui's client
(`unsafe/td-ui.md`), which pops every right it consumes: the keymap's,
whose compiled or refused outcome the editor acts on without seeing the
descriptor, and the data source's send, whose right the client hands the
editor as an owned descriptor after checking the complete schema. The
editor pops no right of its own. Tests inspect sent SHM pools through
td-ui's `peer::drain` (`unsafe/td-ui.md`).

The editor's one descriptor consumer is td-ui's `clipboard::Outgoing`,
which takes the send right the client hands on for a live source and a
supported MIME; the editor drops it while an outgoing writer is pending;
what the client drops before handing on is td-ui's (`unsafe/td-ui.md`).
No clipboard endpoint
is reopened through procfs or admitted as a regular file. Destination
writes use std and assume Rust's ignored SIGPIPE disposition, as
documented by the transfer API.

The editor hands td-ui's descriptor send (`unsafe/td-ui.md`) only the
producer side of a fresh private UnixStream pair for
`wl_data_offer.receive`; the SHM backing files are td-ui's client's. The
receiving side uses safe std nonblocking mode, is bounded to 1 MiB and
is never mapped or written to disk. The local producer owner is dropped
after the request is sent.

Confinement tests derive the local source inventory from the directory and
pin that no source is mounted by path (the shared font, font data and wire
sources are reached through td-ui), per-file keyword counts without prose
slack, the function-only allowance, the complete raw source fingerprint,
syscall values, all production wrapper call sites, that no file adopts a
descriptor, that the Wayland adapter pops no right and that neither it
nor the transfer module names the raw module.
Conditional allowances, include paths, nested source directories and
generated source includes are refused. Kernel tests of the transport and
of the clipboard destination owner are td-ui's (`unsafe/td-ui.md`); the editor's
exercise its paste receiver over real sockets and the file transaction
against a scripted peer.

No mmap, ioctl, GPU access, poll, close syscall, credential call, child exec,
raw environment-fd adoption or other received-fd consumer is authorized here. A
new syscall, another caller, incoming descriptor consumer, or
additional allowance amends this section and `td-editor/DESIGN.md` in the
same landing.
