# `td-disks` — asking a disk for its health

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The library forbids unsafe code. The Linux x86-64 binary denies it, with
one function-scoped allowance around one private syscall instruction in
`src/health_sys.rs`: `ioctl`(16) with exactly two requests, which std has
no call for. Each only reads (td-disks/DESIGN.md, "Disk health").

- `NVME_IOCTL_ADMIN_CMD` (0xc0484e41) with a live 72-byte
  `nvme_passthru_cmd`: Get Log Page (0x02) for all namespaces, log 2
  (SMART / Health Information), its 512 bytes into a live page.
- `SG_IO` (0x2285) with a live 88-byte `sg_io_hdr` and one of three
  16-byte ATA PASS-THROUGH (0x85) blocks: CHECK POWER MODE (0xe5), SMART
  RETURN STATUS (0xb0/0xda), neither with data, and SMART READ DATA
  (0xb0/0xd0), one sector by PIO from the disk. A 64-byte sense buffer
  takes the registers, of which safe code reads only what the kernel says
  it wrote.

The wrappers borrow an open `File`, whose descriptor stays std's, and one
takes which of the three ATA questions is meant. No caller supplies a
request, command, feature, length, address or descriptor; no block writes,
starts a self-test, switches SMART on or off or clears a count. Both
structures are `repr(C)` with their size and the offsets of their pointers
and results asserted at compile time. Command, sense and page are on the
wrapper's frame, zeroed before the call and alive through it; the kernel
keeps no pointer once the call returned, a timed-out one included. Both
timeouts are 60 seconds. A request that took 59 of them on the monotonic
clock is told as timed out unless it brought its data or, without data, the
sense that marks the registers of a command that ended well; the kernel
writes other sense after a timeout. There is no adoption, mapping, FFI or
environment change, and the assembly makes no `nomem` claim.

`main.rs` is the only user: it hands the opener to the library for the
verb `health-read`, which root's `health-serve` starts for a disk from
sysfs. The library opens the disk read-only, `O_NOFOLLOW`, and compares it and
its sequence number with sysfs before and after; the kernel asks for
`CAP_SYS_ADMIN` and `CAP_SYS_RAWIO`, so the verb gives an unprivileged caller
nothing. What comes back is parsed by safe code at fixed offsets.

Confinement tests pin the raw module by fingerprint, its one instruction
and allowance, the requests, the bytes of all three command blocks, the
library's `forbid`, that no other file names the module and that none,
`main.rs` included, allows unsafe code. A kernel test
sends every request to a regular file and requires ENOTTY. The td-vmm
oracle gives them to emulated NVMe and SATA disks. Another syscall,
request, command, caller or allowance amends this record and
`td-disks/DESIGN.md` in the same landing.
