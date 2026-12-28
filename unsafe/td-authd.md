# `td-authd` — the secure-attention authority channel

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The private-channel surface has four x86-64 Linux syscalls through one
function-scoped instruction: recvmsg(47), setsockopt(54), getsockopt(55),
and poll(7). Another function-scoped allowance adopts freshly installed
nonnegative descriptors into OwnedFd. Safe std owns byte sends, stdin
duplication, socket timeouts/shutdown, descriptor metadata and every
close. Other architectures are refused.

The socket options are fixed to SOL_SOCKET(1), SO_PASSCRED(16)=1,
SO_PASSPIDFD(76)=1, and SO_PEERCRED(17) with an exact twelve-byte ucred result.
The latter authenticates the root socketpair creator, not its later peer.
Each receive instead admits one SCM_CREDENTIALS(2) and one SCM_PIDFD(4).
The kernel supplies the message sender's identity. Its uid must match the
configured peer, and a retained live pidfd's device/inode identity must match
each subsequent receive. A PID is never used to authenticate or signal it.

Recvmsg fixes MSG_CMSG_CLOEXEC(0x40000000), one borrowed byte slice, and 128
aligned control bytes. Recognizable SCM_RIGHTS(1) and SCM_PIDFD descriptors
are immediately owned, including after a policy refusal while framing remains
trustworthy. Truncation, unsupported records, duplicate/missing identities,
invalid fields or bounds drop all delivered owners. No received descriptor is
exposed beyond the private channel implementation. Only the admitted peer
pidfd remains open. Poll uses one borrowed pidfd, POLLIN(1), and timeout zero;
any event or error refuses liveness, including when stream bytes remain.
The workspace intake also borrows one UnixStream for `channel_open`,
requesting only POLLRDHUP(0x2000), with timeout zero and unused arguments
zero. Any returned event or syscall error ends its owned helper. The fixed
repr(C) eight-byte pollfd remains alive through the synchronous call; no
pointer escapes, no byte is read, and no descriptor is adopted. This wrapper
is unused by the compositor which compiles the same module.

Confinement tests inventory the complete production source, pin keyword counts
without prose slack, function-only allowances, both bodies, ABI layouts, all
syscall and option values and production callers. A fifth syscall, new option,
caller, descriptor consumer or allowance amends this section and
td-authd/DESIGN.md in the same landing. The fixed-program launch
consumer adds no raw syscall or descriptor-adoption surface. Its startup
admits only the three standard descriptors before the channel greeting.
Safe std replaces all three with `/dev/null` for every child; the
Channel sender-pinning greeting precedes the first spawn. The
unprivileged terminal-exec path checks its already-dropped identity and
exact session cgroup before a fixed exec. Safe std creates a new process
group for the terminal helper; neither path adds a raw syscall or
credential switch. The closed request roster also admits task manager
request 07. After the same credential and cgroup checks, it execs only
/bin/td-taskmgr with no arguments and the fixed human Wayland socket.
This ordinary human program retains the system PID view and current
signal permissions; it gains no elevation or authority descriptor.
Requests 08, 09 and 0b are the same fixed exec of /bin/td-editor,
/bin/td-photo or /bin/td-dua with no arguments, request 0a of
/bin/td-review with the one fixed argument --choose-repo, and request 0c
of /bin/td-agent with no arguments and three fixed environment
variables, each started in the verified account home. Request `22` is
the same fixed exec of /bin/td-software, started at / with one fixed
environment variable and either no arguments or the one pair `--select
NAME`, for an application name in the registry grammar that root checks
and terminal-exec checks again. Request `30` is the task manager's fixed
exec of /bin/td-mixer, the sound panel, with no arguments and the fixed
human Wayland socket. Request `34` starts /bin/td-settings with no
arguments in the verified account home. Request `35` starts
`/bin/td-mixer --recorder` there with the fixed display.
Request `36` is the fixed exec of /bin/td-term running `/bin/td-mux
connect --hold LINK`, its one operand a session's link that root and
terminal-exec each hold to `td-mux-core/src/link.rs`.
They add no raw syscall,
descriptor or credential operation. Request 0d starts no human program:
root itself runs the fixed /bin/td-svc client with `start NAME`, for
an application name in the registry grammar that root's immutable
registry holds, through the same cleared spawn, and nothing else.
Request 0f runs it with `status NAME` for such a name. Request 0e is
refused. They add no raw syscall, descriptor
or credential operation either. Request 24 starts no human program
either: root runs its own fixed /bin/td-authd application-cache with the
human's UID, a validated application name and one of five fixed verbs
through the same cleared spawn, reading its output through a safe std
socketpair; it adds no raw syscall, descriptor or credential operation.
Confinement pins the complete startup and launch sources as well as the
raw channel boundary.

