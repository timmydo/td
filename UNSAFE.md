# td `unsafe` surfaces

This file, with the per-surface records under `unsafe/` that its roster
names, is the normative record of every `unsafe` in td. It exists
because the roster is the point: the value of writing these down is being
able to count them and see each one's justification beside the others,
which is exactly what stops another being added quietly. Where this
record and the code disagree, one of them is a bug.

## The rule

In the control-plane engine `unsafe` is confined to the raw-syscall layer
in `builder/src/sys.rs` and the low-level conversions in
`sandbox.rs`. Those two files carry `#![allow(unsafe_code)]` so builder
can stay `libc`-free. Every other
engine crate (the shared `engine` lib and
`recipes`), and td-net, `forbid`s `unsafe_code`.

Each target-side exception is a standalone crate OUTSIDE the
`builder`/`recipes`/`engine` workspace with a scoped `#[allow]` around
its recorded raw Linux boundary, or around td-primitives', td-math's and
td-dmabuf-copy's
CPU instructions or td-alloc's checked storage (the crate itself
`#![deny(unsafe_code)]`s).
Per crate:

- [`td-kexec`](unsafe/td-kexec.md), [`td-netd`](unsafe/td-netd.md),
  [`td-init`](unsafe/td-init.md), [`td-login`](unsafe/td-login.md),
  [`td-svc`](unsafe/td-svc.md) and
  [`td-jail`](unsafe/td-jail.md) confine that boundary to their
  syscall-instruction layer.
- [`td-util`](unsafe/td-util.md) also restores the inherited signal mask
  in a single pre-exec hook for a supervised command.
- [`td-compositor`](unsafe/td-compositor.md) and
  [`td-sh`](unsafe/td-sh.md) also adopt received and kernel-created
  (td-compositor) or inherited and freshly created (td-sh) descriptors
  into File ownership.
  [`td-busd`](unsafe/td-busd.md) has that shape for general descriptor
  forwarding. The td-compositor and td-busd records argue the two
  separately.
- [`td-profiler`](unsafe/td-profiler.md) also owns the pointer accesses
  into the perf ring mapping whose lifetime and bounds that same module
  controls.
- [`td-portal`](unsafe/td-portal.md) is the canonical record of the shared
  credential-descriptor syscall module (also compiled by td-secret
  and td-open) and its one additional scoped adoption of freshly
  received descriptors into File ownership; td-portal's Wayland dialog
  runs over td-ui's transport (`unsafe/td-ui.md`).
- [`td-audio`](unsafe/td-audio.md) has the plain shape: one
  syscall-instruction layer, no descriptor adoption and no mapping,
  because the ALSA transfer mode it uses is
  `SNDRV_PCM_ACCESS_RW_INTERLEAVED` and that mode has none. It pins its
  allowance to the entry point rather than the module — see its record
  for the escape a module-level one permits.
- [`td-editor`](unsafe/td-editor.md) also uses a function-level
  allowance: one syscall instruction, with no descriptor adoption and no
  mapping; its Wayland transport is td-ui's.
- [`td-secret`](unsafe/td-secret.md) shares the portal transport and
  adds a scoped terminal/process-protection instruction for its manual
  token check.
- [`td-authd`](unsafe/td-authd.md) confines kernel sender credentials
  and pidfds to one instruction and one descriptor-adoption site.
- [`td-ui`](unsafe/td-ui.md) has one instruction and one adoption site
  for freshly installed descriptors.
- [`td-taskmgr`](unsafe/td-taskmgr.md) has one function-scoped instruction for
  process-directed signals through retained procfs directory
  descriptors.
- [`td-install`](unsafe/td-install.md) has one function-scoped
  instruction for two value-pinned loop-device requests, which reach a
  freshly formatted volume through the disk claim the installer already
  holds.
- [`td-transport`](unsafe/td-transport.md) confines borrowed descriptor
  readiness to one function for x86-64 and aarch64 Linux.
