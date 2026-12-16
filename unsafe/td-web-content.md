# td-web-content

This browser dependency has three function-scoped
allowances in private `src/sys.rs`. Its only caller is the crate
root. The root denies unsafe code and the crate requires x86-64
Linux with 64-bit pointers. See [the launch and filter
contract](../td-web-content/DESIGN.md). The browser's web allowlist
admits these operations for launch and termination. The child's
stacked filter retains just the read and write of this surface.

The first allowance is one `syscall` instruction. Its eight syscall
numbers are closed. It passes the first four arguments in rdi,
rsi, rdx and r10, zeros r8 for prctl's fifth argument and declares
the rax result and rcx/r11 clobbers. No operation uses a sixth
argument or retains pointers. Negative results become immediate
errno values.

- read (0) on descriptor zero and write (1) on descriptor one
  transfer the exact caller slice length through a mutable or
  shared borrow respectively. The child channel's Reader and
  Writer use these wrappers after confinement. Consuming the
  channel can move them to different threads. Neither can be
  cloned and neither holds a raw handle. The kernel completes
  each transfer before the slice borrow ends.
- prctl (157) selects only PR_SET_DUMPABLE (4) with zero,
  PR_GET_DUMPABLE (3), PR_SET_NO_NEW_PRIVS (38) with one or
  PR_GET_NO_NEW_PRIVS (39). All trailing arguments are zero.
  Parent and child each disable dumping and read back zero. The
  pre-exec hook sets no-new-privileges and the child checks it.
- close_range (436) marks 3 through u32::MAX with exactly
  CLOSE_RANGE_CLOEXEC (4) in the pre-exec hook.
- prlimit64 (302) names process zero, RLIMIT_AS (9) only. Reads
  use a null new limit and writable stack pair of u64. The sole
  write, before exec, passes the stack pair of equal soft and hard
  bounds and a null old limit. The child verifies both.
- seccomp (317) installs one filter with operation 1 and flags
  zero. A repr(C) u16 length and pointer refer to the fixed
  instruction array on the installing thread's stack. Each
  instruction is a repr(C) u16, u8, u8 and u32. Both objects are
  live until the syscall returns. The child is single-threaded.
- pidfd_open (434) takes the std Child's pid and flags zero.
  pidfd_send_signal (424) takes only the resulting confirmed
  descriptor, SIGKILL (9), null siginfo and flags zero. Only
  the caller's completed handshake converts a ticket into a
  signal-capable descriptor. No numeric pid signal exists.

The second allowance installs a pre-exec hook on the one private
Command. It only marks descriptors, reads and writes limits and
sets no-new-privileges using direct calls on stack data, without
allocation or locks. Standard-library spawn reports failure before
the endpoint can be used. The third adopts the fresh nonnegative
pidfd_open result once into OwnedFd. No raw descriptor or pointer
crosses the crate boundary. Standard library types own the pair,
parent I/O, timeouts, waits and descriptor closure. Only the
parent can configure the child endpoint's read and write timeouts, before
exec. No socket option call runs under the child filter.

Confinement tests pin the entire source inventory and fingerprints
including the only caller, the three allowance sites and the
instruction, hook and adoption counts, the exact calls and their
request values. The filter interpreter and
real process tests are described in the component design. Any new
call, permission, caller or allowance amends this record, UNSAFE.md
and that design together.
