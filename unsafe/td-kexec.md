# `td-kexec` — the guest kexec helper

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The `td-kexec` guest helper is confined to four syscalls through one
instruction, `syscall5`, copied from `sys.rs` and the crate's only scoped
`#[allow(unsafe_code)]`:

- `kexec_file_load(2)` (320) and `reboot(2)` (169) with
  `LINUX_REBOOT_CMD_KEXEC`, for every mode;
- `memfd_create(2)` (319) with the fixed name `td-kexec-handoff` and flags
  pinned to `MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_NOEXEC_SEAL` (11), so
  the copy is never executable, and `fcntl(2)` (72)
  pinned to `F_ADD_SEALS` (1033) with
  `F_SEAL_SEAL | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE` (15), on the
  descriptor that `memfd_create` returned. These serve only `--fds-key`,
  the device-bound volume key handoff
  (`td-install/encryption/boot-and-authority.md`), which the installed
  selector, td-boot, invokes for an encrypted volume, and
  `--fds-key-admit`, the same handoff that also appends the protected
  tier's 46-byte admission record from a second pipe as the archive's
  second member (`td-install/encryption/protected-account-handoff.md`),
  through the same calls and the same std open and reads.

No descriptor is adopted: the memfd stays a raw number, released at exit
or by the kexec, and td-kexec writes it through a second open of
`/proc/self/fd/N`, which std performs and which is closed before the
seals, since `kexec_file_load` refuses an initramfs open for writing.
Adopting the descriptor into a `File`, or closing it, would be a second
scoped `#[allow]` or a further syscall and amends this section. Key
material, and the admission record beside it, reach td-kexec only by
descriptor: a pipe named `/proc/<pid>/fd/<n>`, never argv or the
environment. A `kexec_file_load`
that fails with ENOMEM is retried once after td-kexec writes `1` to
`/proc/sys/vm/drop_caches` through std, which is no request of its own:
the installed selector's page cache holds the root image it hashed
(the live selector hashes none, though the retry serves it too), and
kexec's `__GFP_NORETRY` allocations, the control page and x86's
transition page tables, may fail rather than reclaim enough of it. The
kernel logs its own rate-limited `drop_caches: 1` info line for the
write. The crate's `confinement` tests pin the one unsafe block and allowance,
the four call sites with their exact arguments, the pinned values, that
write's path, value and one caller, and the absence of descriptor
adoption and environment reads; its unit tests run the real
`memfd_create` and `F_ADD_SEALS` and check each seal's refusal, and no
test calls `kexec_file_load` or `reboot`. One `#[cfg(test)]` helper
passes `fcntl(2)` `F_SETLEASE` (1024) with `F_RDLCK` (0) through the same
instruction on a fresh read-only open of a memfd: the kernel refuses that
lease exactly when the inode is open for writing, the count
`kexec_file_load` refuses, so the tests show no writer is left on the
handoff memfd. It is absent from the shipped binary, and the confinement
tests scan only production code for the four requests above.