- [`td-mta`](unsafe/td-mta.md) confines termination signals to the binary for
  x86-64 and aarch64 Linux. Safe std owns local scratch-path and lock
  operations. The
  crypto admission is specified in
  [td-crypto/DESIGN.md](td-crypto/DESIGN.md). Test allocators remain
  separate.
- [`td-open`](unsafe/td-open.md) compiles td-portal's
  credential-descriptor module to send one file's descriptor to the
  portal and adopts none.
- [`td-luks`](unsafe/td-luks.md) keeps its library safe and confines
  device-mapper activation to one function-scoped ioctl instruction in
  its binary. The control node check uses the pinned safe device
  number decoder from td-fs.
- [`td-time`](unsafe/td-time.md) confines system and RTC clock writes to one
  function-scoped instruction in its binary.
- [`td-primitives`](unsafe/td-primitives.md) makes no syscall of its
  own: its seven function-scoped allowances call cryptographic
  instructions that a runtime check found on the CPU.
- [`td-ssh`](unsafe/td-ssh.md) has one function-scoped instruction for
  eight syscalls, among them seven value-pinned terminal requests, and
  one pre-exec hook for an account child's session.
- [`td-alloc`](unsafe/td-alloc.md) makes no syscall: its allowances are
  checked global allocation, Vec ownership adoption, strong reference
  counting and fixed UTF-8 views.
- [`td-pty`](unsafe/td-pty.md) carries the PTY device, session and
  foreground-relay syscalls: one instruction, one adoption site for the
  slave and one pre-exec hook for a PTY child's session.
- [`td-db-server`](unsafe/td-db-server.md) has one function-scoped
  instruction for three value-pinned calls that make and check a btrfs
  store file no-copy-on-write.
- [`td-disks`](unsafe/td-disks.md) keeps its library safe and has one
  function-scoped instruction in its binary for two value-pinned requests
  that read a disk's own health record.
- [`td-math`](unsafe/td-math.md) computes scalar square roots in SSE registers.
- [`td-gpu-linux`](unsafe/td-gpu.md) shares the Linux boundary between
  client images, private worker snapshots and the offscreen diagnostic.
  It has one syscall instruction, bounded transfers through
  GEM mappings and one adoption of an exported image descriptor.
  Render-node redraws reuse the private mappings only after retirement.
  The diagnostic imports its own export read-only on a second render file.
  The worker imports one received plane read-only on its own file and
  writes only packed private output to the compositor's memfd.
- [`td-dmabuf-copy`](unsafe/td-dmabuf-copy.md), td-compositor's copy
  helper, confines itself with seccomp through one syscall instruction,
  adopts the descriptors a request carries at one site, and owns a
  read-only mapping of a client dmabuf that lends no slice: it copies
  out through raw pointers and SSE4.1 streaming loads.
- [`td-web-content`](unsafe/td-web-content.md) launches browser site
  processes through one syscall instruction, one private pre-exec
  hook and one adoption of a freshly opened process descriptor.

The host-only `td-vm-registrar` binary in `td-vm` has one separately
recorded account-authentication surface,
`unsafe/td-vm-registrar.md`. The `td-review`, `td-vm` and `td-vm-git`
binary roots `forbid(unsafe_code)`; only the registrar root uses `deny`
with its one function-scoped allowance. The separate `td-review`
package forbids unsafe code package-wide and contains no VM binaries or
services. The VM disk library forbids unsafe code.

The test-only allocation probe in `td-mta` has the separately recorded
surface `unsafe/td-mta-allocation-probe.md`;
`unsafe/td-secret-pty-fixture.md` is
td-secret's PTY fixture for its PIN-terminal tests;
`unsafe/td-cloud-fixture.md` configures the two metadata addresses
inside a disposable integration guest; `unsafe/td-dmabuf-probe.md` is
the dmabuf boot check's guest client, which makes vgem dumb buffers and
fences, fills its own buffers, sends descriptors with Wayland requests
and drops from root to the human's identity. They are absent from shipped
binaries and libraries and do not add a target syscall exception to the
roster.

