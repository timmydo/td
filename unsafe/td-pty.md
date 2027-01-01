# `td-pty` — the PTY device, its child's session and the foreground relay

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

td-pty's `sys.rs` carries exactly FOUR x86-64 Linux syscalls through one
function-scoped instruction: `ioctl` (16) pinned to five PTY requests and
two termios requests, `setsid` (112) for a PTY child that leads a
session, and `rt_sigprocmask` (14) and `rt_sigtimedwait` (128) for the
foreground relay described below. A second function-scoped allowance
adopts the slave descriptor `TIOCGPTPEER` installs into `OwnedFd`, and a
third installs a PTY child's pre-exec hook. Safe `std` opens the master
and owns every read, write, thread and close. No raw pointer or descriptor
escapes the private module; the crate root denies `unsafe` and is the
module's only caller. The bounded keyboard queue, terminal context and
title formatter have no raw boundary. The three allowances are the
module's only ones. Other architectures are refused at compile time.
The crate depends on nothing but `std`.

The PTY is a crate of its own, apart from the toolkit
(`unsafe/td-ui.md`), so that a program running a child on a terminal or
a test needing a real one does not stage the UI toolkit for it. td-term,
td-mux, td-sandbox, td-vmm-viewer and td-mail-backup depend on td-pty. The PTY tests of
td-init, td-sh, td-ssh and td-util use it as a dev-dependency. The
shipped td-sh compiles only `context.rs` and `title.rs` by path, and
td-ssh only `title.rs`. Neither takes this crate's device or session code.
A consumer inherits the device through `Pty` and `window_size`, its
child's session through `spawn` with `ChildCommand::leads_session`, and
the relay through `RelayTerminal`, and nothing else; one that needs a
raw surface of its own gets its own roster entry. td-term, td-mux,
td-sandbox, td-vmm-viewer and td-mail-backup forbid `unsafe`.

The ioctl callers are `Pty` and `window_size`, one wrapper
per request and the request never a parameter: `unlock_pty` passes
`TIOCSPTLCK` (0x40045431) a pointer to a zero `i32` on its own frame;
`pty_peer` passes `TIOCGPTPEER` (0x5441) the immediate flags
`O_RDWR | O_NOCTTY | O_CLOEXEC` (0o2000402) and adopts the new slave
descriptor the kernel installs, once, at the module's adoption site;
`set_window_size` passes `TIOCSWINSZ` (0x5414) a pointer to four
`u16` words on the caller's frame in the kernel's `struct winsize`
order, and `window_size` passes `TIOCGWINSZ` (0x5413) a pointer to four
zeroed words it then reads. Each wrapper borrows a safe `File`; the
master is opened by safe `std` with `O_NOCTTY` from `/dev/ptmx`, so this
process never acquires the terminal. `Pty::open` names no path, and
`window_size` borrows a duplicate `std` made of whatever descriptor its
caller lends; `TIOCGWINSZ` only reads, and a non-terminal answers
`ENOTTY`. `Pty::resize` reads every published size back
through `TIOCGWINSZ` before it is trusted. No device request changes
termios (only the relay does, below, on this process's own terminal),
and this process never takes a controlling terminal or a session. The
slave is never looked up by `/dev/pts` name.

The session callers are `spawn`'s, for a `ChildCommand` whose
`leads_session` is set: `lead_session` installs, through the module's
third allowance, one pre-exec hook on the safe `Command` that already
carries the slave on its three standard streams. `std` runs it in the
forked child after that redirection and before exec; it issues `setsid`
(112) with no arguments and then `ioctl` with `TIOCSCTTY` (0x540e) and
argument zero on descriptor zero, never stealing a terminal another
session holds. Those are two raw syscalls through the one instruction:
nothing that allocates, locks or touches shared state, which is what a
pre-exec hook may run. Either error is reported through `std`'s spawn
error, so no child starts without the session it asked for. A child
without `leads_session` gets no hook and leads no session, leaving the
slave unowned for a program that claims a terminal in its own session.

Confinement tests pin the complete raw source fingerprint, the syscall and
request values, the peer flags and the relay signal set, the three
function-only allowances, the single instruction and adoption sites, that
`ioctl` is named at exactly its seven wrappers, each request constant at
its definition and its one use, `setsid` and the pre-exec hook each at
one site, that the raw module is private and has no public item, and
that the crate root is its only caller. Each device and session wrapper
and each of the relay's signal wrappers has one site there. Reading the
termios has three, two in `RelayTerminal::enter` and one in `hold`, and
setting it has three, in `enter`, `hold` and `restore`. Each site is
pinned. The installer is called only under `leads_session`,
the master is opened with `O_NOCTTY`, and every published size is read
back. The tests also pin that the source is exactly the crate root, the
queue, the context and title formatters and the raw module. The only
`sys` in `context.rs` is in the procfs hostname path. The tests also
pin that the manifest and lock name no dependency. Kernel tests
exercise a real PTY's unlock, peer, published
and read-back sizes, a child's view of them and of its session with and
without `leads_session`, and the relay's exact restoration of terminal
attributes.

## Foreground terminal relay

The private sys module carries TCGETS=0x5401 and TCSETS=0x5402 over a
borrowed File and exactly 36 bytes of Linux x86-64 kernel termios. The
crate root's `RelayTerminal` is the only caller. It preserves the
original bytes, changes the compiled raw-mode flag masks plus
VTIME/VMIN, and restores the original bytes. `hold` compares the terminal's
bytes with those read back on entry and sets these again. No arbitrary request,
descriptor adoption or FFI is added.

Two syscalls serve the relay:
rt_sigprocmask=14 fixes sigsetsize=8 and either SIG_BLOCK=0 with the compiled
HUP/INT/QUIT/TERM/TSTP mask and an old-mask pointer, or SIG_SETMASK=2 with that
saved mask and no output; rt_sigtimedwait=128 fixes the same compiled mask,
null siginfo, zero two-i64 timeout and sigsetsize=8. EAGAIN/EINTR report no
pending request. The API exposes no caller-selected signal set or handler.
The thread-bound guard attempts terminal restoration before mask restoration,
even when the first operation fails; neither Send nor Sync is implemented.
They add no allowance, instruction or adoption site. The raw-source
fingerprint and inventory pin both wrappers and their sole caller, the
crate root's `RelayTerminal`. td-mux, td-sandbox, td-vmm-viewer and td-mail-backup
consume the relay through td-pty only.

No mmap, ioctl beyond the five PTY and two termios requests, session call
beyond the child's pre-exec hook, signal set beyond the compiled relay
mask, descriptor adoption beyond the slave, close syscall or credential
call is authorized here. A fifth syscall, eighth ioctl request, another
caller, or additional allowance amends this section and
`td-pty/DESIGN.md` in the same landing.