The compositor's optional authority client compiles td-authd's exact channel and
raw modules under `authority::{channel,sys}`. This adds the shared fixed
setsockopt and pidfd poll calls and their two function-scoped allowances to
the td-compositor surface; it adds no operation to the shared raw module. The Wayland raw
module remains separate. Only the authority client calls the
shared Channel constructor; no private-channel descriptor reaches the
Wayland or clipboard interfaces. Its greeting occurs before the first
worker; one worker then owns framed exchanges, and the authority-mode launcher
creates no child process. Original stdin remains exclusive in the compositor.
Both crates pin the shared source, while compositor confinement pins the two
shared include paths and the startup/worker caller roster. The target recipe
stages those exact sources and runs their transport and client-policy tests.

## Named credential intake boundary

The named-write intake has a separate shared raw module,
`td-authd/src/secret_sys.rs`, compiled by td-secret's console client as
well as td-authd. It never changes the private compositor channel's
ancillary policy. Its one function-scoped x86-64 instruction carries
recvmsg(47), sendmsg(46), setsockopt(54), getsockopt(55), poll(7),
fcntl(72), and memfd_create(319); one separate scoped adoption owns newly
installed descriptors. Safe std owns listeners, connections, deadlines,
metadata, positional reads, buffer writes and every close.

The receiver enables exactly SOL_SOCKET(1)/SO_PASSCRED(16) and
SO_PASSPIDFD(76), each with a four-byte value 1, before sending its greeting.
The peer-UID query uses only SO_PEERCRED(17), with an exact twelve-byte
ucred result. The console accepts only a root peer; root intake admits
only its configured human owner. Each receive retains exactly one valid
SCM_CREDENTIALS(2), one SCM_PIDFD(4), and at most one SCM_RIGHTS(1)
descriptor. Every recognizable delivered descriptor is owned before any
policy or truncation refusal. The control area is 128 aligned bytes and
MSG_CMSG_CLOEXEC is mandatory. Each request frame must carry exactly one
credential descriptor in total; continuations must retain the same live
sender pidfd identity. The private channel refuses rights.
Poll checks one borrowed sender pidfd, POLLIN(1), with timeout zero; any
event or error means the submitting process is no longer live.

The console creates one memfd with a fixed NUL-terminated diagnostic name
and exactly MFD_CLOEXEC(1)|MFD_ALLOW_SEALING(2). It writes the bounded
credential, then applies F_ADD_SEALS(1033) with exactly
F_SEAL_SEAL(1)|F_SEAL_SHRINK(2)|F_SEAL_GROW(4)|F_SEAL_WRITE(8).
F_GET_SEALS(1034) checks those four bits before transfer and before root
reads the descriptor. Additional seal bits do not weaken those required
restrictions. The receiver requires a regular file of 1..4096 bytes and
uses positional reads from offset zero while retaining the exact received
file. There is no path reopen, shared-offset mutation, memory mapping,
caller-selected fcntl command, or arbitrary descriptor forwarding.
The sender carries one borrowed descriptor in exactly 24 ancillary bytes,
SOL_SOCKET/SCM_RIGHTS, with MSG_NOSIGNAL; a short send continues only its
ordinary bytes and never retransmits the descriptor.

Confinement pins the complete shared raw source, syscall and option values,
ABI layouts, the two scoped allowances and the caller roster. Kernel
oracles cover sealed-descriptor immutability and transfer, sender identity,
refused ancillary cleanup and descriptor-count limits. New commands,
options, syscalls, descriptor consumers or allowances amend this section
and both `td-authd/DESIGN.md` and `td-secret/DESIGN.md` in the same landing.