Do not add `unsafe` anywhere else; a new `unsafe` surface is a reviewed
amendment recorded HERE, as a roster row and its record under `unsafe/`.
A new syscall in an existing surface, a new value-pinned request, or a
second scoped `#[allow]` is likewise an amendment to the roster and that
surface's record, and to the crate's own normative doc where it has one.

Standalone crates that carry NO `unsafe` are not on the roster and do not
need to be, but one is worth naming because it looks like it would need one
and does not: `td-boot` verifies a deployment and kexecs through a helper.
Its PCR 11 measurement, the live selector's PCR 12 cap and the installed
selector's release run over td-tpm (with td-fido) and td-protector (with
td-json and td-luks, its LUKS2 header reader), each forbidding unsafe code,
the TPM being td-tpm's safe file I/O on `/dev/tpmrm0`; a refused cap or
release halts by parking the thread through std. The release's td-luks
children, and the pipe that hands the volume key to td-kexec, are std's,
through td-protector's runner and its `KeyFile`; its recovery flow's
secret-line child and the pipe it reads the entry from are std's too, the
termios, flush and poll requests being td-init's own
(`unsafe/td-init.md`); its console lines' mirror to the VT is a std
non-blocking open and write of `/dev/tty1`, and which terminal
`/dev/console` is comes from sysfs through td-init's std-only
`console.rs`. The deployment initramfs's unlock adds none: its post-cap
unseal is td-protector's over the same client, its key member is read
with std file I/O, and its one td-luks child, with the key on a pipe, is
td-protector's runner's std process and pipe. `td-install`'s partition
tables and filesystems are bytes at offsets, a device's size is a
`seek`, and its sector size is a file under `/sys`;
`td-install/DESIGN.md`'s D8 keeps it that way except for its one
recorded surface (`unsafe/td-install.md`).

`td-fido` (td-fido/DESIGN.md), the FIDO2 client td-secret and td-tpm
depend on by path, forbids `unsafe` crate-wide and is not on the roster.
Nor is `td-fat` (td-fat/DESIGN.md), the ESP's FAT32 code td-install and
td-boot share, which forbids it too: its I/O is std's positioned reads
and writes and `fsync` on a file its caller holds. td-fido's CTAP
codecs, PIN protocols, P-256, AES and hidraw transport with its worker
are no part of td-secret's surface, which is td-secret's own code, and
the transport is std file I/O and sysfs reads with no hidraw ioctl.
td-tpm's salted and PIN-authorized sessions and its lockout hierarchy
commands (td-tpm/DESIGN.md) add none either: their commands are bytes
over td-tpm's safe file I/O on `/dev/tpmrm0`, their ephemeral key and
the lockout authorization std reads of `/dev/random`, and their
cryptography td-fido's safe P-256, AES and HMAC-SHA256. td-boot depends
on td-fido too and serves its sessions' HID worker as its `fido-worker`
verb, which the installed selector's protected release runs, one root
worker per security-key attempt
(`td-install/encryption/protected-release.md`); td-install depends on it
as well and serves the same worker as its own `fido-worker` verb, which
its storage worker's disk proof runs (`td-install/DESIGN.md` "Storage
operation worker"). The worker reads and writes `/dev/hidrawN` with std
file I/O, reads the report descriptor from sysfs and bounds its life
with a sleeping thread, so no hidraw ioctl (`HIDIOCGRDESC` or another)
joins any roster, and td-boot and td-install keep `unsafe` forbidden for
it.

