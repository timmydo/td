# `td-mta` — termination signals and the PostgreSQL client

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The library denies `unsafe_code`. Its single function-scoped exception,
`readiness_sys::ppoll`, invokes Linux `ppoll` (271 on x86-64, 73 on
aarch64). Each eight-byte C-layout pollfd holds a transparent
`BorrowedFd` and two 16-bit event fields. HTTPS and direct SMTP each admit
at most 113 entries: one private Unix wake receiver, up to 16 listeners
and up to 96 connected sockets, 64 ordinary HTTPS connections and 32 event
streams; SMTP uses at most 64 of them. SMTP borrows TCP sockets. HTTPS also
admits Unix sockets. The ACME HTTP-01 responder borrows a private stop
receiver, at most one listener and up to eight connected sockets.
Each td-https accept worker borrows one private Unix receiver and the
shared listener with a one-second timeout. Both use TCP for direct
traffic and Unix sockets behind the router. Each router accept worker
borrows a private receiver and a TCP listener. During relay its wait
set has a private receiver, at most one TCP stream and at most one
Unix stream. TLS and router prefix I/O use the existing single-socket
transport wait for read or write
readiness in slices of at most 250 ms.
Only connected sockets can request writable
readiness. The single-socket transport wait passes one connected TCP
or Unix socket and no wake receiver. A PostgreSQL connection does not use
`ppoll`.
All descriptors remain borrowed through the call. The syscall receives
the length of the initialized slice and a mutable two-i64 timespec. Its
signal mask is null and the mask size argument is eight. The kernel
sets revents and may update the timeout before returning. The caller
recomputes the remaining monotonic deadline after EINTR, treats a
hangup or error as readiness and rejects POLLNVAL. Confinement checks
pin the boundary, its callers and the private wake sources.

The binary denies unsafe code, with one
function-scoped allowance in `signal_sys.rs` and two in `listener_sys.rs`.
The signal module's private four-argument entry has one instruction per
supported architecture: x86-64 `syscall`
and aarch64 `svc 0`, selected at compile time. Other platforms refuse to
compile. The signal module has no FFI, pointer dereference, descriptor
adoption or handler. Its only two safe callers supply fixed operations:

- `block`: `rt_sigprocmask` (x86-64 14, aarch64 135), SIG_BLOCK (0), a
  pointer to the eight-byte mask containing SIGINT (2) and SIGTERM (15),
  null old-mask output, and kernel sigset size 8.
- `requested`: `rt_sigtimedwait` (128, 137), that same mask, null siginfo
  output, a live sixteen-byte `[i64; 2]` zero timeout, and sigset size 8.
  It consumes at most one request, maps EAGAIN/EINTR to no request, and
  refuses other unexpected returns. Neither call retains its input pointers.

Serve calls block after cold configuration/storage setup, immediately
before control binding and any worker creation; workers inherit the
mask. The one-command binary exits after serve, so the mask remains
blocked through teardown and is not restored. Main checks pending
requests after control binding; the control worker polls on each turn,
even during listener resource-pressure backoff, and sets the orderly
stop flag. Its local two-second exchange can delay signal observation.
Cold startup retains inherited signal behavior. Blocking native storage
I/O during serving retains its interruption limits. The blocked signals
request stop even with inherited SIG_IGN; no disposition is rewritten.
Only process-directed SIGINT/SIGTERM are this control interface. A
thread-directed request can remain pending on a different thread; it is
not a supported stop mechanism. SIGKILL remains abrupt. Source
confinement pins the complete raw module, allowance/instruction counts,
import and caller inventory. Real child-process tests exercise both
signals and cleanup; `unsafe/td-mta-termination-sender.md` records their
separate signal sender. Both architectures require execution
qualification.

The separate Rust deployment controller imports this signal module for
its root supervisor. It blocks both signals after acquiring the activation
lock and before spawning workers. Its command loop latches a stop request
and enters the cutover recovery path. Child commands reset both
signals through GNU env so PostgreSQL utilities retain normal shutdown
behavior.

Service-credential clock transfer in the deployment controller uses one
function-scoped allowance in `isolation_path_sys.rs`. Its sole FFI entry
is Linux libc `openat` with a borrowed directory descriptor, one checked
1–255 byte component in a NUL-terminated 256-byte stack buffer, and
`O_PATH | O_NOFOLLOW | O_CLOEXEC`. Ancestor opens also set `O_DIRECTORY`.
The leaf name is fixed to `queue-clock`. The caller supplies no flags or
creation mode. A successful return transfers one new descriptor to a Rust
`File`. The kernel retains no pointer. This allows a search-only parent
and pins the leaf inode before any data read, including with static musl,
where `OpenOptions::custom_flags` masks `O_PATH` as an access-mode bit.
The confinement test pins the entire module and its callers.

The native ACME command uses the same fixed signal operations: it blocks
before binding HTTP-01 and creating its sole responder worker, then polls
between bounded issuance turns and during scheduled waits. A network turn
may delay shutdown by its 100-second cap plus bounded database operations.
The mail coordinator also polls before starting another certificate-reload
cycle. No additional syscall, mask, pointer shape or unsafe block is added.

The supervised replica-copy command uses those same operations before its first
bounded copy round, polling between rounds and every 100 ms during idle/backoff
waits. A round may delay orderly stop by its 60-second work deadline; blocked
host filesystem or output I/O retains its limits. It retires database
sessions before status publication or waits. Its caller is included in the
source confinement roster; no syscall, mask or pointer shape changes.

The binary's `listener_sys.rs` binds IPv6 sockets with an explicit
IPv6-only policy before exposing a listener. IPv4 uses safe std's
binding path. Its private five-argument instruction admits exactly:

- `socket` (x86-64 41, aarch64 198): AF_INET6 (10), SOCK_STREAM (1) plus
  SOCK_CLOEXEC (0x80000), protocol 0.
- `setsockopt` (54, 208): the newly owned socket, SOL_SOCKET/SO_REUSEADDR
  (1/2) or IPPROTO_IPV6/IPV6_V6ONLY (41/26), a live four-byte signed 1,
  and option length 4. Both options precede bind.
- `bind` (49, 200): that socket and a live 28-byte repr(C) sockaddr_in6,
  family 10, network-order port, sixteen address octets, zero flow and
  scope. Scoped, mapped and nonzero-flow bind values are refused.
- `listen` (50, 201): that socket and backlog 128.

A second function-scoped allowance adopts exactly the successful socket
result into OwnedFd, once. All subsequent errors close it through std;
success transfers ownership into TcpListener. No arbitrary descriptor,
option, syscall number or pointer enters the safe public binding function.
No pointer is dereferenced by owned code or retained by the kernel. The
instruction uses x86-64 syscall or aarch64 svc 0; layout size and the
complete module/caller inventory are pinned by confinement tests. The safe
SMTP and HTTPS adapters additionally read back IPV6_V6ONLY and refuse a
caller-bound dual-stack socket. Ambient sysctl defaults grant no exception.
Native tests bind both wildcard families on the same port, exchange bytes
on each, refuse IPv4 through the IPv6 listener and rebind after use. Both
architectures need their own execution qualification.

Filesystem operations use safe std APIs under STORAGE.md's stable-path
contract. The separate test executables retain the surfaces
`unsafe/td-mta-allocation-probe.md` and
`unsafe/td-mta-termination-sender.md` record.

The PostgreSQL client is the local `td-postgres`, which forbids
`unsafe`; td-mta's adapters over it add no unsafe, FFI, scoped allowance
or syscall. They retain the bounded I/O and authentication boundary in
td-mta/POSTGRES.md.