## Local installation intake

`td-authd/src/deployment.rs` is an additional safe consumer of the
`secret_sys.rs` transport. Its root receiver and human client use the
fixed peer-UID query; every request fragment uses the credentials/pidfd
receive and liveness wrappers. It refuses all received SCM_RIGHTS owners,
closing them by drop. No memfd, seal, send-descriptor or arbitrary
descriptor forwarding API is used. The request contains a bounded source
path and manifest ID. Root opens and pins that requester-owned directory
through safe std and later transfers only its own directory File as the
fixed installation helper's stdin. The private compositor channel
transfers no descriptors. The intake keeps the queue's backoff row
through `td-authd/src/backoff.rs`, as the hostname intake below does, and
answers a refused frame with one byte through safe std. The complete
controller source and fixed child argv are pinned by confinement and
behavioral tests. No instruction, syscall, option or allowance is added.

## Whole-disk installation intake

`td-authd/src/disk_install.rs` is a further safe consumer: it calls only the
fixed peer-UID query, on each accepted setup connection, and receives
nothing through the credentials/pidfd or SCM_RIGHTS wrappers. It passes the
accepted socket and one end of a socketpair it creates as the fixed
installation service's stdin and stdout through safe std `Stdio`, and
forwards no other descriptor. The consent channel it speaks is a byte codec
compiled from td-install, with no descriptors. The controller source, its
fixed child argv and the codec's freedom from unsafe and I/O are pinned by
confinement tests. No instruction, syscall, option or allowance is added.

## Workspace launch intake

`td-authd/src/workspace.rs` is a further safe consumer: it calls the
fixed peer-UID query, on each accepted connection to the workspace
intake, and receives nothing through the credentials/pidfd or SCM_RIGHTS
wrappers. It passes the accepted socket as the fixed credential helper's
stdin and stdout, and one end of a socketpair it creates as its stderr,
through safe std `Stdio` from `OwnedFd`, and forwards no other
descriptor; the helper execs `workspace-exec`, which execs td-jail with
those descriptors, so the connection becomes the jail's channel without
a descriptor ever being sent. Root reads the helper's stderr through its
own end. For a workspace instance it retains a clone of the connection
for the fixed `sys::channel_open` poll above, checks every 20 ms while
draining bounded stderr work nonblocking, and kills and reaps the owned
helper on disconnect, poll failure or unwinding. Sandboxes retain their
relay's lifetime protocol. Its grant verbs and a deletion's clear run
the grant table's writer through `grant_requests.rs`'s one spawn path. A
deletion's emptying of a sandbox's home runs as the account, through the
same credential helper, as `workspace-empty`: safe std opens each
directory by an `O_PATH | O_NOFOLLOW | O_DIRECTORY` handle, restores its
owner's mode through that handle's procfs path, reads it through a
second open of that path, and removes entries without following links.
Root reads a sandbox's home only by its top-level listing and one fixed
name in it, the deletion mark `.td-deleted`, through an `O_NOFOLLOW |
O_DIRECTORY` descriptor of the home's, and makes or removes that mark
through the same descriptor's procfs path, created exclusively with
`O_NOFOLLOW`. A workspace slot's instance (td-authd/DESIGN.md,
"Workspace instances") passes the same two descriptors the same way and
no other; its views are published through `grant_views.rs`'s one
publication path below. A deletion first ends the account's processes
through plain files of its `td-workload-UID` delegation: safe std opens
the delegation by an `O_NOFOLLOW | O_DIRECTORY` descriptor, writes `1`
to its `cgroup.kill` and reads its `cgroup.events` into a fixed 4 KiB
buffer, each opened with `O_NOFOLLOW` through that descriptor's procfs
path, and sleeps between reads to a deadline; it signals no process
itself. Root reads a workspace's scratch tree's four directories only by
their top-level listings, each through an `O_NOFOLLOW | O_DIRECTORY`
descriptor that must be the account's. The controller source, its fixed
helper, jail and emptier argv, its peer rule, its one kill write and its
one call of each prior check are pinned by confinement tests. No
instruction, syscall, option or allowance is added.