Planned, not current: the protected tier
(`td-install/encryption/protected-tier.md`) is planned to add no surface
(`td-install/encryption/protected-unsafe-surfaces.md`). td-tpm's signing
commands are bytes over its safe file I/O, in the same sessions.
td-secret keeps its own surface. PIN entry is secret-line's existing
surface in td-init, the admission record rides td-kexec's existing calls
(where `--fds-key-admit` is current), the event log and power-supply
reads are file reads, and securityfs and the optional Secure Boot
enrollment's efivarfs are mounted through td-init's existing `mount`
applet, and the selector attaches a verified `root.erofs` with its
existing `losetup` applet, creating `/dev/loop0` with the existing
`mknod` applet when devtmpfs has none; enrollment only creates
variables, needing no `FS_IOC_SETFLAGS`. A sub-increment that finds it
needs a syscall, an ioctl request or an allowance amends this file in
its own commit.

`td-ui`, the shared UI toolkit that td-editor depends on by path, is on
the roster (`unsafe/td-ui.md`). It denies `unsafe` at its crate root; the keymap
compiler, repeat policy, pointer decoder, raster, the chrome bands and
the font sources and wire codec td-widgets owns need none. A consumer inherits that
surface through the toolkit's connection and its `clipboard::Outgoing`,
which owns the send right's status flags for a transfer, and nothing
else; reusing a module does not transfer its authorization to a raw
boundary of the consumer's own, which gets its own entry.

The confinement tests of `td-busd`, `td-init`, `td-jail`, `td-login`,
`td-primitives`, `td-sh`, `td-svc` and `td-util` read their sources through
`td-source-scan`. All eight take its comment stripper; `td-init`,
`td-login`, `td-primitives`, `td-sh`, `td-svc` and `td-util` also its
whitespace squeeze; `td-init`, `td-login`, `td-svc` and `td-util` also the
tokens after each `unsafe`, the allow and block counts, module coverage,
and the constructs that would decouple the scanned text from the compiled
crate; and `td-primitives` also the tokens after each `unsafe` and the
allow and block counts. It is a
dev-dependency only, absent from every shipped binary and from every recipe
but `td-ssh`'s, whose `cargo` must read it to resolve the lock and compiles
none of it, and forbids `unsafe` itself. A change to how it reads comments, literals or
tokens is a change to each consumer's confinement and is reviewed as
one.

## Roster

