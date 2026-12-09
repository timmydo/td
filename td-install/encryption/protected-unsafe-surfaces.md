# Unsafe and syscall surfaces

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

The protected tier adds no `unsafe` surface. td-tpm's protected-tier
commands are bytes over its safe file I/O on `/dev/tpmrm0`, its session
cryptography td-fido's safe code. The FIDO2 boot client reads and writes
`/dev/hidrawN` with std file I/O and reads the report descriptor from
sysfs, so it needs no `HIDIOCGRDESC` or other hidraw ioctl; `td-fido`
and `td-fat` forbid `unsafe`. PIN entry is the secret-line applet with
its prompt operands. The admission record travels through td-kexec's
memfd, pipe and sealing calls (`unsafe/td-kexec.md`). The ESP commits are
positioned writes and `fsync` on the held disk; the event log, power
supplies and the disk's atomic write unit are sysfs and securityfs
reads; securityfs and efivarfs are mounted by td-init's `mount` applet,
which takes the filesystem type as an operand, and the commit's read of
`root.erofs` uses its `losetup` applet (`unsafe/td-init.md`), and enrollment
only creates variables, which needs no `FS_IOC_SETFLAGS`. The upgrade
and management are td-luks children of td-protector's runner. UNSAFE.md
records this plan beside td-boot's entry; a commit that finds it needs
a syscall amends UNSAFE.md in that commit.
