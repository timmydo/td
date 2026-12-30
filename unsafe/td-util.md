# `td-util` — the diagnostics multicall

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The `td-util` diagnostics multicall has one `syscall3` instruction in
`src/sys.rs`. The pager issues three value-pinned ioctl requests from
`term.rs`: `TCGETS`/`TCSETS` (0x5401/0x5402) to take a keystroke without
waiting for Enter, and `TIOCGWINSZ` (0x5413) to ask how many rows a page
is. Neither operation is reachable through safe `std`: there is no
stable API for terminal modes at all, and `IsTerminal` answers only
whether a descriptor is a terminal, never how big. Because `ioctl(2)` is
one syscall onto an unbounded space of operations, the number in `rax`
is not the surface — the request in `rsi` is, so all three are pinned by
VALUE and each call site is pinned whole, the same argument that pinned
`LOOP_SET_FD` rather than trusting the name. Deliberately NOT in that
surface: `TIOCSWINSZ` (the setter; nothing td ships has a reason to
resize an operator's terminal), `TCSETSW`/`TCSETSF` (they drain or
discard pending terminal I/O another process may own — a pager has no
business throwing away what someone else wrote), `TIOCSTI` (it injects
input into a terminal, the classic escape from a restricted session),
`TIOCSCTTY` (that is td-init's, for cttyhack), and `isatty`, which
`std::io::IsTerminal` already answers safely. The termios buffer is
OPAQUE BYTES in `sys.rs`; `term.rs` is the only module that knows what a
field means, it never CONSTRUCTS a termios (the kernel's own bytes are
read, two `c_lflag` bits and two `c_cc` slots are patched, and the
untouched original is what `Drop` writes back), and it re-reads the
whole struct and refuses to page unless the kernel agrees: the two flag
bits cleared, `VMIN`/`VTIME` took, and NO OTHER BYTE moved. All three
are load-bearing. `TCSETS` can succeed having applied only part of what
was asked, and a terminal still in canonical mode is indistinguishable
from one whose reader has not typed yet, so that failure presents as a
hung pager rather than as anything about terminal modes; control bytes
that did not take make a command read wait for several keystrokes or
time out and read EOF, which this pager treats as `q`; and the third is
what makes "never constructs a termios" a property rather than a claim,
since a ZEROED buffer passes the other two — a zeroed `c_lflag` has
ICANON and ECHO clear — while `c_cflag = 0` is B0, a hang-up on a serial
console, and `c_oflag = 0` drops ONLCR so every line staircases. The
guard holds a `BorrowedFd`, not a bare `RawFd`: it issues a syscall from
`Drop` on a descriptor it does not own, so the borrow checker is what
stops the terminal being closed — or closed and RECYCLED — before the
restore reaches it. `ISIG` is deliberately left ON, so Ctrl-C still ends
a pager stuck on a huge file. Any additional syscall, request or scoped
allowance amends this section; `td-util/src/main.rs`'s confinement tests
assert the roster and its value-pinned numbers, each request value
and that each is named exactly twice, the whole `asm!` block including
which register each argument lands in (and that `options(nomem)` stays
absent, since two of the three terminal requests have the kernel write through a
pointer), that the crate names the unsafe lint exactly three times, that
`term.rs` is the terminal wrappers' only caller, and that no module names
the syscall module any way but plain `use crate::sys;` — an alias would
give the audited calls a name none of those scans looks for. Two of
those assertions are about an ARGUMENT rather than a call, which is
where this surface's real risk lives: `WINSIZE_LEN` is pinned because
TIOCGWINSZ copies `sizeof(struct winsize)` through the pointer with no
length negotiation, so a shorter buffer is an out-of-bounds kernel write
from code the compiler reads as safe; and `raw()` patching the kernel's
own bytes is pinned because the runtime check that would catch a
constructed termios can only fire against a real terminal, which the
gate has none of.

`term.rs` also serves the `reset` applet, which issues the same
`TCGETS`/`TCSETS` pair and no request of its own. `sane` patches the
kernel's own bytes: `c_iflag`, `c_oflag`, `c_lflag` and every `c_cc` slot
take the values the kernel gives a new terminal, while `c_cflag` (a serial
line's speed and framing), `c_line`, `BRKINT`, `IMAXBEL` and `IUTF8` stay
as found. It refuses unless the whole struct reads back as written, and
puts nothing back on failure, since what it found is what it was asked to
repair. Its tests compare the result with an untouched PTY, opened through
td-pty (`unsafe/td-pty.md`) as a test-only dependency because this roster
has no PTY request.

The touch applet in `fileops.rs` uses the shared `td-fs::touch_path`
wrapper for existing files and directories (see `unsafe/td-editor.md`).
It follows links and requests kernel time, reference time or preservation
for each field. Safe std requires opening the object and cannot request
kernel time. The confinement test pins the call. Only a missing path
without `-c` triggers a nonblocking, non-truncating create with O_NOCTTY.

The tar and gzip publishers reach td-fs wrappers from td-editor's surface
(`unsafe/td-editor.md`). tar checks
the previous and staged regular file with the size-only attribute query.
Both publish a new name with descriptor-bound no-replace rename.
The confinement test pins those call sites. Other file operations use safe
standard-library APIs and the typed wrappers recorded below.

The checksum applets link td-primitives as a library. Its public
digest interface keeps SHA-256's CPU dispatch within the existing
`unsafe/td-primitives.md` boundary. SHA-512 uses portable Rust.

`main.rs` reaches the td-util-model applet algorithms, td-alloc, the
engine's CRC, tar extractor and tar writer, td-inflate, td-regex and process fields by
`#[path = "../../td-regex/src/regex.rs"]`,
`#[path = "../../td-svc-model/src/stat_fields.rs"]`,
`#[path = "../../td-init/src/devt.rs"]`,
`#[path = "../../td-util-model/src/model_archive.rs"]`,
`#[path = "../../td-util-model/src/model_printf.rs"]`,
`#[path = "../../td-util-model/src/model_bytes.rs"]`,
`#[path = "../../td-util-model/src/model_predicate.rs"]`,
`#[path = "../../td-util-model/src/model_glob.rs"]`,
`#[path = "../../td-util-model/src/model_diff.rs"]`,
`#[path = "../../td-util-model/src/model_process.rs"]`,
`#[path = "../../td-util-model/src/model_memory.rs"]`,
`#[path = "../../td-alloc/src/lib.rs"]`,
`#[path = "../../engine/src/crc32.rs"]`,
`#[path = "../../engine/src/tar_extract.rs"]`,
`#[path = "../../engine/src/tar_write.rs"]`,
`#[path = "../../td-inflate/src/deflate.rs"]` and
`#[path = "../../td-inflate/src/gzip.rs"]`. These attributes are the
only decoupling constructs the confinement scan admits, each pinned
verbatim and removed exactly once before the scan refuses the rest,
and the sibling files themselves are scanned for `unsafe` and any
decoupling construct of their own.

The flock applet uses the same instruction for x86-64 flock (73) and
fcntl (72). flock takes an inherited nonnegative descriptor or an opened
lock file and one of LOCK_SH, LOCK_EX or LOCK_UN, optionally LOCK_NB.
The kernel checks the supplied descriptor. No descriptor is adopted.
The command form clears close-on-exec with F_SETFD (2) and argument
zero on its own live lock File, keeps it through the child wait, and
lets descendants inherit the same open file description. Tests pin both
call sites, their selectors and flags, and flock.rs as their only caller.

Only fileops.rs calls the FICLONE ioctl (0x4004_9409). The source
and destination are live file descriptors. The kernel checks access
and filesystem support. No descriptor is adopted.

The system module calls sync (162) with no arguments and syncfs
(306) on one live file descriptor to flush its filesystem.

The system module calls fstatfs (138). Linux writes its x86-64
statfs structure through a pointer into 15 aligned u64 words. The
test pins that size. The file stays owned by the caller.
The system module reads at most 16 MiB of mount information and
64 KiB of descriptor information into checked buffers. Named
available-space queries need only the filesystem call.

The filelist module also uses the same pinned fstatfs wrapper for
filesystem statistics.

The mkfifo and mknod applets in system.rs pass borrowed NUL-terminated
paths to typed wrappers for mknod (133). For pipes the FIFO wrapper pins
S_IFIFO (0o010000) and device zero. Only mknod requests a device node.
Its wrapper accepts a character (0o020000) or block (0o060000) kind
and a 32-bit device number checked by td-init's shared encoder. Both
wrappers admit only nine permission bits. The default mode is 0666
under the inherited mask.

Explicit permissions must survive a restrictive creation mask. Changing
permissions via the name after creation could affect a substituted
file. Each single-threaded applet saves and clears the process mask
with umask (95) just for the creation syscall. A private helper
restores the returned mask before checking the creation result, even
on failure. No other thread or child may run in that interval. Tests
exercise explicit creation only through separate processes. The
confinement tests pin the mask pair, helper body and both call sites.

The system module calls kill (62) with a signed process or group
ID and a checked signal, including zero for a permission check.

Timeout keeps its child in the same job. Unless foreground mode
was requested it checks getpgrp (111) and uses setpgid (109) with
both arguments zero to lead its own group if needed. Only then may
it send to group zero. It also targets the unreaped child directly
in case the command has changed groups. Foreground mode addresses
only the child. A group SIGKILL terminates the monitor too.

The single-threaded applet blocks HUP, INT, QUIT, TERM, CHLD and
the selected group signal before spawn. The monitor keeps the mask through child exit. The sole pre-exec hook restores the child's
inherited mask from a captured u64. It uses only the pinned syscall
and an errno conversion. No heap, lock or handler runs in the hook.
The rt_sigprocmask (14) operations use live aligned u64 sets, with
SIG_BLOCK returning the prior set and SIG_SETMASK taking it back
with a null output. SIG_UNBLOCK after reaping restores only the
inherited state of HUP, INT or TERM before timeout signals itself
to preserve a cancellation status. It cannot unblock an unrelated
pending signal. These calls and rt_sigtimedwait (128) receive the
kernel set size 8 in r10, ignored by all shorter calls.

The wait uses only the fixed five-signal set. Its deadline is null
or a live two-i64 relative timespec. The aligned 128-byte siginfo
receives the kernel reply. A group broadcast from this monitor
is recognized by its PID at byte 16 and never forwarded again.
CHLD prompts a child status check. No descriptor is adopted.
