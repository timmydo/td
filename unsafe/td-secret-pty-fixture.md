# td-secret — test-only PTY fixture

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

`td-secret/src/pty_fixture_sys.rs` is declared only as `#[cfg(test)] mod
pty_fixture_sys;` in td-secret's library, and only `pin_terminal.rs`'s
tests call it, to open real PTYs for the PIN terminal
(`unsafe/td-secret.md`). It has one function-scoped x86-64 syscall
instruction, ioctl(16) with exactly two requests, TIOCSPTLCK(0x40045431)
with a pointer to i32 zero and TIOCGPTPEER(0x5441) with flags
RDWR|NOCTTY|CLOEXEC(0x80102), and one function-scoped adoption of the
peer descriptor TIOCGPTPEER returns. td-pty carries the same two
requests (`unsafe/td-pty.md`); this fixture is a second, test-only copy
of them. td-secret's confinement test pins the instruction, both
requests, the flags, the adoption, both scopes and the test-only
declaration. It is absent from the production binary.

The notebook mail intake is another safe caller of td-authd's
`secret_sys::peer_uid` SO_PEERCRED surface. It compares the accepted Unix
socket's peer UID to the fixed portal UID 991 before reading a frame. It
adds no raw syscall or unsafe block. AppId authentication remains in the
portal's broker query; peer UID is not treated as the mail application ID.

Each installed browser's jail shows each admitted physical FIDO hidraw node and its
sysfs leaf using td-jail's mount boundary while it is plugged in. Stage 1 checks
the report descriptor against td-fido's shared CTAP HID profile, verifies both
bind identities, and holds each opened node until it is out of the jail. The
kernel retains each minor while its open file is held, even after
unplug. td-seatd uses the standard library's descriptor-based ownership
and permissions operations for the reserved browser key group. Stage 2
checks a device set without keys and the mount restrictions before the
browser starts (`applications/jail.md`, "Security keys while a browser runs").
Stage 1's device descriptors do not cross exec.