| crate | syscalls |
|-------|----------|
| [`td-kexec`](unsafe/td-kexec.md) | `kexec_file_load(2)`, `reboot(2)`, `memfd_create(2)` with pinned flags including `MFD_NOEXEC_SEAL`, `fcntl(2)` pinned to `F_ADD_SEALS` and one seal set (plus a test-only `F_SETLEASE` probe) |
| [`td-netd`](unsafe/td-netd.md) | `ioctl(2)` with seven interface-config requests and `TCGETS`/`TCSETS` on standard input, `socket(2)`, `setsockopt(2)`, `sendto(2)`, `recvfrom(2)` and `close(2)` for one owned `NETLINK_GENERIC` socket, `poll(2)` over at most two descriptors, and one ordered credential change of `prctl(2)`, `setgroups(2)`, `setgid(2)`, `setuid(2)`, `capset(2)` |
| [`td-init`](unsafe/td-init.md) | twelve; `ioctl` has six pinned requests, `poll(2)` at most two lines, `swapon(2)` fixed flags |
| [`td-login`](unsafe/td-login.md) | `setgroups(2)`, `setgid(2)`, `setuid(2)` |
| [`td-svc`](unsafe/td-svc.md) | `kill(2)` |
| [`td-compositor`](unsafe/td-compositor.md) | `recvmsg(2)`, `close(2)`, `sendmsg(2)`, `getsockopt(2)` with fixed `SO_PEERCRED` and `SO_PEERPIDFD`, `fcntl(2)` with two value-pinned commands and `F_ADD_SEALS` with two pinned seal sets, `memfd_create(2)` with fixed flags and one of two fixed names for the copy helper's destination and the dmabuf format table, `ioctl(2)` with thirty-five value-pinned requests, `poll(2)` over held sync files and its wake pipe, `fstatfs(2)` on the home volume and, for its filesystem type alone, on a client dmabuf plane, `clock_gettime(2)` fixed to `CLOCK_MONOTONIC`, `mmap(2)`/`munmap(2)` each pinned to a dumb or amdgpu GEM buffer this crate created; plus one scoped received-descriptor adoption (SCM_RIGHTS descriptors, the private snapshot export, the exported dmabuf sync file and the two memfds) and one lifetime-carrying mapped region, which is `Send` with `Sync` confined to the snapshot wrapper; also the shared private-channel instruction and adoption of td-authd's surface |
| [`td-util`](unsafe/td-util.md) | terminal `ioctl(2)`, `flock(2)`, and `fcntl(F_SETFD, 0)`, `FICLONE`, `sync(2)`, `syncfs(2)`, `fstatfs(2)`, `mknod(path, S_IFIFO \| permissions, 0)`, `mknod(path, character or block \| permissions, encoded device)`, `umask(0)` and restore, `kill(2)`, `getpgrp(2)`, self-only `setpgid(2)`, `rt_sigprocmask(2)` for block, child restore and cancellation unblock, `rt_sigtimedwait(2)` for timeout, one child mask restoration hook |
| [`td-sh`](unsafe/td-sh.md) | self-only `prlimit64(2)`, `umask(2)`, `rt_sigaction(2)` with two code-free actions and one handler that counts SIGINT and SIGTSTP, and its naked `rt_sigreturn(2)` trampoline, job-control `kill(2)` and `rt_sigprocmask(2)`, `ioctl(2)` (five requests), `poll(2)`, and descriptor inheritance (`fcntl(2)` with four pinned commands, `dup3(2)`, `close_range(2)`, `wait4(2)`, `waitid(2)` with no result buffer, `memfd_create(2)`, and descriptor adoption) |
| [`td-jail`](unsafe/td-jail.md) | `close(2)`, `ioctl(2)` with three value-pinned requests, `wait4(2)`, `kill(2)` with two fixed signals, `setsid(2)`, `capget(2)`, `capset(2)`, `pivot_root(2)`, `prctl(2)`, `mount(2)`, `umount2(2)`, `unshare(2)` with two value-pinned namespace sets, the IPC namespace and the mount namespace, `prlimit64(2)` with one value-pinned resource, `seccomp(2)` with one value-pinned operation and two exact flag values |
| [`td-busd`](unsafe/td-busd.md) | `recvmsg(2)`, `sendmsg(2)`, `getsockopt(2)` with two value-pinned options; plus a SECOND scoped allow for descriptor adoption |
| [`td-profiler`](unsafe/td-profiler.md) | `close(2)`, `mmap(2)`, `munmap(2)`, `ioctl(2)` with four pinned requests, `setgroups(2)`, `setgid(2)`, `setuid(2)`, `clock_gettime(2)`, `perf_event_open(2)`, `socket(2)`, `bind(2)`, `recvfrom(2)` for fixed kernel CPU notifications, `poll(2)` for that socket and the shared perf rings |
| [`td-portal`](unsafe/td-portal.md) | `recvmsg(2)`, `sendmsg(2)`, `close(2)` for the shared credential-descriptor module (also compiled by td-secret and td-open); one scoped received-descriptor adoption. The Wayland dialog's descriptor passing is td-ui's (`unsafe/td-ui.md`) |
| [`td-audio`](unsafe/td-audio.md) | `ioctl(2)` with eleven value-pinned PCM requests and five card-mixer control requests, `poll(2)`, `getsockopt(2)` pinned to `SOL_SOCKET`/`SO_PEERCRED` |
| [`td-editor`](unsafe/td-editor.md) | `flistxattr(2)` pinned to a size-only query, `renameat2(2)` pinned to two borrowed parents and `RENAME_NOREPLACE`, td-web's `linkat(2)` pinned to AT_FDCWD, an unnamed file's procfs path, a borrowed directory, one basename and AT_SYMLINK_FOLLOW, td-web's and td-db-server's `fstatfs(2)` on a borrowed file, returning two sizes, and td-util's `utimensat(2)` for `touch` with `AT_FDCWD`, a bounded pathname, two timestamps and zero flags. No descriptor adoption. The clipboard destination's `fcntl(2)` status commands are td-ui's (`unsafe/td-ui.md`) |
| [`td-secret`](unsafe/td-secret.md) | shared `recvmsg(2)`, `sendmsg(2)`, `close(2)` transport and scoped adoption for bounded credential replies and the portable vault's logind sleep-delay inhibitor; td-authd's named credential intake module; plus the manual PIN terminal's two-request `ioctl(2)`, single-descriptor `poll(2)`, and fixed dumpability `prctl(2)` below |
| [`td-authd`](unsafe/td-authd.md) | `recvmsg(2)`, `setsockopt(2)` with fixed `SO_PASSCRED`/`SO_PASSPIDFD`, `getsockopt(2)` with fixed `SO_PEERCRED`, and `poll(2)` on the peer pidfd or the workspace client stream; one scoped descriptor adoption; a separate mount instruction/adoption for `unshare(2)`, `open_tree(2)`, `mount_setattr(2)`, and `move_mount(2)` with the fixed file-grant values below; plus the separate named credential intake module below |
| [`td-ui`](unsafe/td-ui.md) | `recvmsg(2)` for the shared Wayland client transport and its safe descriptor receipt (`rights::receive`), `sendmsg(2)`, `fcntl(2)` pinned to `F_DUPFD_CLOEXEC` for the transport and to `F_GETFL` and `F_SETFL` for the clipboard destination owner, `poll(2)` over exactly the connection's stream and its waker; plus one scoped descriptor adoption |
| [`td-taskmgr`](unsafe/td-taskmgr.md) | `pidfd_send_signal(2)`, retained procfs process directories, named signals or a fixed signal-zero self probe |
| [`td-install`](unsafe/td-install.md) | `ioctl(2)` with two value-pinned loop requests, `LOOP_CTL_GET_FREE` and `LOOP_CONFIGURE` |
| [`td-transport`](unsafe/td-transport.md) | `ppoll(2)` on bounded sets of borrowed connected sockets, listeners and wake receivers |
| [`td-mta`](unsafe/td-mta.md) | binary-only `rt_sigprocmask(2)` with SIG_BLOCK and `rt_sigtimedwait(2)` with zero timeout, both pinned to SIGINT/SIGTERM |
| [`td-open`](unsafe/td-open.md) | the shared `recvmsg(2)`, `sendmsg(2)`, `close(2)` module of td-portal, called only to send one descriptor; no adoption or disposal call |
| [`td-luks`](unsafe/td-luks.md) | device-mapper ioctl requests |
| [`td-time`](unsafe/td-time.md) | CLOCK_REALTIME clock_settime and RTC_SET_TIME ioctl |
| [`td-primitives`](unsafe/td-primitives.md) | none: seven calls into AES-NI, PCLMULQDQ, AVX2 and SHA code behind a runtime CPU check, touching no pointer |
| [`td-ssh`](unsafe/td-ssh.md) | `setgroups(2)`, `setgid(2)`, `setuid(2)`, `prctl(2)` pinned to `PR_SET_NO_NEW_PRIVS` and `PR_SET_DUMPABLE`, `seccomp(2)` with one operation, `ioctl(2)` with seven value-pinned terminal requests, `setsid(2)`, `umask(2)` pinned to one floor operation; plus one scoped pre-exec hook |
| [`td-alloc`](unsafe/td-alloc.md) | none: checked global allocation, Vec ownership adoption, strong reference counting and fixed UTF-8 views |
| [`td-pty`](unsafe/td-pty.md) | `ioctl(2)` with five value-pinned PTY and two termios requests, `setsid(2)` for a PTY child, `rt_sigprocmask(2)` and `rt_sigtimedwait(2)` over one compiled relay signal set; plus one scoped adoption of the slave and one scoped pre-exec hook |
| [`td-db-server`](unsafe/td-db-server.md) | `fstatfs(2)`, and `ioctl(2)` pinned to `FS_IOC_GETFLAGS` and to `FS_IOC_SETFLAGS` adding only `FS_NOCOW_FL`, each on a borrowed store `File` |
| [`td-disks`](unsafe/td-disks.md) | `ioctl(2)` with two value-pinned requests that only read: `NVME_IOCTL_ADMIN_CMD` for the health log, and `SG_IO` for three fixed ATA commands |
| [`td-math`](unsafe/td-math.md) | Scalar x86_64 SSE2 square roots |
| [`td-gpu-linux`](unsafe/td-gpu.md) | `prctl(2)` pinned to `PR_SET_PDEATHSIG` with `SIGKILL`, `ioctl(2)` with nine pinned requests on the inherited DRM card or a fresh render node and two additional PRIME requests for export and diagnostic or worker import on render nodes, `mmap(2)` and `munmap(2)` for GEM objects, `pwrite64(2)` for packed worker output, bounded volatile transfers and one scoped descriptor adoption |
| [`td-dmabuf-copy`](unsafe/td-dmabuf-copy.md) | `write(2)` on its socket, `recvmsg(2)`, `mmap(2)`/`munmap(2)` pinned to a read-only shared mapping of a received dmabuf, `ioctl(2)` with one value-pinned request (`DMA_BUF_IOCTL_SYNC`), `prctl(2)` pinned to `PR_SET_NO_NEW_PRIVS`, `seccomp(2)` with one operation and no flags; plus one received-descriptor adoption, one read-only mapping that lends no slice, and SSE4.1 streaming loads through it |
| [`td-web-content`](unsafe/td-web-content.md) | `read(2)` and `write(2)` on the inherited channel, `prctl(2)` for dumpability and no-new-privileges, `prlimit64(2)` for RLIMIT_AS, `close_range(2)` with CLOEXEC, `seccomp(2)` with one operation and no flags, `pidfd_open(2)` and `pidfd_send_signal(2)` with SIGKILL, plus a pre-exec hook and one fresh descriptor adoption |

