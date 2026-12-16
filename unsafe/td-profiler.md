# `td-profiler` — continuous system observation

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The profiler carries exactly THIRTEEN syscalls through one x86-64 `syscall6`
instruction: `perf_event_open(2)`, `mmap(2)`, `munmap(2)`, `ioctl(2)`,
`close(2)`, `clock_gettime(2)`, `setgroups(2)`, `setgid(2)`, `setuid(2)`,
`socket(2)`, `bind(2)`, `recvfrom(2)` and `poll(2)`.
One module-level allowance covers that instruction, atomic acquire/release
accesses to the kernel-owned perf ring head and tail, bounded metadata-header
reads used to validate the data offset and size, and the bounded copy from the
data mapping after the acquired head. `Ring` owns the mapping, checks the
kernel-returned data offset and power-of-two size against the exact mapped
extent, refuses an overrun or malformed record, copies bytes before they leave
the module, advances `data_tail` with the acquire/release ordering the ABI
requires, and unmaps on drop. No raw pointer reaches collection or reporting
code.

`perf_event_open` receives one of two compiled 128-byte attribute layouts. The
metadata event is `PERF_COUNT_SW_DUMMY` and pins mmap, mmap2, comm+exec, task,
`sample_id_all`, `use_clockid`, and the identifier/TID/time/CPU trailer. The raw
schema accepts context-switch records for forward compatibility, but this
layout does not request them until off-CPU attribution is modeled. The sampling
event is `PERF_COUNT_SW_CPU_CLOCK`, frequency mode, the same clock and identity
fields plus IP and callchain, and excludes kernel and hypervisor execution.
Both are system-wide for one compiled CPU number, with pid and group fd -1 and
only `PERF_FLAG_FD_CLOEXEC`; the caller supplies the rate but no event type,
sample layout, flags word, pid, or group.

The `ioctl` entry point is private to this module and is reached with exactly
four pinned requests: `PERF_EVENT_IOC_ENABLE`, `PERF_EVENT_IOC_DISABLE`,
`PERF_EVENT_IOC_SET_OUTPUT`, and `PERF_EVENT_IOC_ID`. SET_OUTPUT redirects the
CPU-clock event into that CPU's metadata ring; ID writes one live `u64`; enable
and disable take argument zero. `mmap` is exactly shared read/write over the
metadata descriptor at offset zero for one metadata page plus a power-of-two
data page count. `munmap` receives only the owned pair. `close` receives only
the event descriptors and the kernel-notification socket created by this module.

`UeventSocket` owns that socket without exposing its descriptor. Creation is
pinned to AF_NETLINK (16), SOCK_DGRAM|SOCK_CLOEXEC|SOCK_NONBLOCK (0x80802),
and NETLINK_KOBJECT_UEVENT (15). Bind takes the owned descriptor and a
12-byte sockaddr_nl with family 16, zero pad and port, and multicast group 1.
Receive takes only that owned descriptor and a borrowed writable byte slice,
with MSG_DONTWAIT|MSG_TRUNC (0x60), a live 12-byte sender address and a
four-byte in/out length. The returned address must have the expected size
and family. Only sender port zero and group 1 reach the kernel-event parser;
other senders are discarded within the same bounded drain. Zero or oversized
kernel datagrams and every error except EAGAIN/EINTR fail observation.
EAGAIN ends a drain; EINTR consumes an attempt. The object closes on every
setup error and on drop. It never sets NETLINK_NO_ENOBUFS and carries no
send, connect, listen, socket-option, ancillary-data or descriptor-adoption
operation. The safe topology module alone constructs and consumes this
endpoint, with the sequence/loss policy in `td-profiler/DESIGN.md`.
Tests pin all request values, address layout, call counts, close-on-exec
and nonblocking flags, and the absence of an export or control operation.

The wait uses x86-64 `poll` (7) with a writable slice of eight-byte
`repr(C)` entries (i32 fd, i16 events, i16 revents), its length and an
unsigned byte timeout in milliseconds. The stack array holds up to 4,097
entries. The topology socket and each CPU's metadata descriptor stay
borrowed throughout the call. No pointer escapes. Only POLLIN is requested.
Both perf attributes set the watermark bit and 16 KiB wakeup threshold
for the shared ring. Tests pin the call, descriptor selection, layout,
attributes and readiness and hangup behavior.

`clock_gettime` is pinned to `CLOCK_MONOTONIC`, the clock selected in both event
attributes, so startup fences, ring records, and capture coverage share one
domain. The credential calls occur exactly once in the security order
`setgroups(0, NULL)`, `setgid(profiler)`, `setuid(profiler)`, after event setup
and startup inventory and before sampling is enabled. Collection reads
`/proc/self/status` through safe `std` and refuses unless all four uid/gid slots
and the empty supplementary group list agree.

Deliberately absent are ptrace, BPF, network/control sockets, `openat`,
`statx`, caller-supplied ioctl requests, another perf event type, kernel
samples, and a signal handler. Ordinary capture files, `/proc` and
`/sys` reads, fsync, and atomic rename use safe `std`. A fourteenth
syscall, a fifth ioctl request, another socket family/protocol/group or
receive flag, another event layout, a second scoped unsafe allowance, or
any pointer escape from `sys.rs` is an amendment here and in
`td-profiler/DESIGN.md`.
