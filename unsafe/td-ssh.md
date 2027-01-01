# `td-ssh` — a reduced SSH client and server

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The local key tool also uses td-editor's shared `td_fs::rename_entry`
(`unsafe/td-editor.md`) to publish a complete signature under an
exclusively claimed destination. Both directory descriptors stay open
across the no-replace rename.

The client compiles the window title formatter `td-pty/src/title.rs`
by path under `forbid(unsafe_code)`. The PTY crate and its device and
session operations are a dev-dependency for the loopback tests alone.
The confinement tests pin that split.

The primitives are `td-primitives`, whose `unsafe` is recorded in
`unsafe/td-primitives.md` and is for CPU instructions alone. The
`td-ssh` library and its binaries deny it, with two
function-scoped allowances in `src/sys.rs`: one around one private syscall
instruction, one around one `pre_exec` hook.

The instruction reaches:

| Syscall | Pinned to | Used by |
|---|---|---|
| `ioctl(16)` | `TCGETS`, `TCSETS`, `TIOCGWINSZ` on a borrowed descriptor | the client's raw mode, an unechoed prompt, the window size |
| | `TIOCSWINSZ`, `TIOCSPTLCK`, `TIOCGPTN` on a borrowed PTY | the session's terminal |
| | `TIOCSCTTY` on stdin, in the hook only | an account child's controlling terminal |
| `setsid(112)` | no arguments, in the hook only | an account child's session |
| `setgroups(116)`, `setgid(106)`, `setuid(105)` | one call site each, reached only from `server/credentials.rs`, in that order, followed by a readback of `/proc/self/status` | the switch to the `sshd` account or the logged-in account, in the jail, the session and the key reader |
| `prctl(157)` | `PR_SET_NO_NEW_PRIVS` with 1, `PR_SET_DUMPABLE` with 0 | the jail; the session and the key reader |
| `seccomp(317)` | `SECCOMP_SET_MODE_FILTER`, no flags, a program built in `server/jail.rs` | the jail |
| `umask(95)` | `0o077` to read the inherited mask, then that mask with `0o022` added, so it can only tighten | the listener at its start, which every stage and account process inherits |

Each wrapper takes a borrowed descriptor and passes a live object of the
kernel's layout (a size test holds the terminal structures), so a caller selects
no request, pointer or raw descriptor, and there is no mapping, adoption or FFI.
The instruction zeroes the argument registers it does not use, which `prctl`
requires, and accounts for rcx and r11. The hook runs in the forked child before
exec and makes only raw syscalls: no allocation, lock or shared state. Between
the server's stages there is no hook and no descriptor passing: each is a fresh
exec of `/proc/self/exe` with `Command` stdio. `chroot` is safe std.

`td-ssh/tests/confinement.rs` pins that this file alone holds `unsafe`; the
counts of blocks, allowances, instructions and hooks; each syscall number and
request value; every ioctl and prctl call site; each fixed call's exact
arguments and its count, `PR_SET_DUMPABLE`'s 0 and `seccomp`'s flags among them;
that `setsid` and `TIOCSCTTY` occur only inside the hook; the caller inventory
of every server wrapper, as identifiers, so an import cannot hide one; that no
server stage calls `Command`'s `uid`, `gid` or `groups`; the credential switch's
order and readback, and the key reader's; the jail's order; the seccomp
allowlist as its literal numbers; that the stages use no hook and no descriptor
passing; and that the pre-auth worker names no key or socket type.
`td-ssh/tests/server.rs` reads a running worker's and signer's `/proc` status to
see the filter really installed. Any additional syscall, request, caller or
allowance amends this section and `td-ssh/DESIGN.md` in the same landing.
