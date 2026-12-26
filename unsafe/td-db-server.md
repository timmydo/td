# `td-db-server` — the btrfs no-copy-on-write flag

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

td-db's store is one file the engine overwrites in place
(`td-db/DESIGN.md` §3). On btrfs, td's default, an overwrite of a
copy-on-write file allocates new extents and can fail with `ENOSPC`
however full the store is, so the file must be no-copy-on-write, and
btrfs honours the flag only while the file is empty. std has no call
for it, so the crate, which `#![deny(unsafe_code)]`s at its library
and binary roots, has one function-scoped `#[allow(unsafe_code)]`
around one private `syscall` instruction in `src/nocow_sys.rs`. The
assembly declares rcx and r11 clobbered and `nostack`, and makes no
`nomem` claim.

Its three wrappers take a borrowed `File`, whose descriptor stays
owned by std, and nothing else a caller could aim: `fstatfs`(138)
into a live fifteen-word array on the wrapper's frame, the Linux
x86-64 `struct statfs`, returning only `f_type`; `ioctl`(16) with
`FS_IOC_GETFLAGS`(0x80086601) into a live `u32`; and `add_nocow`,
which reads the flags itself, issues `ioctl`(16) with
`FS_IOC_SETFLAGS`(0x40086602) from a live `u32` that is those flags
with `FS_NOCOW_FL`(0x00800000) added, and reads them again, a failure
naming the request that failed. No caller
supplies the value set, so the one bit this boundary can add is fixed
by its structure, not by its caller. No request, pointer, length or raw
descriptor is a parameter; there is no adoption, mapping, FFI or
environment change, and the kernel keeps no pointer.

`src/file.rs` is the only caller. Creation opens the new file
`create_new`, locks it, and on btrfs calls `add_nocow` and requires
the bit in the flags it returns; any failure removes the file. Every
open takes the lock and repeats the `fstatfs` and the read, refusing
a btrfs store without the bit. The engine receives the opened `File`
and never reaches the module. Confinement tests pin the raw module by
fingerprint, its one instruction and allowance, its constants,
`add_nocow`'s signature and setting expression and its one
`FS_IOC_SETFLAGS` call, every other source file's `unsafe` count, and the
caller inventory; a kernel test on the test's own filesystem checks
that a new file takes the bit, that an open refuses a btrfs file
without it, and that a file with bytes is refused. Another syscall,
request, flag, caller or allowance amends this record and
`td-db/DESIGN.md` §3 and §20 in the same landing.

Separately, `src/logical/objects.rs` publishes a verified directory
through the safe `td_fs::rename_entry` wrapper recorded in
`unsafe/td-editor.md`. The source and destination are literal names
under the same opened parent. The confinement test pins this single
use. The shared wrapper owns the syscall and its no-replace flag.
`src/file.rs` asks for the room that the store's disk has left through the
safe `td_fs::space`, recorded there too.