Each surface's full record is its own file under `unsafe/`, named for
its crate. The host-only records are `unsafe/td-vm-registrar.md` and
`unsafe/td-vmm.md` (including KVM vCPU IDs zero through 63).
The test-only records are
`unsafe/td-mta-allocation-probe.md`,
`unsafe/td-secret-pty-fixture.md`, `unsafe/td-cloud-fixture.md` and
`unsafe/td-dmabuf-probe.md`.

The control-plane exception (`builder/src/sys.rs`) is described under The
rule above and is not part of this roster. This is a program-role boundary,
not a build-provenance boundary: both the host-seeded builder and the later
target-built builder contain it. The latter is a distribution artifact used to
build td on td, but the current boot image does not ship builder and no
application runtime reaches this surface.

The builder's check timing queries space with `ioctl(16)` pinned to
`BTRFS_IOC_SPACE_INFO` (0xc0109414) on a freshly opened current
directory. No caller supplies a descriptor, request or buffer length.
The x86-64 C layout is a pair of u64s (32 slots, count initially zero)
followed by 32 initialized triples of u64s (flags, total, used).
The request encodes only the 16-byte header. The directory and writable
buffer remain live throughout the synchronous call. A failed call or
count at or above capacity yields no sample. Tests pin the request,
layout, call site and reply bound.

