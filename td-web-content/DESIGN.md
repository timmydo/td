# td-web content process launcher

The Linux x86-64 launcher is a target dependency of td-web.
See [the raw boundary](../unsafe/td-web-content.md) for every
direct syscall and [the jail](../applications/jail.md) for the
outer web allowlist and probes. The embedding owns site selection,
message validation, scheduling and aggregate resource accounting
(td-js/DESIGN.md, “Process model”).

## Launch

Use this only from a trusted executable that calls `enter` first
in main, before any threads. The executable, loader and procfs
are trusted. The embedding owns its children exclusively and must
keep the process non-dumpable after spawn. It must leave the
standard streams to this protocol in the child. The private role
is a dispatch convention. All authority in either direction comes
from the fresh connected stream. No script or page-controlled input
is processed until the child completes setup.

`Process::spawn` disables dumping for the parent, even on subsequent
launch failure. It re-execs /proc/self/exe with a constant argv,
empty environment and / as the working directory. Standard streams
all refer to the child endpoint of a private Unix stream pair. After
stdio setup the pre-exec hook marks every higher descriptor
close-on-exec including any inherited without that flag, leaving
the standard library's spawn error pipe usable until exec. It sets
both address-space limits to the lower of 512 MiB and the inherited
soft limit, then sets no-new-privileges. This startup uses std's
fixed command, process, procfs and stream operations. No request
length controls a launch allocation.

A private role or verb requires both, exactly two arguments and no
environment. The child reads back the limits and no-new-privileges,
checks a single task, exactly three descriptors all identifying
the same socket, and the ordinary zero personality to exclude
implicit execute permission. It disables dumping and reads that
back, then installs a computation-only seccomp filter on this sole
thread. Threads created afterward inherit it. Any failure exits
before the callback. The callback owns a `Channel` with unbuffered
reads and writes on descriptors 0 and 1 and returns the process
exit code.

## Control thread

`Process::spawn` leaves the child channel blocking. The alternative
`Process::spawn_with_poll` takes a positive read interval up to one
second for the control thread (td-js/DESIGN.md, “Bounded work”).
The parent sets a receive timeout on the child's endpoint before
launch. It affects neither direction of the parent's stream nor
the child's writes. Startup retries timeouts on its two one-byte
reads so a short interval cannot race the handshake. The parent
owns the handshake timeout and shuts down the pair on failure.

`Process::spawn_with_timeouts` sets the same read interval and a
positive write interval up to 30 seconds on the child endpoint.
The child writes only its eight ready bytes before authorization,
to an empty stream. A timed write can return a short count or time
out. Keep the unwritten suffix, check the deadline and cancellation,
and resume with `write`. Retrying a whole frame risks duplicating
its prefix. The parent sets its own intervals with `set_timeout`.

`Channel::split` consumes the channel and hands out one `Reader`
and one `Writer`. They can move to different threads. Splitting
creates no descriptors, and dropping either half leaves the
socket open. The reader owns frame assembly. Use `read` and retain
any received prefix across WouldBlock or TimedOut. Retrying
`read_exact` on a whole frame could discard a partial message.
Check cancellation and elapsed time on progress too. Socket timeouts
bound individual waits subject to kernel rounding and scheduling.
If both threads write, serialize each whole message through one
writer. The embedding owns the queue and the EOF exit policy.

## Lifetime

After spawn the parent opens a process descriptor. Only then does
it write the challenge byte. The trusted child can send the exact
ready word only after confinement and after receiving this byte.
Thus a child gone before pidfd_open could never have queued a
successful answer, even if its numerical pid had been reused.
The parent waits up to five seconds per handshake read. It clears
the timeout and sends a final byte authorizing the callback.
On failure it shuts down the pair and waits for trusted startup to
exit without a signal. This assumes setup progresses through exec
and its local checks. A stopped process or a blocked kernel call can
delay that wait.

The parent `Process` offers blocking reads and writes and optional
per-operation timeouts. An embedding must separately bound message
sizes and elapsed time across operations. On finish or drop the
parent shuts down the pair and polls for exit. After one second it
requests SIGKILL through the confirmed process descriptor only and
waits for exit. The grace period bounds polling. It cannot bound
kernel teardown. `finish` reports errors and the exit status.
The caller must leave reaping to this handle. `try_wait` polls for
exit without waiting. A completed child's status remains available
to later polls and to `finish`. The child callback
owns observing EOF and ending all work if the parent disappears.

## Computation filter

The exact native x86-64 program in `src/filter.rs` kills for a
different architecture or x32 entry and returns ENOSYS on all
unlisted calls, including clone3 and the -1 probe. ENOSYS permits
glibc's thread startup to use its checked clone fallback.

- Only read on 0 and write on 1. Descriptor 2 cannot write.
- mmap only private anonymous, mprotect, both without PROT_EXEC.
  Require zero upper words on protection and mapping flags.
  Also brk, munmap, madvise and futex.
- clock_gettime and clock_nanosleep only for realtime or monotonic.
  Also nanosleep and getrandom.
- clone only with exactly 0x003d0f00 across both words, sharing
  VM, files, filesystem state, signal handlers, thread group and
  SysV semaphore adjustments, with TLS, parent-settid and
  child-cleartid. Thread startup and teardown also use rseq,
  set_robust_list, rt_sigaction, rt_sigprocmask and sigaltstack.
- tgkill only with this process's thread group ID, rt_sigreturn,
  exit and exit_group.

No path, network, descriptor transfer, process creation, exec,
prctl, seccomp or resource-limit operation remains. The outer application jail
also applies, so only calls allowed by both programs can succeed.
In particular the libc sleep path uses clock_nanosleep and the
outer program refuses plain nanosleep. The outer jail supplies
aggregate task and memory limits.

The suite interprets the emitted program over syscall numbers and
argument cases, pins the source and runs a real child. It checks
argument and environment refusals, memory exhaustion, refusal of
files, socket pairs and stderr on the initial and a new thread,
a clean EOF, a held child killed through its descriptor while a
sibling remains alive, and the grace period on drop. A confined
reader thread waits through a timeout in the middle of a frame
while the other thread acknowledges the timeout to the parent.
The test completes the frame and checks the prefix survived.
Another transfers four MiB from the child through repeated reader
stalls and checks the complete byte sequence and a write timeout.
