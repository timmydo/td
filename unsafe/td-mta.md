# `td-mta` — termination signals and the PostgreSQL client

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The library forbids `unsafe_code`. Mail uses the bounded borrowed-socket
waits recorded in [td-transport](td-transport.md). PostgreSQL connections
do not use this readiness path.

The binary denies unsafe code, with one
function-scoped allowance in `signal_sys.rs`.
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

Serve calls block once, after it read its files and before it starts the
first thread, so every thread inherits the mask. The one-command binary exits
after serve; the mask stays blocked through teardown and is not restored. The
main thread then does nothing but poll `requested` every tenth of a second
until the work has ended, and asks the work to stop when it hears a signal or
can no longer hear one. A visit to the store under way may delay the end by
its ten seconds, a step with the certificate authority by its 100.
Preparation retains inherited signal behavior. The blocked signals request
stop even with inherited SIG_IGN; no disposition is rewritten. Only
process-directed SIGINT/SIGTERM are this control interface. A thread-directed
request can remain pending on a different thread; it is not a supported stop
mechanism. SIGKILL remains abrupt. Source confinement pins the complete raw
module, allowance/instruction counts, import and caller inventory. Both
architectures require execution qualification.

Filesystem operations use safe std APIs under STORAGE.md's stable-path
contract. The separate test executable retains the surface
`unsafe/td-mta-allocation-probe.md` records.

The PostgreSQL client is the local `td-postgres`, which forbids
`unsafe`; td-mta's adapters over it add no unsafe, FFI, scoped allowance
or syscall. They retain the bounded I/O and authentication boundary in
td-mta/POSTGRES.md.
