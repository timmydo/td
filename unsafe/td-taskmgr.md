# `td-taskmgr` — descriptor-bound process signals

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

`signal_sys.rs` carries exactly one x86-64 Linux syscall instruction:
`pidfd_send_signal` (424). Its private wrapper accepts a borrowed live
`File` retained from a procfs process-directory open and a closed `Signal`
enum. Signal numbers 1 through 31 are resolved only in this platform
adapter; a distinct fixed self-probe uses signal zero. The `siginfo`
argument is null and flags are zero, giving process-directed ordinary
signal semantics without queued payloads. Neither a PID nor an arbitrary
number, flag, pointer or descriptor integer is an accepted caller input.
The kernel checks descriptor kind, lifetime and caller permission.

The paired desktop also accepts physical Super+Shift+Q on the focused
public client. For a native application td-authd executes the fixed
td-taskmgr peer-stop operation through td-login as the human. This second
call to the signal adapter accepts only SIGKILL. The helper
opens the named process directory, compares its inode to the one pinned
by the requester, checks caller and target UIDs match and are non-root,
and rejects itself and namespace init before sending on that descriptor.
The kernel enforces the human account's signal permission at delivery.

For a selected sandbox process or its observed subtree, the paired
authority retains the procfs identities and binds one trusted approval
to that exact set. td-login starts the fixed td-taskmgr delivery helper
in the host PID namespace with the target workload's credentials.
The third signal call accepts only a named signal. Each helper inherits
one retained process directory as standard input. It checks the workload
UID and nested namespace protection and delivers on that same
descriptor. Kernel permission checks apply after the credential drop.
Crash, cancellation and a stale identity never retry a signal.

`action_linux` is the sole production caller. Its startup probe retains
its own procfs directory, validates stat/status against the caller PID and
requires one NStgid value, proving the procfs PID view is the caller's
own under the kernel's procfs contract. Missing or inconsistent fields
refuse controls while monitoring remains available. It probes that same
descriptor with signal zero; no user-selected target is probed as an
implicit action. Selected-only preparation opens its numeric directory
once. Subtree preparation scans numeric directories, then reopens each
listed member and verifies its identity and parent against the scan before
retaining it. Both read bounded confirmation details through the retained
directory. Descriptor-relative
reads use `/proc/self/fd/FD/NAME`, with NAME chosen from fixed components;
std owns all opens, reads and closes. A prepared member is never reopened
by PID at delivery, and no numeric kill fallback exists. A stale procfs
descriptor cannot retarget PID reuse. A start-time key alone is not authority:
the confirmation authorizes the presently pinned instance.

The independent action worker retains every member descriptor from
preparation through confirmation and delivery. One request is outstanding,
with a bounded typed handoff to the UI; fresh scan and confirmation limits
are specified in `td-taskmgr/DESIGN.md`. Cancel, geometry change, physical
focus loss and close retire pending consent and any remaining confirmed
delivery; cancellation is checked between reads and sends. Already sent
signals are not undone, and closing never joins a stalled filesystem
operation. The manager and any observed namespace-init member (an NStgid
value of 1) are protected; a subtree containing either is refused as a
whole. Every send reports its own result under existing credentials,
without retry, elevation, process-group delivery, namespace changes or
descriptor adoption.

The crate root denies unsafe code. One function-scoped allowance contains
the one instruction; there is no pointer dereference, mapping, FFI, signal
handler or raw ownership conversion. Unsupported architectures fail at
compile time rather than inheriting x86 register or signal-number choices.
Confinement tests pin the complete raw source, fixed syscall/argument
mapping, allowance and instruction counts, closed module inventory and
production callers. Kernel tests use only child processes the fixture owns.
Any additional syscall, raw caller, signal value, flags, queued information,
allowance or authority channel amends this section and the component design.
