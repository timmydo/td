# `td-vm-registrar` — host Git account enrollment

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The host-only registrar in `td-vm` has exactly one x86-64 Linux syscall:
`getsockopt` (55), fixed to `SOL_SOCKET` (1) and `SO_PEERCRED` (17). Stable
`std` does not expose Unix peer credentials. Both the listener and client
call the same `vm_registrar_sys::peer_uid` wrapper with a borrowed live
`UnixStream`; neither can select a syscall, option, level or raw descriptor.
The one function-scoped allowance surrounds its single syscall instruction.
No credential-changing syscall, descriptor adoption, signal, mapping or
pointer escape exists. Socket creation, byte I/O, timeouts, child execution,
locking and file management use safe `std`.

The kernel writes a twelve-byte `[u32; 3]` ucred and four-byte length. A
compile-time size assertion pins the storage. The wrapper requires exact
returned length, a positive representable PID and a mapped UID before
returning only the UID. PID and GID are never used as authority. The server
compares the UID to its host-configured operator before reading requests;
the client compares the server UID before sending any request. This grants
an account, not a process: an authorized process can delegate its connected
stream, and root/account compromise is outside this boundary. No procfs PID
walk or PID-liveness claim is made.

Confinement tests pin the complete raw source, keyword counts without prose
slack, register mapping, fixed values, module path and both production call
sites. The binary roots stay forbidden; new code outside this one raw
function cannot add a scoped allowance. Kernel tests check actual connected
credentials; parser tests refuse short, zero and unmapped results. A second
syscall, option, caller or allowance amends this section and `td-vm/DESIGN.md`
in the same landing.