## Elevation: `deploy-rollback`

`td-authd/src/rollback.rs` and `td-authd/src/elevation.rs` are safe std
consumers on the private channel's request `1d`; neither touches the raw
modules or receives a descriptor. `elevation.rs` opens `/etc` and the
principal table read-only through std with fixed `O_NOFOLLOW`,
`O_NONBLOCK` and `O_DIRECTORY` flags, and creates, writes and spawns
nothing. `rollback.rs` holds `/run/td-volume/td` open as a directory
through the shared `login_tier.rs` reader, reads two selector links
through it with safe std, and joins the confinement-pinned fixed child
argv roster with one spawn: `/bin/td-boot on-volume rollback
/run/td-update CURRENT PREVIOUS`, an empty environment, cwd `/`, null
stdin and stdout and inherited stderr, the operands the two IDs root
read and the person approved. Confinement tests pin both sources, the
argv, the second selector read and the absence of any other process,
descriptor or write API. No instruction, syscall, option or allowance is
added.

## Elevation: `set-hostname`

`td-authd/src/set_hostname.rs` is a further safe consumer of the
`secret_sys.rs` transport, on the intake `/run/td-authd/1000/hostname`
and the private channel's requests `1e` and `1f`. Its root receiver
binds through `deployment.rs`'s `bind_intake`; it and its human client
use the fixed peer-UID query, and every request fragment uses the
credentials/pidfd receive and liveness wrappers. It refuses all received
SCM_RIGHTS owners, closing them by drop, and sends none; its replies are
single bytes written through safe std. `td-authd/src/backoff.rs` opens
its directory and file read-only through std with fixed `O_NOFOLLOW`,
`O_NONBLOCK` and `O_DIRECTORY` flags. When the directory is missing it
creates it with std's `DirBuilder`, mode 0700, beneath a parent it has
checked by path, then sets mode 0700 again with std's path-based
`set_permissions`. Otherwise both write files only through
`td-firstboot/src/saved.rs`, compiled by `#[path]`: safe std's removal
of a leftover temporary, create-new temporary, permissions, sync and
rename, with no owner change. The time-setting extension additionally
starts only the fixed `/bin/td-time` helper through the bounded
Inspection launcher after matching consent; its typed operands are the
shared time codec's action and canonical value. The shared settings
intake itself never calls `sethostname` or writes `/proc/sys/kernel`.
Confinement tests pin the three sources, the socket, greeting and write
paths, the directory creation and its permissions call, the backoff's
write before admission, the order of consume, clear and write, and the
absence of any other process, descriptor or write API. No instruction,
syscall, option or allowance is added.

## Revocation

`td-authd/src/revocation.rs` (`td-authd/DESIGN.md` amendment 7) is a
safe std consumer that touches neither raw module and receives or sends
no descriptor. It reads the cutover record and the boot ID through std
with fixed `O_NOFOLLOW` and `O_NONBLOCK` flags, and `/proc/uptime` and
a leader's `/proc/PID/stat` through std. It writes the record only
through `td-firstboot/src/cutover.rs`, compiled by `#[path]`: std's
lock-file open, `fchown`, permissions and `File::lock`, removal of a
leftover temporary, create-new temporary, sync and rename, and the
record's removal under the same lock. The reboot guard's directory is
walked and held by the shared login-state predicate's `Directory`; the
guard is a std create-new file with `O_NOFOLLOW` through that held
directory, `fchown`, permissions and syncs of it and its directory, and
std's removal. The line's hand-back is std's `symlink_metadata`,
`lchown` and path-based `set_permissions`. Its fixed children,
`/bin/td-firstboot console-login-state`, `/bin/td-svc reboot` and each
control exchange's `/bin/td-svc status|restart greeter`, start
through `inspection.rs`'s bounded launch with an empty environment, cwd
`/` and a socketpair end as stdout, where the other helpers have it as
stdin; the launch reports a failed exit's output to its caller and
bounds the teardown reap in time. Confinement tests pin the source, the
shared file, every argv, path and deadline, and the counts of each write
and process API. No instruction, syscall, option or allowance is added.

## File-grant mount boundary