The shared PID-namespace workload boundary uses `close_range(436)` with
first descriptor 3 and last `u32::MAX`. Before its final fork, namespace
PID 1 marks that range `CLOSE_RANGE_CLOEXEC` (4), preserving std's exec-error
pipe until workload exec. A private blocking `pipe2(O_CLOEXEC)` pair gates
that exec. After the fork, the reaper closes descriptors above stderr in
two ranges excluding only this new writer, with flags zero; it never execs
and must not retain ambient files or the error pipe. The writer is at least
3 and is passed only from that freshly created pair, never from an external
argument. After cleanup, raw `write` sends exactly byte 1 and closes the
writer. The workload closes its writer copy and raw `read` requires that
byte followed by EOF before closing the reader and proceeding to exec.
Early EOF, another byte, trailing data or any syscall failure refuses exec;
EINTR is retried. Thus workload code cannot race cleanup by reopening an
ambient descriptor through `/proc/1/fd`. Only the shared
`pid1_serve_as_init` helper calls these descriptor/barrier wrappers.
The host sandbox, derivation sandbox and check lifetime namespace all use
that helper. Standard input, output and error remain configured by Command.
Failure refuses the workload or terminates namespace PID 1; there is no
fallback that preserves extra workload descriptors. Tests pin the syscall
requests and caller placement, inject a non-CLOEXEC descriptor only in a
forked fixture, delay the reaper's cleanup and require both descriptor tables
clean at workload entry. Barrier framing/EOF and exec-error tests cover
refusal. The fixture alone uses `fcntl(F_DUPFD)` to inject the descriptor;
production gains no general duplication or flag API.

