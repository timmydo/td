# td-vm host disk exclusion

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

Only `td-vm/src/disk_lock.rs` calls libc fcntl with x86-64 Linux
F_OFD_SETLK (37) or F_OFD_GETLK (36) on a borrowed regular file.
The idle check holds an exclusive lock from zero through EOF. The
template and raw-copy readers hold read locks at 100 and 201–203 and test for
conflicts at 200 and 101–103, matching QEMU's permission-byte
protocol. All ranges use SEEK_SET. A 32-byte initialized C flock
outlives the synchronous call. Closing the file releases any locks.
Confinement tests pin the raw source and its callers. Image I/O uses std.