`td-authd/src/mount_sys.rs` is separate from the channel module shared with
the compositor. It has one function-scoped syscall instruction and one
function-scoped adoption of a freshly returned mount descriptor. On Linux
x86-64, unshare(272) accepts only CLONE_NEWUSER (0x10000000), in the
dedicated root-started namespace helper. open_tree(428) clones one borrowed
directory descriptor with an empty path and exactly OPEN_TREE_CLONE(1),
OPEN_TREE_CLOEXEC(0x80000), and AT_EMPTY_PATH(0x1000). It is nonrecursive.
mount_setattr(442) accepts that detached mount and one borrowed namespace
descriptor. Its fixed 32-byte mount_attr sets MOUNT_ATTR_IDMAP(0x100000),
RDONLY(1), NOSUID(2), NODEV(4), and NOEXEC(8), with zero attr_clr and
propagation; flags are exactly AT_EMPTY_PATH. move_mount(429) publishes
through borrowed source and destination descriptors, two empty paths, and
exactly MOVE_MOUNT_F_EMPTY_PATH(4)|MOVE_MOUNT_T_EMPTY_PATH(0x40).

The writable profile admits exactly MOUNT_ATTR_IDMAP|NOSUID|NODEV|NOEXEC
(0x10000e), with the same zero clear and propagation fields. It does not
clear an inherited read-only attribute; a resulting read-only view fails
the required writable-view check. Two executable profiles are the same
words without NOEXEC: MOUNT_ATTR_IDMAP|RDONLY|NOSUID|NODEV (0x100007) and
MOUNT_ATTR_IDMAP|NOSUID|NODEV (0x100006), with the same zero clear and
propagation fields, so they add no execution a source's own mount
forbids. The one public wrapper takes a four-valued access
(`ViewAccess::ReadOnly`, `Writable`, `ReadOnlyExecutable` or
`WritableExecutable`) that selects one of these four fixed words; no
caller supplies a flags word, and no profile clears an attribute. The
grant-view consumer selects an executable word only for a sandbox's or
workspace's ledger account, by the account's kind (`executable_views`),
never by a table row, a request or a caller; an application account's
views stay noexec, and no row is an exec grant. A source whose own
mount is noexec gets no executable view at all, since the view would
inherit noexec. The shared namespace helper may map human UID/GID 1000
to portal UID/GID 991 for the portal's read-only Downloads and home
views, including the empty directory covers on the latter, or to
an application account in the ledger's application range, or a
sandbox's or workspace's account in its sandbox and workspace range, for
that account's grant views, which root publishes at its launch from the
root-only workload grant table, or for a workspace's account from the
plans of its running instances, which root admitted by the same path
validator (td-authd/DESIGN.md, "Workload grant table", "Workspace launch
intake", "Workspace instances"). It may also map a handler's UID/GID,
Firefox's or, once the image declares it, td-pdf-view's (`pdf`), to
portal UID/GID 991 for the portal's writable handoff view of that
application's private `Opened` directory, the only uses of the writable
profile with a portal destination. Mapping, publication and release are
root-only. The same instruction and
adoption sites serve all four mount profiles.

The wrappers accept neither paths nor flags. Safe std owns all descriptors
and closes the detached mount on failure. No descriptor from this boundary
is received over D-Bus or the attention channel. The portal consumer
selects the fixed human Downloads source and read-only portal destination,
only while Firefox holds the Downloads grant. It also prepares the
primary human's read-only home view with the same fixed attributes.
It places read-only clones of a fixed empty directory on dot-directories
opened through that staged home. The same descriptor-only move moves
the complete tree between private staging and its fixed destination
and removes covers to a fixed private unmount point. The grant-view consumer
selects a source only from a root-only table row or a running workspace
instance's plan entry held in root's memory, validated by the one shared
path validator (for a workspace's account, or td-agent's own trees in
their exact shapes, `validate_view`), opened below the human home
without following links and on the home's own mount, and a destination
only below `/var/lib/td/grant-views/UID`, a root-owned tree outside
every workload-writable home; the handoff consumer selects only a
fixed handler table's `Opened` directories and their fixed portal
destinations. No
consumer provides a general mount operation or accepts a path from an
application.