The builder's host and derivation sandboxes create user, mount, PID,
network and UTS namespaces together, then select IPC isolation after PID
1 mounts a fresh private procfs and before any workload executes. When
its `self/ns/ipc` exists, the `unshare(CLONE_NEWIPC)` operation must
succeed and its namespace identity must change. A missing IPC namespace
is acceptable only when that fresh procfs has neither `sysvipc` nor
`sys/fs/mqueue`, and its bounded, structurally checked filesystem
inventory includes `proc` but no `mqueue`. Missing or malformed
inventory and lookup errors refuse execution. This permits older kernels
with both IPC facilities disabled; it never omits isolation for exposed
facilities or after a failed IPC unshare. An inherited or
caller-supplied proc tree cannot supply these witnesses. Confinement
tests pin both callers immediately after their fresh proc mount and the
one IPC unshare site.

The builder's read-only bind restrictions use `mount_setattr(442)` through
one safe wrapper in `sys.rs`. Its directory descriptor is `AT_FDCWD`, path
is a NUL-free target just mounted in the private namespace, and flags are
exactly zero or `AT_RECURSIVE` (0x8000). The 32-byte, four-u64 `mount_attr`
sets `MOUNT_ATTR_RDONLY` (1), optionally `MOUNT_ATTR_NOEXEC` (8); its clear,
propagation and user-namespace fields are always zero. No caller supplies an
attribute word, descriptor, propagation mode or ID mapping. The operation
only adds restrictions, preserving inherited locked nosuid, nodev, noexec
and atime attributes that a legacy bind remount could accidentally clear.

Derivation input binds restrict the newly created mount; declared payloads
also request noexec. A derivation that declares the Debian build root binds
that verified, `BuildRoot`-typed item over the new root instead of mounting a
tmpfs, and restricts only that top mount before the store, `/tmp`, `/dev`
and `/proc` mount over it; its passwd and group are scratch files bound and
restricted over the root's own; a fresh tmpfs mounts over each of its
`/home`, `/mnt`, `/run` and `/var` (hiding the image's dpkg state and caches,
which no build reads), with `/var/tmp` recreated mode 1777; and its empty
`/oldroot` stays after the pivot. Such a derivation builds in `/td/store` alone. Host exposure rbinds restrict the whole mounted tree.
The private tmpfs parents holding item binds restrict only their top mount,
preserving separately writable children. Mandatory failures refuse workload
execution; optional host exposures are detached on failure. Linux 5.12 or
newer with this operation allowed is required; no weaker fallback is used.
Tests pin the syscall and flag values, C layout, zero clear/propagation/ID
fields, one raw call site, and the payload restriction's caller path.
