# td `unsafe` surfaces

This file is the normative record of every `unsafe` in td. It exists
because the roster is the point: the value of writing these down is being
able to count them and see each one's justification beside the others,
which is exactly what stops another being added quietly. Where this file
and the code disagree, one of them is a bug.

## The rule

In the control-plane engine `unsafe` is confined to the raw-syscall layer
in `builder/src/sys.rs` and the low-level conversions in `nar.rs` and
`sandbox.rs`. Those three files carry `#![allow(unsafe_code)]` so builder
can stay `libc`-free. Every other
engine crate (the shared `engine` lib and
`recipes`/`fetch`/`feed`/`subst`) `forbid`s `unsafe_code`. There are THIRTY-ONE
numbered target-side exceptions, TWENTY-NINE of them live, each a standalone
crate OUTSIDE the `builder`/`recipes`/`engine` workspace with a scoped
`#[allow]` around its recorded raw Linux boundary, or the CPU instructions of §26
and §31, or the twenty-eighth's checked storage (the crate itself
`#![deny(unsafe_code)]`s); the seventeenth and eighteenth are retired and
their crates forbid `unsafe` outright.
The first nine confine that boundary to their syscall-instruction layer except
for `td-compositor` and `td-sh`, which also adopt received (§6) or inherited
and freshly created (§8) descriptors into File ownership. The tenth, `td-busd`,
carries the same different shape for general descriptor forwarding. Sections
6 and 10 argue the two separately. The eleventh, `td-profiler`, also owns the
pointer accesses into the perf ring mapping whose lifetime and bounds that
same module controls. The twelfth, `td-portal`, is the canonical record of the
shared credential-descriptor syscall module (also compiled by td-secret, §15,
and td-open, §23) and its one additional scoped adoption of freshly received
descriptors into File ownership; the private Wayland dialog that once drove it
now runs over
td-ui's transport (§19). The
thirteenth, `td-audio`, is back to the plain shape: one syscall-instruction
layer, no descriptor adoption and no mapping, because the ALSA transfer mode
it uses is `SNDRV_PCM_ACCESS_RW_INTERLEAVED` and that mode has none. It is
the first surface to pin its allowance to the entry point rather than the
module — see §13 for the escape a module-level one permits. The fourteenth,
`td-editor`, also uses a function-level allowance: one syscall instruction,
with no descriptor adoption and no mapping since its Wayland transport
moved to the nineteenth, `td-ui`, which has one instruction and one
adoption site for freshly installed descriptors. The
fifteenth, `td-secret`, shares the portal transport and adds a scoped
terminal/process-protection instruction for its manual token check. The sixteenth,
`td-authd`, confines kernel sender credentials and pidfds to one instruction
and one descriptor-adoption site. The seventeenth and eighteenth were
`td-mail`'s and `td-news`'s byte-identical copies of `term_sys.rs`, the
terminal half of td-sh's surface — `ioctl(2)` with the same three
value-pinned requests, and `poll(2)` — recorded twice because the
one-package locks the gate required of a root crate when the two were
imported left no shared crate to put it in; both now draw in a td-ui
window and forbid `unsafe` crate-wide, so §17 and §18 are retired and the
roster counts twenty-nine live surfaces in thirty-one numbered entries. The
twentieth, `td-taskmgr`, has one function-scoped instruction for
process-directed signals through retained procfs directory descriptors.
The twenty-first, `td-install`, has one function-scoped instruction for two
value-pinned loop-device requests, which reach a freshly formatted volume
through the disk claim the installer already holds.
The twenty-second, `td-mta`, confines descriptor readiness to one library
function and termination signals and IPv6 listener setup to the binary,
for x86-64 and aarch64 Linux. The listener also adopts its newly created socket.
Safe std owns local scratch-path and lock operations; §22 also records the
PostgreSQL client boundary. The crypto admission
is specified in [td-crypto/DESIGN.md](td-crypto/DESIGN.md). Test allocators
remain separate. The twenty-third, `td-open`, compiles §12's module to send one
file's descriptor to the portal and adopts none. The twenty-fourth,
`td-luks`, keeps its library safe and confines device-mapper activation
to one function-scoped ioctl instruction in its binary. The twenty-fifth,
`td-time`, confines system and RTC clock writes to one function-scoped
instruction in its binary. The twenty-sixth, `td-primitives`, makes no syscall
of its own: its six function-scoped allowances call cryptographic instructions
that a runtime check found on the CPU. The twenty-seventh, `td-ssh`, has one
function-scoped instruction for eight syscalls, among them seven value-pinned
terminal requests, and one pre-exec hook for an account child's session.
The twenty-ninth, `td-pty`, carries the PTY device, session and
foreground-relay syscalls: one instruction, one adoption site for the
slave and one pre-exec hook for a PTY child's session. The thirtieth,
`td-db-server`, has one function-scoped instruction for three value-pinned
calls that make and check a btrfs store file no-copy-on-write. The
thirty-first, `td-math`, computes scalar square roots in SSE registers.

The host-only `td-vm-registrar` binary in `td-vm` has one separately
recorded account-authentication surface, H1 below. The existing `td-review`,
`td-vm` and `td-vm-git` binary roots retain `forbid(unsafe_code)`; only the
registrar root uses `deny` with its one function-scoped allowance. The
separate `td-review` package forbids unsafe code package-wide and contains
no VM binaries or services. The manager links the disk library whose
fixed open-file-description lock operation is recorded in H3.

The test-only allocation probe in `td-mta` has the separately recorded T1
surface below (T2 is retired); T3 sends termination signals to retained test
children; T4 is td-secret's PTY fixture for its PIN-terminal tests. T5 configures
the two metadata addresses inside a disposable integration guest. They
are absent from shipped binaries and libraries and do not add a target
syscall exception to the numbered roster.

Do not add `unsafe` anywhere else; a new `unsafe` surface is a reviewed
amendment recorded HERE. A new syscall in an existing surface, a new
value-pinned request, or a second scoped `#[allow]` is likewise an
amendment to this file, and to the crate's own normative doc where it has
one.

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
termios, flush and poll requests being td-init's own (§3); its console
lines' mirror to the VT is a std non-blocking open and write of `/dev/tty1`,
and which terminal `/dev/console` is comes from sysfs through td-init's
std-only `console.rs`. The deployment initramfs's unlock adds none: its
post-cap unseal is td-protector's over the same client, its key member is
read with std file I/O, and its one td-luks child, with the key on a
pipe, is td-protector's runner's std process and pipe. `td-install` was the
second until it had to publish onto a disk it holds (§21). Its partition
tables and filesystems are still bytes at offsets, a device's size is a
`seek`, and its sector size is a file under `/sys`; `td-install/DESIGN.md`'s
D8 keeps it that way except for that one recorded surface.

`td-fido` (td-fido/DESIGN.md), the FIDO2 client td-secret and td-tpm
depend on by path, forbids `unsafe` crate-wide and is not on the roster.
Nor is `td-fat` (td-fat/DESIGN.md), the ESP's FAT32 code td-install
and td-boot are to share from increment 8e, which forbids it too: its
I/O is std's positioned reads and writes and `fsync` on a file its
caller holds.
Increment 8a moved td-secret's CTAP codecs, PIN protocols, P-256, AES and
hidraw transport with its worker there; none of it was ever part of §15,
whose surface stays in td-secret unchanged, and the transport is std file
I/O and sysfs reads with no hidraw ioctl. td-tpm's salted and
PIN-authorized sessions and its lockout hierarchy commands
(td-tpm/DESIGN.md) add none either: their commands are bytes over
td-tpm's safe file I/O on `/dev/tpmrm0`, their ephemeral key and the
lockout authorization std reads of `/dev/random`, and their
cryptography td-fido's safe P-256, AES and HMAC-SHA256. Since increment
8b td-boot depends on td-fido too and serves its sessions' HID worker as
its `fido-worker` verb, which since 8c the installed selector's
protected release runs, one root worker per security-key attempt
(`td-install/ENCRYPTION.md` "Protected release"); since 8e td-install
depends on it as well and serves the same worker as its own
`fido-worker` verb, which its storage worker's disk proof runs
(`td-install/DESIGN.md` "Storage operation worker"). The worker
reads and writes `/dev/hidrawN` with std file I/O, reads the report
descriptor from sysfs and bounds its life with a sleeping thread, so no
hidraw ioctl (`HIDIOCGRDESC` or another) joins any roster, and td-boot
and td-install keep `unsafe` forbidden for it.

Planned, not current: `td-install/ENCRYPTION.md` increment 8's protected
tier is planned to add no surface ("Unsafe and syscall surfaces" there).
td-tpm's signing commands are bytes over its safe file I/O, in the same
sessions. td-secret keeps its own §15 surface. PIN entry is secret-line's existing surface (§3),
the admission record rides td-kexec's existing calls (§1, where
`--fds-key-admit` is current), the event log
and power-supply reads are file reads, and securityfs and the optional
Secure Boot enrollment's efivarfs are mounted through td-init's existing
`mount` applet, and the selector attaches a verified `root.erofs` with
its existing `losetup` applet, creating `/dev/loop0` with the existing
`mknod` applet when devtmpfs has none (§3); enrollment only creates variables,
needing no `FS_IOC_SETFLAGS`. A sub-increment that finds it needs a
syscall, an ioctl request or an allowance amends this file in its own
commit.

`td-ui`, the shared UI toolkit that td-editor depends on by path, joined
the roster when the editor's Wayland transport moved into it (§19). It
denies `unsafe` at its crate root; the keymap compiler, repeat policy,
pointer decoder, raster, the chrome bands and the font and wire sources
it mounts need none.
A consumer inherits that surface through the toolkit's connection and
its `clipboard::Outgoing`, which owns the send right's status flags for
a transfer, and nothing else; reusing a module does not transfer its
authorization to a raw boundary of the consumer's own, which gets its
own entry.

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

| # | crate | syscalls |
|---|-------|----------|
| 1 | `td-kexec` | `kexec_file_load(2)`, `reboot(2)`, `memfd_create(2)` with pinned flags including `MFD_NOEXEC_SEAL`, `fcntl(2)` pinned to `F_ADD_SEALS` and one seal set (plus a test-only `F_SETLEASE` probe) — see [§1](#1-td-kexec--the-guest-kexec-helper) |
| 2 | `td-netd` | `ioctl(2)` with seven interface-config requests and `TCGETS`/`TCSETS` on standard input, `socket(2)`, `setsockopt(2)`, `sendto(2)`, `recvfrom(2)` and `close(2)` for one owned `NETLINK_GENERIC` socket, `poll(2)` over at most two descriptors, and one ordered credential change of `prctl(2)`, `setgroups(2)`, `setgid(2)`, `setuid(2)`, `capset(2)` — see [§2](#2-td-netd--the-network-bring-up-daemon) |
| 3 | `td-init` | twelve — see [§3](#3-td-init--the-boot-glue-multicall); `ioctl` has six pinned requests, `poll(2)` at most two lines, `swapon(2)` fixed flags |
| 4 | `td-login` | `setgroups(2)`, `setgid(2)`, `setuid(2)` |
| 5 | `td-svc` | `kill(2)` |
| 6 | `td-compositor` | `recvmsg(2)`, `close(2)`, `sendmsg(2)`, `getsockopt(2)` with fixed `SO_PEERCRED` and `SO_PEERPIDFD`, `fcntl(2)` with two value-pinned commands, `ioctl(2)` with seventeen value-pinned requests, `fstatfs(2)` on the home volume, `clock_gettime(2)` fixed to `CLOCK_MONOTONIC`, `mmap(2)`/`munmap(2)` each pinned to a dumb buffer this crate created; plus one scoped received-descriptor adoption and one lifetime-carrying mapped region, which is `Send`; also the shared private-channel instruction and adoption of §16 |
| 7 | `td-util` | terminal `ioctl(2)`, `flock(2)`, and `fcntl(F_SETFD, 0)` |
| 8 | `td-sh` | self-only `prlimit64(2)` (§8), `umask(2)`, disposition-only `rt_sigaction(2)`, job-control `kill(2)` and `rt_sigprocmask(2)`, `ioctl(2)` (five requests), `poll(2)`, and §8 descriptor inheritance (`fcntl(2)` with four pinned commands, `dup3(2)`, `close_range(2)`, `wait4(2)`, `memfd_create(2)`, and descriptor adoption) |
| 9 | `td-jail` | `close(2)`, `ioctl(2)` with three value-pinned requests, `wait4(2)`, `kill(2)` with two fixed signals, `setsid(2)`, `capget(2)`, `capset(2)`, `pivot_root(2)`, `prctl(2)`, `mount(2)`, `umount2(2)`, `unshare(2)` with two value-pinned namespace sets, `prlimit64(2)` with one value-pinned resource, `seccomp(2)` with one value-pinned operation and two exact flag values |
| 10 | `td-busd` | `recvmsg(2)`, `sendmsg(2)`, `getsockopt(2)` with two value-pinned options; plus a SECOND scoped allow for descriptor adoption — see [§10](#10-td-busd--the-session-bus-broker) |
| 11 | `td-profiler` | `close(2)`, `mmap(2)`, `munmap(2)`, `ioctl(2)` with four pinned requests, `setgroups(2)`, `setgid(2)`, `setuid(2)`, `clock_gettime(2)`, `perf_event_open(2)`, `socket(2)`, `bind(2)`, `recvfrom(2)` for fixed kernel CPU notifications |
| 12 | `td-portal` | `recvmsg(2)`, `sendmsg(2)`, `close(2)` for the shared credential-descriptor module (also compiled by td-secret, §15, and td-open, §23); one scoped received-descriptor adoption. The Wayland dialog's descriptor passing moved to td-ui (§19) |
| 13 | `td-audio` | `ioctl(2)` with eleven value-pinned PCM requests and five card-mixer control requests, `poll(2)`, `getsockopt(2)` pinned to `SOL_SOCKET`/`SO_PEERCRED` |
| 14 | `td-editor` | `flistxattr(2)` pinned to a size-only query, `renameat2(2)` pinned to two borrowed parents and `RENAME_NOREPLACE`; no descriptor adoption. The clipboard destination's `fcntl(2)` status commands moved to td-ui (§19) |
| 15 | `td-secret` | shared `recvmsg(2)`, `sendmsg(2)`, `close(2)` transport and scoped adoption for bounded credential replies and the portable vault's logind sleep-delay inhibitor; the named credential intake module of §16; plus the manual PIN terminal's two-request `ioctl(2)`, single-descriptor `poll(2)`, and fixed dumpability `prctl(2)` below |
| 16 | `td-authd` | `recvmsg(2)`, `setsockopt(2)` with fixed `SO_PASSCRED`/`SO_PASSPIDFD`, `getsockopt(2)` with fixed `SO_PEERCRED`, and `poll(2)` on the peer pidfd or the workspace client stream; one scoped descriptor adoption; a separate mount instruction/adoption for `unshare(2)`, `open_tree(2)`, `mount_setattr(2)`, and `move_mount(2)` with the fixed file-grant values below; plus the separate named credential intake module below |
| 17 | `td-mail` | retired: `term_sys.rs`, td-sh's terminal half, went with the terminal; the crate forbids `unsafe` and draws through td-ui (§19) — see [§17](#17-td-mail--retired) |
| 18 | `td-news` | retired: the copy of `term_sys.rs` went with the terminal; the crate forbids `unsafe` and draws through td-ui (§19) — see [§18](#18-td-news--retired) |
| 19 | `td-ui` | `recvmsg(2)`, `sendmsg(2)`, `fcntl(2)` pinned to `F_DUPFD_CLOEXEC` for the shared Wayland client transport and to `F_GETFL` and `F_SETFL` for the clipboard destination owner, `poll(2)` over exactly the connection's stream and its waker; plus one scoped descriptor adoption — see [§19](#19-td-ui--the-shared-wayland-client-transport) |
| 20 | `td-taskmgr` | `pidfd_send_signal(2)`, retained procfs process directories, named signals or a fixed signal-zero self probe |
| 21 | `td-install` | `ioctl(2)` with two value-pinned loop requests, `LOOP_CTL_GET_FREE` and `LOOP_CONFIGURE` — see [§21](#21-td-install--publishing-through-a-loop-over-the-claim) |
| 22 | `td-mta` | library `ppoll(2)` on bounded sets of borrowed connected sockets, listeners and wake receivers; binary-only `rt_sigprocmask(2)` with SIG_BLOCK and `rt_sigtimedwait(2)` with zero timeout, both pinned to SIGINT/SIGTERM; IPv6-only `socket(2)`, `setsockopt(2)` with fixed SO_REUSEADDR/IPV6_V6ONLY, `bind(2)`, `listen(2)` and one fresh descriptor adoption; see [§22](#22-td-mta--termination-signals-and-the-postgresql-client) |
| 23 | `td-open` | the shared `recvmsg(2)`, `sendmsg(2)`, `close(2)` module of §12, called only to send one descriptor; no adoption or disposal call — see [§23](#23-td-open--one-descriptor-to-the-portal) |
| 24 | `td-luks` | device-mapper ioctl requests; see §24 |
| 25 | `td-time` | CLOCK_REALTIME clock_settime and RTC_SET_TIME ioctl; see §25 |
| 26 | `td-primitives` | none: six calls into AES-NI, PCLMULQDQ, AVX2 and SHA code behind a runtime CPU check, touching no pointer; see §26 |
| 27 | `td-ssh` | `setgroups(2)`, `setgid(2)`, `setuid(2)`, `prctl(2)` pinned to `PR_SET_NO_NEW_PRIVS` and `PR_SET_DUMPABLE`, `seccomp(2)` with one operation, `ioctl(2)` with seven value-pinned terminal requests, `setsid(2)`, `umask(2)` pinned to one floor operation; plus one scoped pre-exec hook — see [§27](#27-td-ssh--a-reduced-ssh-client-and-server) |
| 28 | `td-alloc` | none: checked global allocation, Vec ownership adoption, strong reference counting and fixed UTF-8 views; see §28 |
| 29 | `td-pty` | `ioctl(2)` with five value-pinned PTY and two termios requests, `setsid(2)` for a PTY child, `rt_sigprocmask(2)` and `rt_sigtimedwait(2)` over one compiled relay signal set; plus one scoped adoption of the slave and one scoped pre-exec hook — see [§29](#29-td-pty--the-pty-device-its-childs-session-and-the-foreground-relay) |
| 30 | `td-db-server` | `fstatfs(2)`, and `ioctl(2)` pinned to `FS_IOC_GETFLAGS` and to `FS_IOC_SETFLAGS` adding only `FS_NOCOW_FL`, each on a borrowed store `File` — see [§30](#30-td-db-server--the-btrfs-no-copy-on-write-flag) |
| 31 | `td-math` | Scalar x86_64 SSE2 square roots (§31) |

The control-plane exception (`builder/src/sys.rs`) is described under The
rule above and is not part of this numbering. This is a program-role boundary,
not a build-provenance boundary: both the host-seeded builder and the later
target-built builder contain it. The latter is a distribution artifact used to
build td on td, but the current boot image does not ship builder and no
application runtime reaches this surface.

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

The builder's host and derivation sandboxes create user, mount, PID, network
and UTS namespaces together, then select IPC isolation after PID 1 mounts a
fresh private procfs and before any workload executes. When its `self/ns/ipc`
exists, the existing `unshare(CLONE_NEWIPC)` operation must succeed and its
namespace identity must change. A missing IPC namespace is acceptable only
when that fresh procfs has neither `sysvipc` nor `sys/fs/mqueue`, and its
bounded, structurally checked filesystem inventory includes `proc` but no
`mqueue`. Missing or malformed inventory and lookup errors refuse execution.
This permits older kernels with both IPC facilities disabled; it never omits
isolation for exposed facilities or after a failed IPC unshare. An inherited
or caller-supplied proc tree cannot supply these witnesses. Confinement tests
pin both callers immediately after their fresh proc mount and the one IPC
unshare site. No new syscall or raw-syscall allowance is introduced.

The builder's td-mta service-login case runs in a new session through
`setsid(112)`, which takes no arguments, from one safe wrapper in `sys.rs`:
it needs no controlling terminal, as the deployed service has none. Its
only caller is `sandbox::new_session`, a pre-exec hook that first arms the
forked `Command` child to die with its parent (that child only, not its
descendants). A test pins each one's definition and single use across the
builder's shipped source, and proves the child leads its own session
without a terminal.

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

## 1. `td-kexec` — the guest kexec helper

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
  the device-bound volume key handoff (`td-install/ENCRYPTION.md`
  increment 6, "Boot and authority boundaries"), which the installed
  selector, td-boot, invokes for an encrypted volume, and
  `--fds-key-admit`, the same handoff that also appends the protected
  tier's 46-byte admission record from a second pipe as the archive's
  second member (increment 8d, "Verified account handoff"), through the
  same calls and the same std open and reads.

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

## 2. `td-netd` — the network bring-up daemon

The `td-netd` network bring-up daemon is confined to one raw entry
point, `syscall6` in `td-netd/src/sys.rs`, carrying exactly twelve
syscalls. Its confinement tests (`src/confinement.rs`, through
`td-source-scan`) pin each x86_64 number, every call site whole, every
named value a call site passes, and the asm block register for
register:

- `ioctl(2)` (16). Through `sys::ioctl`, the interface-config requests
  SIOCGIFFLAGS, SIOCSIFFLAGS, SIOCSIFADDR, SIOCSIFNETMASK,
  SIOCGIFHWADDR, SIOCADDRT and SIOCDELRT on an AF_INET datagram socket
  (SIOCDELRT takes only the limited-broadcast host route, so DHCP's
  broadcasts leave by the interface acquiring, and SIOCADDRT adds that
  route, the default route and, for a router outside the leased subnet
  as GCE's /32 leases have, a host route to it on the leased interface);
  that wrapper takes its request from the caller, so the tests pin its
  eight call sites, the one SIOCDELRT site's route and the router route
  whole, and the two requests `set_addr` may forward. And TCGETS/TCSETS,
  fixed to descriptor 0 over the kernel's 36-byte `struct termios` (§3's
  length), for `td-netd wifi join`'s passphrase prompt, which turns echo
  off and back on; ENOTTY leaves a piped standard input as it is.
- `socket(2)` (41) fixed to AF_NETLINK, SOCK_RAW|SOCK_CLOEXEC and
  NETLINK_GENERIC; `setsockopt(2)` (54) fixed to
  SOL_NETLINK/NETLINK_ADD_MEMBERSHIP with a four-byte group;
  `sendto(2)` (44) with no address, so to the kernel; `recvfrom(2)` (45)
  with MSG_DONTWAIT|MSG_TRUNC, refusing a datagram longer than its
  buffer and discarding one whose 12-byte `sockaddr_nl` is not the
  kernel's (port 0); and `close(2)` (3) of that socket on drop.
  `sys.rs`'s `GenlSocket` owns the descriptor and alone closes it; it
  derives nothing, so no copy can close it twice, and `fd()` lends the
  number only for `poll2`. nl80211 rides it:
  the watcher scans, connects, installs keys and authorizes the
  station, and EAPOL travels over nl80211's control port, so Wi-Fi
  needs no AF_PACKET socket either.
- `poll(2)` (7) over a fixed two-entry array: that socket and the
  owner's control listener.
- The one credential change, `sys::drop_credentials`, called once, from
  `privilege.rs`, before `up` or `watch` does anything else: `prctl(2)`
  (157) with PR_SET_KEEPCAPS, `setgroups(2)` (116) to the empty list,
  `setgid(2)` (106), `setuid(2)` (105), `capset(2)` (126) with version
  3's header and data words on the stack, and `prctl(2)` with
  PR_SET_NO_NEW_PRIVS, in that order. These calls change one thread, so
  `privilege.rs` refuses a process with a second one and the tests hold
  the crate to starting none, and to executing nothing. It reads
  `/proc/self/status` after, and refuses unless every uid and gid column
  is td-netd's, the supplementary groups are empty, the permitted and
  effective sets are exactly CAP_NET_ADMIN and CAP_NET_BIND_SERVICE, the
  inheritable and ambient sets are empty and no-new-privs is set. Below
  root there is nothing to change and none of this runs.

DHCP and DNS still ride `std`'s `UdpSocket`/`TcpStream`: bringing the
link up and an explicit limited-broadcast host route make the DHCP
broadcasts egress the chosen interface, so DHCP needs no AF_PACKET
socket. The owner's control socket is `std`'s `UnixListener`. td-fido's
`fido_aes.rs`, compiled in by `#[path]` for the WPA2 group-key unwrap,
forbids `unsafe` in its own crate; the confinement tests hold the
compiled copy to no `unsafe` and admit that one `#[path]` alone.

## 3. `td-init` — the boot-glue multicall

The `td-init` boot-glue multicall, whose one `syscall5` body in
`td-init/src/sys.rs` carries EXACTLY these twelve syscalls, one per
applet that safe `std` cannot reach: `reboot(2)` + `sync(2)`
(reboot/poweroff/halt), `mount(2)` + `umount2(2)` (mount/umount, and
switch_root's `MS_MOVE`), `chroot(2)` (switch_root), `setsid(2)` +
`ioctl(2)` (cttyhack and losetup), `sethostname(2)` (`hostname -F`, the
flag uutils lacks), `wait4(2)` (init, which as PID 1 must reap the
orphans a targeted `Child::wait` cannot see), `mknod(2)` — the tenth,
and the last privileged busybox job on the boot path — and `poll(2)`,
the eleventh, secret-line's wait over its two lines (below), and
`swapon(2)`, the twelfth, zram-swap's (below). Both
initramfs link `losetup` and `mknod`: the deployment's binds the
verified root, and the selector's binds `current`'s `root.erofs`
read-only to authenticate a staged selector update
(`td-install/ENCRYPTION.md` "Selector update"); that loop stays bound
until the selector's kexec, since no applet detaches one. The selector's
alone links `reboot`, whose `sync(2)` and `reboot(2)` the installed
selector runs once `update` completed a staged selector update without a
predicted protector; the deployment's links none. Each mounts devtmpfs on
`/dev` first thing, so `/dev/loop0` normally comes from the kernel; this is the fallback for
when the loop driver registered none, and it cannot come from a cpio
`nod` line because the devtmpfs mount shadows whatever was there. Unlike
`losetup` and `kill`, the busybox spelling here WAS build-time checked —
`INITRAMFS_APPLETS` names were swept against `busybox --list`, and that
sweep is emitted only while the list has something in it, which since
the td-sh flip it does not — so this is not that argument. What it buys
is narrower and real, and it is all about the ARGUMENT rather than the
call: `dev` is one integer with major and minor packed into disjoint bit
ranges, and a wrong packing is a well-formed node pointing at a
DIFFERENT driver, which `mknod(2)` creates and reports success for. So
the crate now has exactly one `dev_t` packing (`td-init/src/devt.rs`,
replacing the private copy `losetup` carried), an encode that REFUSES an
unencodable pair rather than truncating it, and a readback that stats
the created node and unlinks it — reporting BOTH failures if the unlink
also fails — unless the kernel agrees about both numbers. Same "nothing
observable distinguishes the wrong outcome" argument that made `losetup`
re-read its read-only flag out of sysfs. `mknod.rs` is the only
permitted caller of `sys::mknod`, asserted like `mount`'s and
`attach_loop`'s, because `mode`'s top bits are the node type and so
choose the driver class. Only BLOCK nodes are served; `c`/`u`/`p` are
refused, since nothing on td's boot path creates one and the type is the
part of `mode` that picks the driver. A THIRTEENTH syscall is an amendment
here. `ioctl(2)` is the one with SIX permitted requests — `TIOCSCTTY`
for cttyhack and getty, `LOOP_SET_FD` for the `losetup` applet,
`TCGETS`/`TCSETS` for the line settings getty applies and secret-line
silences and restores, `BLKRRPART` for partition rereads, and `TCFLSH`
for secret-line's input flush — each pinned by value, so widening that
roster is as reviewable as adding a syscall to it. Unlike the
two-request form this replaced, the roster is now ENFORCED IN CODE
(td-sh's shape, not td-util's per-wrapper one): a single `ioctl` entry
point in `sys.rs` refuses anything outside `IOCTL_REQUESTS` before
issuing, so a seventh request is an edit to a named array rather than a
new call site somebody has to notice. The six wrappers are pinned whole
in turn, because with one entry point the syscall-argument pin no longer
sees a request number: `TIOCSCTTY` reads its third register as the steal
flag, `LOOP_SET_FD` as a descriptor, the two termios calls as a pointer
the kernel copies 36 bytes through, and `TCFLSH` as the queue to
discard, fixed to the input queue. That length is the kernel's `struct
termios` (four flag words, `c_line`, NCCS=19 slots) and NOT glibc's
60-byte one, pinned for td-compositor's `WINSIZE_LEN` reason: the copy
has no length negotiation, so a buffer sized from the wrong header is an
out-of-bounds kernel write from code the compiler reads as safe.

The fifth request is `BLKRRPART` (0x125f, Linux `_IO(0x12,95)`).
`sys::reread_partitions` borrows one live File and fixes the third argument
to zero; no pointer, request or flag is supplied by its caller. Only
`partitions.rs`, through `td-init reread-partitions DEVICE`, may call it.
The applet accepts exactly one absolute path, refuses symlinks and non-block
nodes before opening, opens read-only with x86-64 `O_NOFOLLOW|O_NONBLOCK`,
and compares block type, device/inode and rdev across the open. The held
File owns the descriptor through the one request. Linux requires
CAP_SYS_ADMIN and rejects partition operands and a disk with open partitions.
Errors propagate; there is no forced unmount, retry, table write or fallback.

This is a privileged mechanism, not device admission or erase consent. The
caller owns the namespace, stable device topology and exclusion of other
users. The final-component checks cannot protect against hostile ancestor
replacement, hot removal or device-number reuse. Successful return reports
only the kernel's scan result, not agreement with a planned table; the caller
must read back the expected partitions before using them. The native
installation oracle checks its configured Btrfs UUID on the newly visible
partition, mounts it, requires EBUSY on a second scan while mounted, then
unmounts before a final successful scan. No host disk is used in these tests.
Confinement pins the fifth request's value, zero argument, borrowed-file
wrapper, sole caller and unchanged single instruction/allowance; harmless
non-block kernel tests require ENOTTY. The td-install formatter continues
to write through its whole-disk descriptor for both destination kinds;
publication from inside the formatter goes through its own loop surface
(§21), not this applet, which serves the separate mounted route.

The sixth request is `TCFLSH` (0x540b), for the console `secret-line`
applet (`td-install/ENCRYPTION.md` increments 6 and 7), which reads the
selector's recovery-key entry. Its argument is fixed by the wrapper to
`TCIFLUSH` (0): it discards the line's pending INPUT, typed and not yet
read, partial line included, and waits on nothing, so a line stopped by
flow control cannot hold it. `sys::termios_flush_input` borrows the
descriptor and takes no other argument; only `term.rs`'s `Kernel` calls
it, and `term::flush` is its one caller there, which `silence` uses after
its echo-off readback and secret-line after the restore of a line it did
not read; the confinement tests pin the value, the argument, the roster
entry, the wrapper and that caller. It replaced `TCSETSF` (0x5404), which
flushed input and then waited for pending output to drain, so a stopped
line would have held the applet: `TCSETSF` left the roster with no caller,
and the confinement tests refuse its name, `TCSETSW`'s and `TIOCGDEV`'s in
`sys.rs`. Every restore, and getty, stays on plain `TCSETS`.

`swapon(2)` is the twelfth syscall, zram-swap's alone, which the
desktop's td-svc table runs once at boot to make `/dev/zram0`, half of
`MemTotal` compressed with zstd, the machine's swap. Its one wrapper,
`sys::swapon`, takes only the path; the flags are the constant
`SWAP_FLAG_PREFER | 100`, so no caller can ask for discard or another
priority. `main.rs`'s `the_swap_is_pinned_whole` holds the flag word by
value, the wrapper's signature and body, and its one call:
`zramswap.rs` alone may call it, once, on `DEVICE_C`, which is
`c"/dev/zram0"`, at the priority constant the applet reads back. The
applet refuses a device whose `backing_dev` reads anything but `none`,
reads back the compressor and size it set, and writes the swap header
only through a descriptor whose block device number matches sysfs's
`zram0`; it then reads `/proc/swaps` back for the device, as a
partition, at priority 100. The kernel is built without
`CONFIG_ZRAM_WRITEBACK` and `CONFIG_HIBERNATION`, which the kernel recipe
holds off, so this swap
never reaches storage (td-secret/DESIGN.md, the memory rule). `swapoff(2)`
is not on the surface: nothing turns the swap off before power-off.

`poll(2)` is the eleventh syscall, secret-line's alone: in one loop the
applet waits for the first of its lines to complete a canonical record and
finishes each line's queued prompt bytes as the line accepts them. Its one
wrapper, `sys::poll`, is pinned whole: one or two descriptors, each a
`PollFd` built only by `PollFd::new` from a `BorrowedFd` of a line the
caller holds, events `POLLIN`, or `POLLIN` with `POLLOUT` for a line with
queued bytes, composed there and nowhere else, a timeout of -1, and the
kernel's 8-byte `struct pollfd` (an `int` descriptor and two `short`s,
`#[repr(C)]`) pinned by a size check as the termios length is, since the
kernel writes `revents` back through that pointer. More than two
descriptors, or none, never reach the kernel. `term::wait` is its one
caller, resuming an interrupted wait, so `secretline.rs` still names
nothing in `sys`. A `POLLHUP` reads as input whatever comes with it (a
hung-up terminal reports `POLLERR` beside it), so a hang-up is end of
input; `POLLERR` or `POLLNVAL` without it drops the line.

The selector initramfs links it, and nothing else does: the installed
selector's recovery flow, and since 8c its protected release (the TPM
PIN, another way's entry, the reseal's answer and new PIN, and a
security key's PIN), run it once per entry as td-boot's child and read
its line from the pipe (`td-install/ENCRYPTION.md` "Selector release"
and "Protected release"); the live selector, the same stock initramfs, never runs it,
and the image's shape check refuses it in the deployment initramfs or
the root. Its one operand is the prompt, 1 to 128 printable ASCII bytes,
and it takes no device operand. It refuses a stdout that is not a pipe
(a named FIFO is one; a socket, terminal or file is not), then chooses
its lines: `/dev/console`, which the selector's built-in command line
makes the serial console, and `/dev/tty1`, the first virtual terminal,
unless `/sys/class/tty/console/active`, read with std through td-init's
`console.rs` (which td-boot includes too), says `/dev/console` is the VT
or cannot be read or parsed, when `/dev/console` alone is the one line.
Each is opened read-write, `O_NOCTTY` and `O_NONBLOCK`. Every line's
settings are saved before any changes, so two names for one terminal
could never save silenced settings. Then, serial first, `term::silence`
patches the kernel's own bytes: it clears `ECHO`, `ECHONL`, `ISIG` (as
glibc's `getpass` does, so `^C`, `^\` and `^Z` are input rather than
signals that could kill or stop it with echo off), `IEXTEN` (so `^V`
cannot quote a newline into a record) and `EXTPROC` (as getty clears it,
so n_tty itself assembles the record), sets `ICANON` so the line
discipline keeps its erase and kill keys, sets `ICRNL` and clears
`IGNCR` and `INLCR` so a serial CR ends the record, and disables `VEOL`
and `VEOL2`. It applies that with `TCSETS`, reads back the whole buffer,
then flushes input with `TCFLSH`, discarding what was typed before; a
line that cannot be opened or saved is skipped untouched, one that
cannot be set or read back is restored, flushed and skipped, each with a
note to the line that remains, and with none left the applet fails. Only
then is the prompt queued on each line and written non-blocking: a write
that would block, is interrupted or is short leaves the rest for
`POLLOUT`, a write failing with `EIO`, `ENXIO` or `EBADF` drops the line
(restored, flushed, noted), and any other write error or a write taking
nothing abandons that line's queue. One read takes one whole canonical
record from the first line `poll` reports readable, the serial line on a
tie, into a heap buffer of 4096 bytes, n_tty's `N_TTY_BUF_SIZE`: n_tty
holds at most 4095 bytes of an unterminated line and still admits its
newline, so no record is longer and none is ever drained. A record of at
most 256 bytes and its newline, with no other newline, is the line; a
longer one, or one with a newline inside, is refused whole with its own
exit status, consuming nothing after it; one without a newline ended at
`^D` or a hang-up, and like an empty read it ends input with a third
status. On every path after echo went off `term::restore` writes each
line's saved bytes back with `TCSETS` and requires an exact readback,
every line, the one read included, is then flushed with `TCFLSH`, so no
unechoed digits stay queued there, a restore that fails never skipping
its flush, and each line gets one non-blocking attempt at a newline,
never waited on; only after every restore and flush is the line written
to the pipe, in one write, and the buffer is zeroed on every path. A
hang-up is end of input's status 3 unless the hung-up line then refuses
its restore, as a `vhangup`ed terminal answers `EIO`, which makes it 1
(a pseudo-terminal whose master closed can still take the restore);
td-boot halts on either. `term.rs` remains the only caller of the
termios, flush and poll wrappers, through its `Termios` trait and
`wait`, whose kernel implementations are the one place they are named;
the applet's tests drive the two-line order through scripted lines and
the canonical reading, both lines, a stopped line and its resumption
through real pseudo-terminals, opened through td-pty's PTY requests (§29)
as a test-only dependency because this roster has none. The confinement
tests pin that `secretline.rs` names nothing in `sys`, opens its two
fixed names with exactly those flags, saves before it silences, restores
before it flushes, and writes its line only to the duplicated pipe.
Residuals: zeroing is best effort in safe Rust, the kernel's tty and
pipe buffers keep their own copies, and with no signal handler on this
surface a signal sent from elsewhere that kills the applet while echo is
off leaves its lines silent until something sets them again, in the
selector at most until `kexec` or reset.

The selector-only `boot-menu` applet reuses these termios requests through
`term.rs`; it adds no syscall or request. It saves both fixed console names
before changing either. `term::menu` starts with the secret-line patch,
clears `ICANON` and software flow control (`IXON`, `IXANY`, `IXOFF`), and
sets `VMIN=1`, `VTIME=0`. It preserves baud and all unnamed bytes, applies
and reads back the full kernel buffer, then flushes old input. Failure
attempts restore and flush. All exits restore and flush every changed line.
Its safe std nonblocking I/O loop sleeps 20 milliseconds between turns;
`poll` remains secret-line's alone. A stopped output retains at most the
current partial frame and one latest complete frame. The applet accepts
only a fixed default index and one or two bounded printable ASCII labels,
never a terminal path or escape sequence. Its stdout reports only automatic
selection or one index. The crate scan now includes `bootmenu.rs`; confinement
continues to restrict every termios/flush call to `term.rs`.

`TCGETS`/`TCSETS` arrived with the `getty` applet, which is what took the
LAST busybox name off the image — the tty setup half of the login chain,
where `login` and `su` had already moved to td-login and `sh` to td-sh. What
that applet needs beyond a session is a line a person can type on, and
`term.rs` is the only module that knows what a `termios` byte means: it
never CONSTRUCTS one, patches named bits into the kernel's own bytes, and
compares the whole 36-byte readback against exactly what it computed, so a
byte the patch never named moving is a failure too. The bits are the ones
whose absence makes a line unusable rather than a full `sane`: canonical
input, echo, signal generation and visible erase; `OPOST`/`ONLCR` (without
which every line staircases); `ICRNL` with `IGNCR` clear (without which
Enter never terminates a line); 8N1 with `CREAD`; `CLOCAL` for `-L`; and the
control bytes a canonical line needs, `VMIN`/`VTIME` among them because a
leftover raw configuration carries `VMIN = 0`, under which `login` reads
end-of-file at once. The failure this exists for is a shell that took raw
mode and died before its restore ran: the next session on that terminal
echoes nothing and submits no line, and nothing in the boot reports it.

The line SPEED is the one field a refusal would be wrong about, and it gets
a three-way answer rather than a check. A serial line programs its divisor
from `CBAUD`; a virtual console has no speed and ignores the field. Refusing
the second case would make the applet unusable on `tty1`, which a graphical
image wants, and accepting it silently would hide a serial console left at
the wrong speed — a console that prints garbage. So the readback tells "took
it" from "left it exactly as found" and reports the latter on stderr, while
a THIRD speed, neither asked for nor kept, is an error naming the field.

`TIOCSCTTY` is where getty deliberately DIVERGES from the applet it
replaces. busybox getty re-acquires the terminal with `TIOCSCTTY(1)`, a
steal; td-init passes the same pinned `NO_STEAL` 0 cttyhack does, so a
terminal a LIVE session still holds is EPERM. Where the two applets then
differ is what that means: cttyhack degrades and execs anyway, because a
shell without job control beats no shell, and getty REFUSES —
the caller asked for a login session on this terminal, and one with no
controlling terminal is a session where Ctrl-C reaches nothing and
`login`'s child cannot be signalled. Refusing is also what the shipped
`/etc/tty-session` is written around: its `getty … && td-svc reboot`
short-circuits, so the supervisor restarts the greeter rather than powering
the machine off as though the operator had logged out.

`losetup` is why `td-boot` no longer runs any third-party program:
attaching the verified root loop had rested on busybox existing at an
absolute path and parsing `-r <device> <file>` as expected, with
nothing tying the two together, so dropping that applet would have stopped
every boot with no build-time complaint — the same argument that moved
`kill(2)` into td-svc. `LOOP_SET_FD` rather than `LOOP_CONFIGURE`
deliberately: its argument is the backing descriptor, an integer, where
`LOOP_CONFIGURE` would need a `struct loop_config` laid out by hand, and a
field at the wrong offset is a kernel operation invisible at the call
site. Read-only is not passed as a flag but follows from the descriptor
td-boot verified and handed over, which is why it cannot be forgotten the
way `-r` can; `losetup.rs` then reads it back out of
`/sys/dev/block/<major>:<minor>/ro` — by the number off the OPENED device,
not by the path string, so the answer cannot be about a different device
than the one the ioctl went to — and refuses unless the kernel agrees,
because nothing observable distinguishes a read-only loop from a writable
one at attach time and a writable loop over the verified root is a root
whose contents no longer match the hash that admitted it. `mount(2)` was
restricted to `MS_MOVE` until the `mount`/`umount` applets landed; they
need the real flag word, so the restriction moved from the syscall to
`td-init/src/mount.rs`, the only module that composes one. Because the
flags are a runtime parameter now rather than a frozen constant, FOUR
assertions replace the old call-site pin, and between them they are the
confinement: `sys.rs` declares exactly thirteen `MS_*`/`MNT_*` constants
and no more; each is value-pinned; the option table's BITS must each be
one of them (so a bare `0x4000` cannot reach the kernel); and no module
but `mount.rs` — plus `switch_root`'s two `MS_MOVE` moves — may name one
or call the two wrappers. That amendment is what lets both initramfses and
`/etc/inittab` mount without busybox, and the `LOOP_SET_FD` request above
is what lets `td-boot` attach the verified root loop without it — so
nothing td-boot runs is a third-party program any more but D6's
td-luks, with which the deployment initramfs opens an
encrypted volume (`td-install/DESIGN.md` D6). Neither
initramfs packs the multicall, and since `getty` became an applet here
neither does the real root: that used to be a claim about the ARCHIVES
alone, because the greeter unit respawned busybox's `getty` every boot,
and it now holds for the whole image. Nothing td runs is a third-party
program bar the Rust userland it builds from source.

Deliberately NOT in that surface:
`pivot_root(2)` (it fails on the initramfs rootfs, so switch_root moves
the mount as util-linux and busybox do), `fork`/`execve` (`Command` plus
the safe `CommandExt::exec` cover both), `dup2` (`Stdio::from(File)` wires
the console), and any signal handler — which is why td's init supports no
`ctrlaltdel`, `shutdown` or `restart` inittab action. A THIRTEENTH syscall,
a new `MS_*` bit, or a second scoped `#[allow]` is an amendment here;
`td-init/src/main.rs`'s confinement tests assert all three against the
crate's own source, since the compiler alone cannot.

## 4. `td-login` — the credential multicall

The `td-login` credential multicall (`login` and the `exec-*`
subcommands; there is no `su`), whose one `syscall2` body in
`td-login/src/sys.rs` carries EXACTLY three syscalls —
`setgroups(2)`, `setgid(2)`, `setuid(2)` — issued once each, in that
order, from the single `creds::apply`, which then re-reads
`/proc/self/status` and refuses to `exec` unless the kernel agrees with
what was asked for. This one is NOT reachable through safe `std`:
`CommandExt::groups` is unstable (`feature(setgroups)`), so the only
stable behaviour drops every supplementary group, and `std` applies
credentials in a forked child where nothing can read back what took — and
the readback is the defence, because a `setuid(2)` issued before
`setgroups(2)` starts a working session that silently keeps the previous
holder's groups. Deliberately NOT in that surface:
`getuid`/`getgid`/`getgroups` (`/proc/self/status` answers all three and
has to be read anyway), `setresuid`/`setreuid` (a second way to set the
same thing is a second way to get it wrong), `execve` (safe
`CommandExt::exec`), and `umask`. `td-login/THREAT-MODEL.md` is the
normative specification for that crate and its confinement tests assert
what it says — including the ORDER of the three calls, which no compiler
checks; a fourth syscall, or relaxing the fail-closed authentication
policy, is an amendment there AND here.

Before those credential calls, uid 1000 attempts to join its fixed delegated
session cgroup through safe filesystem writes and exact `/proc/self/cgroup`
readback. Failure is diagnosed without withholding the console; td-jail still
fails closed unless the placement succeeded. No caller selects the path, and
this adds no syscall to the unsafe roster.

## 5. `td-svc` — the service supervisor

The `td-svc` service supervisor, whose one `syscall2` body in
`td-svc/src/sys.rs` carries EXACTLY ONE syscall — `kill(2)` — reached only
from the single `send_signal` in `supervise.rs`. td-svc
`#![forbid(unsafe_code)]`d until it took this, and shelled out to the
uutils `/bin/kill` instead; that traded an `unsafe` block for something
worse. The supervisor's ability to stop ANYTHING became a runtime
dependency on a third-party multicall existing at an absolute path and
reading `-<pgid>` as a process group rather than as a flag, with nothing
tying the two together — dropping `kill` from the image's applet list
would have left every `stop`, every `restart` and the whole ordered
teardown silently unable to signal, with no build-time complaint. It also
cost a `fork`+`exec` per signal on the shutdown path and made seven of
td-svc's own stop-path tests skip on any host lacking `/bin/kill`, so the
code most needing coverage was the code least often run. Deliberately NOT
in that surface: `killpg(2)` (it is `kill(2)` with a negated argument),
the `rt_sig*` family (td-svc installs no handlers, and DESIGN.md §5 turns
on there being none), `getpid`/`getpgid`/`getsid` (`/proc` answers those,
and I3 requires reading it anyway), and `waitpid`
(`Child::wait`/`try_wait` cover it). A SECOND syscall is an amendment
here; `td-svc/src/main.rs`'s confinement tests assert the roster and its
one value-pinned number, the whole `asm!` block including which register
each argument lands in, that the crate names the unsafe lint exactly
twice, that the entry point is private to `sys.rs` and named nowhere else,
that `send_signal` is the wrapper's only caller, and that NOTHING imports
out of `sys` — an alias would give the one audited call a name none of
those scans looks for. `sys.rs`'s own tests then issue the syscall,
because every assertion above is about source TEXT and a `kill` that
returned `Ok(())` without issuing anything satisfies all of them.

Everything else td-svc needs is still reachable through safe `std`, which
is what keeps that surface at one. That includes cgroup-v2 delegation:
PID 1 mounts the hierarchy through the existing audited mount applet, while
td-svc creates cgroups, enables controllers at the root exception, and
changes ownership through safe filesystem APIs. This includes the `cpu`,
`memory`, and `pids` controllers; no controller operation adds an unsafe call.
The early OOM killer (`td-svc oom-watch`, `oom.rs`) adds no call either: it
kills a whole instance leaf by writing `1` to its `cgroup.kill`, and one
process of a `session` leaf through the same `send_signal`, with
`SIGKILL`, to a pid above 1 whose start time it has just read back.
`send_signal_has_one_borrower_and_it_kills_a_checked_pid` holds oom.rs to
that one call and every other module but supervise.rs to none.
`td-svc/DESIGN.md` is its normative
specification, recording both that and the invariants no compiler checks
(no `pre_exec`, liveness read from `/proc` rather than inferred from an
exit status, and a console that is neither skippable nor indefinitely
delayed).

## 6. `td-compositor` — the software Wayland server

The status worker issues x86-64 `fstatfs(2)` (138) through the same
instruction on an open directory for `/var/home`. The kernel writes its
120-byte result into fifteen initialized native words. The worker reads
the available block count and fragment size to display free space.

The `td-compositor` software Wayland server, whose one `syscall5` body in
`td-compositor/src/sys.rs` carries `recvmsg(2)` for wl_shm, clipboard and
demo-client keymap SCM_RIGHTS reception, `close(2)` for discarded raw
descriptors and owned clipboard endpoints, and `sendmsg(2)` for the
td-native demo client's wl_shm pool descriptor, the server's wl_keyboard
keymap descriptor, and the transport selftest. Stable Rust exposes no
stable ancillary-data API. The bounded parser records the first content or
policy refusal, including an unsupported kind, invalid rights-payload width,
or negative descriptor, but continues over valid framing. Any recognizable
SCM_RIGHTS descriptors that the kernel already installed are collected and
closed before the receive is refused. A structural framing error instead
closes everything collected through the last trusted boundary and returns
immediately because later records cannot be identified. That parser, the
message headers and the receive and send loops are `td-secret/src/scm.rs`,
one safe file with §12's module, mounted beneath this `sys.rs` (staged at
`secret/scm.rs` for the target build). It names no syscall, number, flag or
adoption: it reaches the kernel only through this module's two pinned
wrappers, `recvmsg` with `MSG_CMSG_CLOEXEC` into a 1024-byte control buffer
and `sendmsg` with no flags (Rust ignores SIGPIPE, so a departed client is
the EPIPE `write_peer_disconnected` names). The `syscall5` body
also carries `getsockopt(2)` once per
accepted private-portal connection, with level fixed to `SOL_SOCKET=1`, option
fixed to x86-64 `SO_PEERCRED=17`, and an exact 12-byte `[u32; 3]` result. The
wrapper refuses a different returned length and exposes only the uid word;
`server.rs` has one pinned caller and accepts only portal UID 991 before
allocating a private client slot. The dedicated compositor admits the compiled
human UID 1000 on its public Wayland, control and readiness sockets, and on
public Wayland also the compiled live installer UID 990 and the deployment's
application UIDs, through one pinned `session.rs` caller of the same peer-uid
wrapper. For a public Wayland client that can own a force-quit target,
`quit_target.rs` reads the peer UID and calls the fixed `SO_PEERPIDFD=77`
wrapper. The kernel supplies a four-byte descriptor, adopted through the
existing received-descriptor wrapper. The peer pidfd must still name the
same live process after the compositor opens its procfs directory. The private
portal listener uses its separate UID-991 check, not that human admission.
These sockets use mode 0666 under compositor-owned directories; the
credential check precedes protocol reads, writes and slot admission. Host development retains private
mode-0600 sockets. No new syscall, request, or scoped allowance is added.
Stable `std` exposes neither Unix peer credentials nor a
safe wrapper for this option. It also carries `fcntl(2)` with only `F_GETFL=3`
and `F_SETFL=4`: `conn.rs` temporarily adds x86-64 `O_NONBLOCK=0o4000` while
the bounded clipboard writer drains one destination, then restores the exact
prior status word. This closes the indefinite-write denial of service without
holding a registry lock across I/O; another command, caller, or flag is an
amendment here. The surface also carries `ioctl(2)`. td-term's four PTY
requests (`TIOCSPTLCK`, `TIOCGPTPEER`, `TIOCSWINSZ`, `TIOCGWINSZ`) left this
surface when the terminal became its own program on td-ui; the compositor
owns no terminal, and its allow-list refuses those numbers like any other.
Two requests serve the ABSOLUTE pointer:
`EVIOCGABS(ABS_X)`/`EVIOCGABS(ABS_Y)` (0x80184540/0x80184541), reached only
from `input.rs`. A tablet reports a position in its own units, so mapping
one to a screen needs the device's declared range, and nothing but this
ioctl reports it — `/sys` carries which axes exist but not their bounds, and
guessing would put the pointer somewhere other than where the operator is
pointing. It is asked at open, and again only where an answer can have gone
stale without a report saying so — a tablet's recovery, which a
`SYN_DROPPED` and a button overflow both reach, since each discards a report
this crate never sees the axes of; the SPAN is a property of the device
rather than of any report, so nothing asks per frame. A device that refuses
it is relative, which is the ordinary case and not an error. It carries out
four of the six words: the two bounds; `value` — where the axis IS at the
moment it is asked, which is the only account of a device's position before
it has reported anything, and which the kernel needs because it omits an
axis whose value has not changed; and `resolution`, the units per millimetre
that scale a touchpad's finger travel. The argument is pinned. `EVIOCGABS`
copies `sizeof(struct input_absinfo)` — 24 bytes, six `__s32` — through the
pointer, and it takes that length from the MINIMUM of the REQUEST NUMBER's
own size field and its own `sizeof`. Half of that is protective, and the
half that is not is the reason the two must be pinned TOGETHER: an oversized
number cannot make the copy longer, but a buffer shortened without the
number is 24 bytes written into less — an out-of-bounds kernel write from
code the compiler reads as safe. Both numbers encode that same 24 and a test
checks it against `ABSINFO_WORDS`, so the two cannot drift apart. The axis
is named by an ENUM rather than by a number at the call site, td-sh's
`Disposition` shape: the two requests differ in one nibble, and a caller
free to compose one could compose a third. Its buffer is an `[i32; 6]`, a
layout the language guarantees, so its field ORDER is a tested function —
`value`, `minimum` and `maximum` are three ADJACENT words of the same type,
so an index off by one is a well-formed position and range that maps every
report to the wrong part of the screen, with nothing observable to say so.
Five more requests joined that roster for DRM/KMS DISCOVERY, reached only
from `drm.rs` — a second disjoint module on this surface, and not a widening
of the pointer's. `DRM_IOCTL_VERSION` (0xc0406400) asks which driver is
behind a card node; `DRM_IOCTL_MODE_GETRESOURCES` (0xc04064a0) asks what it
has; `DRM_IOCTL_MODE_GETCONNECTOR` (0xc05064a7) and
`DRM_IOCTL_MODE_GETENCODER` (0xc01464a6) ask about one connector and one
encoder. `APPLICATIONS.md` §M's first row is a DRM/KMS output backend, and
these four are the half of it that only READS: none of them modesets or
allocates.

The fifth exists because "reads only" was not true of the OPEN.
`DRM_IOCTL_DROP_MASTER` (0x641f) writes nothing to a display; it gives back
authority this process is handed without asking for it. `drm_master_open` in
`drivers/gpu/drm/drm_auth.c` makes the first opener of a PRIMARY node the DRM
master whenever `dev->master` is NULL, and an in-kernel client — fbcon, fbdev
emulation — never sets it, so on a td image the plain `open` of
the selected card IS the acquisition. What holding it costs was stated too
strongly here for two landings and is now stated exactly: the framebuffer
console keeps painting, because `drm_fb_helper_fb_dirty` commits the damage
whatever its vblank wait does: it waits only on a CRTC showing the fbdev
framebuffer, none while another master's framebuffer is up, and ignores the
`-EBUSY` that wait returns under a foreign master (`drm_fb_helper.c:325-327`,
`:339`); what a foreign master actually blocks is any OTHER process becoming
master (`drm_auth.c:260`) plus the `setcmap` and `pan_display` fbdev ioctls
(`drm_fb_helper.c:953`, `:1337`).
An earlier revision of this section reasoned from the absence of
`SET_MASTER` and concluded discovery took no mastership; that was exactly
backwards, and two reviewers caught it. `open_card`, the one path that opens
a card, drops the mastership the open granted, and the confinement test pins
the DROP rather than the absence of the SET. The one place mastership is
TAKEN is then the backend's explicit `SET_MASTER`.

Three more joined for the MAPPING landing that followed. `MODE_CREATE_DUMB`
(0xc02064b2), `MODE_MAP_DUMB` (0xc01064b3) and `MODE_DESTROY_DUMB`
(0xc00464b4) allocate a scanout-sized buffer, report the offset to map it at,
and free it. They are what makes `mmap` unavoidable and the mapping class
below real; the section on it records what landed against the shape budgeted
in advance.

Five more joined for the MODESET landing that followed, and this is the group
that CHANGES WHAT IS ON SCREEN. `SET_MASTER` (0x641e) is the authority for the
rest: opening a primary node already grants mastership when `dev->master` is
NULL and `open_card` gives it straight back, so `open_kms` re-takes it
deliberately and holds it for the KMS backend's life; the backend's teardown
gives it back with `DROP_MASTER` after restoring the CRTC.
`MODE_GETCRTC`/`MODE_SETCRTC` (0xc06864a1/0xc06864a2) read and write one CRTC's
mode, framebuffer and connector set, both carrying the 104-byte
`drm_mode_crtc`; `MODE_ADDFB2` (0xc06864b8) registers a buffer as a scanout
framebuffer and `MODE_RMFB` (0xc00464af) unregisters one, and `RMFB`'s size
field is 4 rather than a struct's because it takes a bare `unsigned int`.

Once the backend's framebuffer is on the primary plane, the fbdev console's
damage stops reaching the screen: `drm_atomic_helper_dirtyfb` skips every
plane whose current framebuffer is not the one being damaged
(`drm_damage_helper.c:168`), so the console commits its updates to a buffer
nothing scans out. That is the accepted cost of driving the card; the serial
console is the recovery path, and `drm_lastclose` restores fbcon when the
compositor's descriptors close.

The earlier one-shot `probe-drm`, `probe-kms` and `probe-flip` subcommands,
and the borrowed `Modeset`/`Flip` guard family and bounded non-blocking flip
wait only they used, are gone: they would contend with the running
compositor for mastership. Their removal deleted no syscall, request or
scoped allowance, since the backend issues every request they did. Boot
evidence is now the compositor's own `TD-COMPOSITOR-KMS-READY` and
`TD-COMPOSITOR-FLIP-OK` lines.

`MODE_PAGE_FLIP` (0xc018_64b0) joined for the landing after that, and it is
the fourteenth DRM request in the roster. It carries the 24-byte
`drm_mode_crtc_page_flip`, which is four `u32` and a `u64`; the kernel's own
handler takes the wider `drm_mode_crtc_page_flip_target`, but the request
number is sized for the narrower struct and the repurposed field is read only
under a `TARGET` flag this crate never sets, so the narrower one is what must
be sent and its reserved word must be zero.

The `u64` is the whole reason this request was worth an increment of its own.
`user_data` goes in with the flip and comes back in the completion event, so a
page flip is SELF-IDENTIFYING: a caller with two frames in flight can tell
which one completed without keeping a side table and without assuming
completions arrive in the order frames were queued. The compositor's
`OutputEvent`/`Submission` pair recorded "an identity neither carries" as the
blocker for consuming completions; the identity was in the ABI the whole time,
and `FrameId` is the newtype that keeps it from being a bare integer.

Reading those completions adds NO syscall surface. They arrive on the card
descriptor as ordinary readable bytes, so `File`'s own `read` serves: the
backend blocks in it on a `dup` of the card from a thread of its own, and no
`fcntl` touches the card. The parser is byte-at-a-time through `get` rather
than a cast over the buffer: the bytes come from a `Vec<u8>` with no alignment
guarantee, an
event shorter than its header must be refused rather than advanced past, and
an event type this build has never heard of is stepped over by the length it
declared rather than by any assumption here.

`MODE_SETPLANE` and `MODE_ATOMIC` now hold the ABSENT role. That stand-in has
moved twice — `SETCRTC` until the modeset landing rostered it, `PAGE_FLIP`
until this one did — and the movement is the test working rather than
churning: a request named "not ours" after it is admitted asserts nothing while
still passing. The two that inherit it are the next real steps, not arbitrary:
`SETPLANE` puts a buffer on an overlay plane, which is what direct scanout of a
dmabuf needs, and `ATOMIC` commits a whole display state at once, which is what
replaces this legacy modeset-and-flip pair once more than one plane is in
play.

Every rostered DRM request is pinned for `EVIOCGABS`'s reason, arriving at it
a third way.
`_IOC` packs the argument's SIZE into bits 16..30 of a request number, and the
kernel copies exactly that many bytes through the pointer, so each number
states the layout of the struct it is issued with: a Rust `#[repr(C)]` that
drifts from its request is an out-of-bounds kernel write through code the
compiler reads as safe. A test extracts that size field from each of the four
and compares it to `size_of` of the struct, and a second test writes out the
kernel's own byte counts — 64, 64, 80 and 20 for Linux 7.3.1 on x86-64 —
rather than deriving them from the request numbers, because deriving them
would let both sides move together. `DrmModeInfo` is pinned at 68 bytes in
that second test for a reason no request number can express: it is never an
ioctl argument but the ELEMENT of the array `modes_ptr` points at, so its size
is the kernel's copy STRIDE, and a drift there walks a 68-byte record across a
differently-sized slot.

Two properties of these four are unlike the evdev requests. They are issued
through a SECOND entry point, `drm_ioctl`, which retries `EINTR` and `EAGAIN`
up to a bounded count: `drm_ioctl` in the kernel takes the mode-config lock with
`mutex_lock_interruptible`, so a restart is an ordinary answer rather than a
failure, which is why libdrm's own `drmIoctl` is a loop. Bounded rather than
unbounded, because a device answering `EAGAIN` forever is a broken device and a
compositor that hangs in discovery never gets to say so. That second entry
point shares the ONE allow-list — it calls the same `ioctl_checked` — so the
roster remains one list rather than two. And three of the four are two-call
requests, where the first asks a COUNT and the second offers buffers sized from
it: a count read from the device is then used as an allocation length, so each
is checked against a ceiling (64 objects of a kind, 256 modes) before anything
is allocated from it, and a fill reporting more than it was given is retried
rather than believed, since the kernel copies a connector's mode and encoder
arrays all-or-nothing.

The request roster is enforced in code, not only in a test — one
allow-list refuses anything outside the seventeen before either entry point
issues the syscall. Received Wayland descriptors preserve
the exact open-file description installed by SCM_RIGHTS. Reopening a regular
file checks inode permissions again and can fail across the compositor/human
UID boundary even though the receiver owns a valid descriptor.
`sys::take_received` consumes that number through the existing `ReceivedFd`
owner and its one `into_file` conversion. The conversion's scoped allow calls
`File::from_raw_fd`; `ManuallyDrop` suppresses the raw owner's close after
File assumes sole ownership. This adds no syscall or scoped allowance to the
compositor. The source-pinned consumers are `conn.rs` for keymaps,
`server.rs` for SHM pools, and `client.rs` for the shipped descriptor selftest.
Each removes the number from its raw disposal queue before adoption and uses
positional reads, preserving shared offsets.
Server-routed clipboard endpoints retain an opaque `TransferEndpoint` File
owner, consuming their received descriptor through the same pinned
`ReceivedFd::into_file` conversion in `server.rs`. A VM export can supply a
native owned Unix socket endpoint without raw adoption; an imported selection
consumes its destination File in the existing bounded clipboard writer. The
client-side selection conversion was td-term's and left with it; the
compositor's own clients adopt no selection endpoint. No registry or runtime
lock spans endpoint I/O. The VM worker may call exactly the bounded
`conn::write_clipboard` helper; its source pin refuses every other reach into
that Wayland transport module. This changes no syscall or unsafe allowance.
Deliberately
NOT in that surface:
framebuffer and evdev
READING (ordinary files — every input REPORT td acts on arrives as bytes off
a `File`; the one thing that does not is the POSITION a resync reads, since
`EVIOCGABS` answers `value` beside the bounds and a tablet's recovery frame
publishes it, which is a cursor move that came through this surface rather
than through a file; a touchpad's recovery publishes nothing, and its
`resolution` scales how far a finger moves the cursor), Unix socket setup and
byte I/O (`std`), mmap (wl_shm
pixels are copied with `FileExt`; the mapping hardware rendering will need is
anticipated below rather than present), device ownership (safe `td-seatd`),
or any terminal control: the compositor starts processes only through
`Command`. Nor, on the evdev side: `EVIOCGABS` for any axis but X and Y
(a pressure or tilt axis is not a place on a screen, and the request number
is composed from the axis, so serving one would mean composing them);
`EVIOCGBIT`/`EVIOCGNAME`/`EVIOCGPROP` (which axes a device HAS is answered
by whether `EVIOCGABS` reports a SPAN — the call itself succeeds for every
axis on a device that has an absinfo table at all, zeroed where it has none
— its name by `/sys`, and whether it is a touchpad by the `properties` and
`capabilities/key` bitmaps `/sys` prints); and `EVIOCGRAB`, which would
take a device away from everything else on the machine — td's compositor
owns the console outright, so there is nothing to take it from, and a grab
that outlived a crash would leave a keyboard nothing can type on.
`td-compositor/DESIGN.md` is the normative UI-stack
specification. Its confinement tests pin the allow count, assembly body,
syscall numbers, callers, and absence of unsafe from every other module;
adding another syscall or scoped allow is an amendment there AND here. The
syscall families are pinned to their modules: transport to
`client.rs`/`conn.rs`/`server.rs`, absolute
axis queries and evdev clock selection to `input.rs`, peer authentication
to `server.rs` and `session.rs`, DRM to `drm.rs`, and the monotonic cutoff
to `runtime.rs`. The runtime has two total `sys::` references to the same monotonic-clock
wrapper: one after ordinary-screen restoration and one after complete
trusted-prompt presentation. Session policy has one pinned peer-UID
reference. No other module may
reach a syscall wrapper, but for sys.rs's own child `scm.rs`, whose one
pinned import reaches only `recvmsg`, `sendmsg`, `close_raw`, `raw_errno`
and `CONTROL_CAPACITY`.
`conn.rs` is the demo client's transport, extracted from `client.rs`; the
descriptor queue is intrinsic to that connection. A `Connection` is
crate-visible, though, so a module could reach `sendmsg`/`recvmsg` through
one without ever spelling `sys::` — which is all the caller scan looks for.
The transport's USERS are therefore pinned by that same test to `client.rs`
and `conn.rs`, and a module joining that roster is an amendment here, as a
new caller is. td-term's Wayland client, the roster's other user, left with
the terminal for td-ui's transport (§19), and with it the detached reading
half and the client-side selection adoption it needed. The demo client's
keymap descriptor is claimed with `Connection::take_fd` and validated by
`conn::verify_keymap`, both in the module the roster already names.

### The mapping class

This subsection was written as an ANTICIPATION, before the code existed,
because `APPLICATIONS.md` §M asked for it. The code now exists, and what
follows is kept in the order it was written — the reasoning first, then what
actually landed against it — because the point of writing a shape down in
advance is lost if the record is rewritten to match the result.

The anticipation, unchanged: the DRM/KMS output backend that
replaces `/dev/fb0` cannot keep the no-mmap property — a dumb buffer has no
`write(2)` path, so pixels enter through a mapping of the card descriptor —
and the roster's current phrasing does not describe what that needs. Writing
the shape down now is what lets the author of that landing amend a plan
instead of bending around a rule.

It is a new CLASS rather than a thirteenth syscall on an existing one. Every
surface in this file is a syscall-instruction one-shot: the unsafe begins at
the instruction and ends when it returns, and what returns is a number that
safe code then owns. §11's perf ring is the one mapping already rostered and
it is not this shape either — `Ring` copies bytes out before they leave the
module, so no pointer and no borrowed region escapes `sys.rs`, which is
exactly why "owns the pointer accesses into the perf ring mapping" was
enough to describe it. A scanout target inverts that. The mapping IS the
destination: the renderer writes pixels INTO it, so a slice over
kernel-owned memory must cross a module boundary and stay valid while the
frame is drawn. Neither "one instruction" nor "nothing escapes the module"
covers a lifetime-carrying mapping, and a class nobody named is a class
somebody adds quietly.

What the amendment must budget when it lands:

- `mmap(2)` and `munmap(2)` join surface #6. `mmap` is pinned to a shared
  read/write mapping of one owned card descriptor at the kernel-reported
  offset and length of a dumb buffer this crate created; `munmap` receives
  only the owned pair. That is §11's pinning, for §11's reason.
- One region type owns the pair. Its length is the length the mapping was
  created with, held in the type rather than recomputed at each use. A length
  that can drift from its mapping is an out-of-bounds write the compiler
  reads as safe — the `EVIOCGABS` buffer's failure mode, one layer up, and
  the reason that request number and `ABSINFO_WORDS` are pinned together.
- `Drop` unmaps, nothing else does, and the type is not clonable: the
  region's lifetime is the value's, which is the property its name claims.
- The borrowed slice is the only way out. No raw pointer reaches the
  renderer, and the borrow cannot outlive the guard — the `ReceivedFd` and
  `BorrowedFd` guard style this section already uses for descriptors,
  applied to bytes instead.
- Confinement tests pin the allow count, both syscall numbers, the single
  owning module, the single construction site, and the length, exactly as
  the descriptor guards are pinned today.
- A dmabuf that must be CPU-read needs `DMA_BUF_IOCTL_SYNC` bracketing the
  access. That is a seventh value-pinned `ioctl` request, not a widening of
  the entry point to caller-supplied requests, and it is named here so the
  count is right when it arrives rather than discovered in a diff.

What landed, against each budgeted item:

- `mmap(2)` and `munmap(2)` joined this surface. `mmap` is issued once, from
  `drm_map_dumb`, as a `PROT_READ | PROT_WRITE`, `MAP_SHARED` mapping of one
  owned card descriptor at the offset `DRM_IOCTL_MODE_MAP_DUMB` reported for a
  buffer this crate created with `DRM_IOCTL_MODE_CREATE_DUMB`. `munmap`
  receives only the owned pair, from `Drop`. The protection and visibility are
  constants, not parameters, so this is one scanout target rather than a
  general mapping facility.
- `MappedRegion` owns the pair. Its `length` is the length `mmap` was called
  with; both come from the single construction site, so there is no second path
  on which they could disagree.
- `Drop` unmaps and nothing else does. The type is neither `Clone` nor `Copy`.
- `bytes_mut` lends a slice and no pointer escapes. It is the crate's ONE
  `core::slice::from_raw_parts_mut`, and the confinement test pins that count.
- Confinement tests pin the allow count, both syscall numbers, the single
  owning module, the single construction site, and the length. `drm.rs` is
  pinned as naming neither `SYS_MMAP`, `SYS_MUNMAP` nor `from_raw_parts`.
- `DMA_BUF_IOCTL_SYNC` did NOT arrive and is still named here for when it
  does. Nothing in this increment reads a dmabuf.

One more arrived with the KMS BACKEND, and it is an allowance rather than a
body: `unsafe impl Send for MappedRegion`. The backend is owned by the
compositor's runtime, which crosses threads behind its lock, and a raw
pointer field makes the region `!Send` by default. It is sound for the
reasons the region type already holds. It is the sole owner of one
process-wide mapping that is not tied to a thread. Its bytes are reached
only through `bytes_mut(&mut self)`, so moving the owner moves the only way
in. And `munmap` from any thread unmaps the same pair. `Sync` is
deliberately NOT implemented: a shared reference lends nothing, and nothing
needs one. The confinement test pins the impl by its exact text, the
allowance count at five, and the absence of `Sync`. It adds no syscall, no
request and no second construction site; the backend maps two buffers
through the same `drm_map_dumb`, each owned by its own region.

Two things this increment adds that the anticipation did not name, both
recorded because they are the kind of detail a plan written in advance
misses. First, `mmap(2)` takes six arguments and every existing body took
five, so `syscall6` is a second `core::arch::asm!` body rather than a widened
first — the alternative was appending a zero at seven call sites that this
crate's tests pin by exact text. Second, `ScanoutBuffer` releases in a
deliberate ORDER — the region unmaps, then the framebuffer is unregistered and
the GEM handle freed — expressed as field declaration order with no `Drop` of
its own, because a type's own destructor runs BEFORE its fields are dropped and writing the release there
would have inverted exactly the order it was meant to guarantee. A confinement
test pins both halves.

That ordering is hygiene, not a kernel requirement, and an earlier revision of
this paragraph said "must". A review checked it and it is wrong:
`drm_gem_mmap_obj` takes its own reference for the mapping
(`drivers/gpu/drm/drm_gem.c:1237`, "Take a ref for this mapping of the object
... cleaned up by the corresponding vm_close"), while `MODE_DESTROY_DUMB` is
`drm_gem_handle_delete` and drops only the handle's reference. Closing the
handle while mapped leaves the mapping valid, which is what libdrm and Mesa do
routinely, and `MappedRegion::drop` never touches the handle in any case. The
order is kept because releasing in the order things were acquired is worth
having by default; it is recorded as a preference so a later reader does not
build on it as a constraint.

What this subsection settles is only that the answer was not "refuse `mmap`
forever", which is the one way td could paint itself out of hardware
rendering.

The trusted evdev profile selects `CLOCK_MONOTONIC` with the additional
`EVIOCSCLOCKID` request `0x400445a0`. Its operand is one live four-byte `i32`,
fixed to clock ID 1; no caller supplies a clock or a request. At startup a
refusal is fatal before that reader starts. A node the hotplug poll admits
later (td-compositor/DESIGN.md, "Input hotplug") is dropped on `ENODEV`, left
a candidate on `EINTR` and otherwise retired, and its reader is not started;
no request, operand or caller module changes. The compositor's
`clock_gettime(2)` (syscall 228 on x86-64) uses the same fixed clock and a
live 16-byte `[i64; 2]` timespec. It validates the seconds/nanoseconds ranges
and returns nonwrapping nanoseconds. Both operations reuse the existing
syscall body and add no scoped allow. Source confinement pins the clock,
operand widths, request, syscall, and caller modules. Input selects the clock;
runtime orders its cutoff sample after ordinary-screen restoration, exercised
by its transition tests. The presentation sample bounds a disk installation's
Enter confirmation and every elevation's approving Enter, an update's
included: only a later physical evdev timestamp can confirm the still-visible
exact request. No clock or request value changes.


## 7. `td-util` — the diagnostics multicall

The `td-util` diagnostics multicall has one `syscall3` instruction in
`src/sys.rs`. The pager issues three value-pinned ioctl requests from
`term.rs`: `TCGETS`/`TCSETS`
(0x5401/0x5402) to take a keystroke without waiting for Enter, and
`TIOCGWINSZ` (0x5413) to ask how many rows a page is. td-util
`#![forbid(unsafe_code)]`d until it grew `less`, the pager that let
busybox's `more` (and with it `vi` and `awk`) leave the image. Neither
operation is reachable through safe `std`: there is no stable API for
terminal modes at all, and `IsTerminal` answers only whether a descriptor
is a terminal, never how big. Because `ioctl(2)` is one syscall onto an
unbounded space of operations, the number in `rax` is not the surface —
the request in `rsi` is, so all three are pinned by VALUE and each call
site is pinned whole, the same argument that pinned `LOOP_SET_FD` rather
than trusting the name. Deliberately NOT in that surface: `TIOCSWINSZ`
(the setter; nothing td ships has a reason to resize an operator's
terminal), `TCSETSW`/`TCSETSF` (they drain or discard pending terminal I/O
another process may own — a pager has no business throwing away what
someone else wrote), `TIOCSTI` (it injects input into a terminal, the
classic escape from a restricted session), `TIOCSCTTY` (that is td-init's,
for cttyhack), and `isatty`, which `std::io::IsTerminal` already answers
safely. The termios buffer is OPAQUE BYTES in `sys.rs`; `term.rs` is the
only module that knows what a field means, it never CONSTRUCTS a termios
(the kernel's own bytes are read, two `c_lflag` bits and two `c_cc` slots
are patched, and the untouched original is what `Drop` writes back), and
it re-reads the whole struct and refuses to page unless the kernel agrees:
the two flag bits cleared, `VMIN`/`VTIME` took, and NO OTHER BYTE moved.
All three are load-bearing. `TCSETS` can succeed having applied only part
of what was asked, and a terminal still in canonical mode is
indistinguishable from one whose reader has not typed yet, so that failure
presents as a hung pager rather than as anything about terminal modes;
control bytes that did not take make a command read wait for several
keystrokes or time out and read EOF, which this pager treats as `q`; and
the third is what makes "never constructs a termios" a property rather
than a claim, since a ZEROED buffer passes the other two — a zeroed
`c_lflag` has ICANON and ECHO clear — while `c_cflag = 0` is B0, a hang-up
on a serial console, and `c_oflag = 0` drops ONLCR so every line
staircases. The guard holds a `BorrowedFd`, not a bare `RawFd`: it issues
a syscall from `Drop` on a descriptor it does not own, so the borrow
checker is what stops the terminal being closed — or closed and RECYCLED —
before the restore reaches it. `ISIG` is deliberately left ON, so Ctrl-C
still ends a pager stuck on a huge file. Any additional syscall, request or scoped allowance amends this section;
`td-util/src/main.rs`'s confinement tests assert the roster and its
value-pinned numbers, the three request values and that each is named
exactly twice, the whole `asm!` block including which register each
argument lands in (and that `options(nomem)` stays absent, since two of
the three requests have the kernel write through a pointer), that the
crate names the unsafe lint exactly twice, that `term.rs` is the ioctl wrappers'
only caller, and that no module names the syscall module any way but plain
`use crate::sys;` — an alias would give the audited calls a name none of
those scans looks for. Two of those assertions are about an ARGUMENT
rather than a call, which is where this surface's real risk lives:
`WINSIZE_LEN` is pinned because TIOCGWINSZ copies `sizeof(struct winsize)`
through the pointer with no length negotiation, so a shorter buffer is an
out-of-bounds kernel write from code the compiler reads as safe; and
`raw()` patching the kernel's own bytes is pinned because the runtime
check that would catch a constructed termios can only fire against a real
terminal, which the gate has none of.

The tar publisher reaches two existing td-fs wrappers from §14. It checks
the previous and staged regular file with the size-only attribute query,
and publishes a new archive name with descriptor-bound no-replace rename.
The tar confinement test pins those call sites. The other build-tool
applets walk, read, write and spawn through safe standard-library APIs.

Seven modules are not td-util's own: `main.rs` reaches td-alloc, the
engine's CRC, SHA-256, tar extractor, tar writer and bounded gzip file
read, and td-inflate's decoder by
`#[path = "../../td-alloc/src/lib.rs"]`,
`#[path = "../../engine/src/crc32.rs"]`,
`#[path = "../../engine/src/sha256.rs"]`,
`#[path = "../../engine/src/tar_extract.rs"]`,
`#[path = "../../engine/src/tar_write.rs"]`,
`#[path = "../../engine/src/gzip_file.rs"]` and
`#[path = "../../td-inflate/src/gzip.rs"]`. Those seven attributes are the
only decoupling constructs the confinement scan admits, each pinned
verbatim and removed exactly once before the scan refuses the rest,
and the engine files themselves are scanned: no `unsafe` and no
decoupling construct of their own.

The flock applet uses the same instruction for x86-64 flock (73) and
fcntl (72). flock takes an inherited nonnegative descriptor or an opened
lock file and one of LOCK_SH, LOCK_EX or LOCK_UN, optionally LOCK_NB.
The kernel checks the supplied descriptor. No descriptor is adopted.
The command form clears close-on-exec with F_SETFD (2) and argument
zero on its own live lock File, keeps it through the child wait, and
lets descendants inherit the same open file description. Tests pin both
call sites, their selectors and flags, and flock.rs as their only caller.

## 8. `td-sh` — the shell

The shell confines twelve Linux syscalls to one instruction in
`td-sh/src/sys.rs`. The `umask` and `trap` builtins and process
guards use `umask(2)` and disposition-only `rt_sigaction(2)`. The
line editor uses three value-pinned `ioctl(2)` requests, and
`read -t` uses `poll(2)` on one descriptor.

`ulimit` uses x86-64 `prlimit64(302)` with PID zero and a typed
resource (CPU, file, data, stack, core, processes, descriptors or address
space). Exactly one pointer is present per call, to the two-u64 C layout
for the soft and hard limits. The main interpreter can set its own limits
while it is the sole shell environment. The kernel enforces the new
limits immediately and child processes inherit them on fork and exec.
A guard counts each live thread-backed shell environment through its
teardown. These environments and any main shell sharing the process with
one can query limits. A change in either context returns an error and
directs the caller to launch a separate shell process with `sh -c`.

For a foreground external command, an interactive shell that owns stdin's
terminal (`TIOCGPGRP`, 0x540f, returns its PID) and retains child exit
statuses starts a fresh group with `CommandExt::process_group(0)`.
`TIOCSPGRP` (0x5410) on fd 0 hands the terminal to that child or back to
the shell. Around this ioctl only, `rt_sigprocmask` blocks SIGTTOU (22)
on the caller and restores the prior eight-byte mask. The exact-child
`wait4` can request stops (WUNTRACED, 2) or poll background changes
(WUNTRACED | WNOHANG | WCONTINUED, 11). A stopped child stays waitable.
`fg` restores its terminal modes and foreground ownership before resuming
it. `bg` resumes it in place. Only SIGCONT (18) can be sent, to the
negative group ID of an owned unreaped child whose PID exceeds one.
Pipelines, shell clones and asynchronous lists run on interpreter threads
and retain their shared-group behavior.

At startup, before starting an evaluator thread, the shell adopts
inherited descriptors above stderr into its numbered table. It checks
`F_GETFD` (1) for zero flags, sets `FD_CLOEXEC` (1) with `F_SETFD`
(2), and takes ownership once with `File::from_raw_fd`. Descriptors
opened by Rust already have close-on-exec set. The table retains the open
file description and its offset and locks across clones. The interpreter's
own procfs file descriptor numbers can differ from the shell numbers.

For a command with extra descriptors, the launcher borrows file sources
whose numbered slot keeps its open description. It duplicates other sources
with `F_DUPFD_CLOEXEC` (1030), starting at 3 and skipping live destinations.
The same operation probes a requested redirection number against the
current descriptor limit before committing it. Each transfer owns the
successful duplicate and closes it once. A fresh
thread uses `close_range(u32::MAX, u32::MAX, CLOSE_RANGE_UNSHARE)`
(flag 2) to obtain a private copy of the fd table. The range contains no
valid Linux descriptor. It installs the numbered duplicates with
`dup3(source, destination, 0)` and sets close-on-exec on explicitly
closed high destinations. A source already at its destination has its
close-on-exec flag cleared with `F_SETFD` (argument zero) in the
private table, including inherited fds above a lowered soft limit.
The worker only spawns or execs a command with
inherited standard streams. All prepared file owners remain with the
caller. A successful process replacement keeps the shell's PID. After a
spawn, the worker drops its child handle in the private table and returns
only the PID. It exits before the shell waits, releasing its snapshot
of other pipeline ends. The shell reaps that exact positive PID with
`wait4(pid, &status, 0, NULL)`, retrying interruption. No new executable
or mounted procfs is needed for the launch. Startup discovery of ambient
descriptors uses procfs when mounted, or the POSIX range 3–9 before
procfs is available. A here-document up to Linux PIPE_BUF (4096 bytes)
fits in a pipe before launch. Larger documents require Linux 6.3 or
later for the no-exec seal, including in standalone builds. They use an anonymous file
created with `memfd_create("td-sh-here", MFD_CLOEXEC | MFD_ALLOW_SEALING
| MFD_NOEXEC_SEAL)`. The shell adopts the new descriptor, writes and
rewinds the contents, then sets `F_ADD_SEALS` (1033) with
`F_SEAL_SEAL | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE`. The bytes
and cursor survive exec independently of any shell thread. The scoped
File adoption also owns each successful close-on-exec transfer duplicate.

`umask(2)` cannot fail, so there is no `check()` on that path; what it
does is RETURN THE PREVIOUS MASK, and both wrappers are built out of that.
Reading is a set-and-restore (`umask(0)` then put it back), because there
is no reading syscall; and `umask_set` proves its own effect by asking for
the same mask a second time, which changes nothing and returns what the
first call left. That dance now happens EXACTLY ONCE, from `main` before
the shell runs anything, and every later READ answers from the shell's own
record. The window it opens is the reason: for the two instructions
between clearing the mask and putting it back the process has none at all,
which was unobservable while the shell was the only thing running and
stopped being so when pipeline stages began to stream concurrently — a
sibling stage creating a file in that window gets it world-writable, and
nothing about the file says why. `umask_set` holds that record across its
own install-and-readback for the same reason, or two stages setting a mask
interleave and each reads back the OTHER's.

What that does NOT close, and must not be read as closing, is a stage that
SETS a mask. `umask(2)` is per-PROCESS and a pipeline's stages are threads
of one, so `{ umask 000; … } | { …; : > f; }` really does create that file
world-writable — a window the length of a stage rather than of two
instructions, in the same direction and with the same consequence. It is
bounded to the pipeline (the mask is restored after) and it is a
divergence from every forking shell, which gives each stage its own. Real
isolation needs the mask applied per stage at each file creation, or
stages in processes of their own; neither is here, and the record above
is only sound for the read.

A BACKGROUND JOB is in that same paragraph and reaches further, because
it outlives the statement that started it rather than a pipeline.
`umask 077; { umask 022; sleep .05; } & umask 027; wait; umask` prints
0027 under bash and 0077 here: the job restores the mask it captured
when it was cloned, over the one the parent chose while it ran. Same
mechanism, same absent fix — a mask is per-PROCESS and these are threads
of one — and the same answer, which is a job in a process of its own.

A stage that sets NONE is a different matter and is closed. Every clone
captured the mask and put it back when it ended, which is invisible while
subshells run one at a time and is a stage reaching into a SIBLING's
lifetime once they do not: `umask 022; { umask 077; sleep .2; : >a; } |
sleep .1` created `a` as 0644, because the right-hand stage — which asked
for nothing — restored 022 between the left one's `umask` and its file.
So a clone now restores only a mask it actually CHANGED. The direction is
why it is not merely untidy: the file comes out more permissive than the
stage that created it asked for, and nothing about the file says so.

That readback is not ceremony: nothing observable
distinguishes a mask that did not take, since the wrong bits surface later
as a file created with permissions nobody asked for — the same argument
that made `losetup` re-read its read-only flag out of sysfs. It earned its
keep immediately, catching `MODE_BITS` declared as `0o7777` when Linux's
`sys_umask` keeps only the nine rwx bits.

`rt_sigaction(2)` is the amendment the paragraph above used to defer, and
it is deliberately the SMALL half of it. A shell wants two things from
`trap`: to ignore a signal and to catch one. Catching needs a handler, and
a handler on x86-64 needs a hand-laid `SA_RESTORER` trampoline to return
through — so only the ignore is taken here, and the type system is what
holds the line: `Disposition` has exactly two arms, `SIG_DFL` and
`SIG_IGN`, neither of which runs any code, and no other handler word is
constructible outside `sys.rs`. What that buys is not shell bookkeeping.
POSIX makes `trap '' SIG` a real kernel disposition, INHERITED ACROSS
`execve`, so it is the half of `trap` that has to reach the children a
script starts; recording it in a table would leave `trap '' INT; long_job`
interruptible and every other shell's scripts wrong under this one. The
catching half stays deferred, and `trap 'action' SIG` therefore asks for
`SIG_DFL` — honest about the shell dying on the signal rather than
pretending an action is waiting to run.

Inside a PIPELINE that install is deferred to the spawn rather than made
when `trap` runs, because a disposition is one cell the concurrent stages
share: a stage that installed its ignore would hand it to whatever a
SIBLING spawned at that instant, and — since each stage restores what it
SAW — two stages touching the same signal leave the parent holding one
forever, outliving the pipeline that caused it. So a stage records the
ignore and `spawn_uninherited` installs the SPAWNING stage's own intent
for as long as it takes to create the child, which is the only moment a
disposition is read. Nothing about `trap ''` reaching a script's children
changes; what a stage gives up is protecting ITSELF from the signal,
which a pipeline already gave up to the guard exemption below, for the
same reason. The set installed is the stage's whole ignore roster and not
just the two the guard moves, so `trap '' TERM` in a stage reaches its
children as bash's does; it also covers every signal the shell has
INSTALLED an ignore for, which the trap table alone cannot name — a stage
that CLEARS its parent's `trap '' TERM` no longer mentions TERM, while
the process is still holding it, and the child would inherit an ignore
the stage asked to be rid of. SIGCHLD is refused there as it is
everywhere, since ignoring it is POSIX's request to AUTO-REAP and would
cost the very status the spawn is about to wait for.

Three things confine the new syscall beyond its two-armed argument.
FIRST, it is disposition-only in the STRUCT as well as the type: `install`
writes `[handler, 0, 0, 0]` — `sa_flags` 0 (so no `SA_RESTORER`, no
`SA_SIGINFO`), `sa_restorer` 0, empty `sa_mask` — and the word count is
pinned because `sys_rt_sigaction` copies `sizeof(struct sigaction)`
through the pointer with no length negotiation, so a short buffer is an
out-of-bounds kernel write from code the compiler reads as safe. The
struct is a plain `[usize; 4]` rather than a `#[repr(C)]` type so its
field ORDER is a tested function, as td-ui's winsize is: a handler
written at the wrong offset is a well-formed `sa_flags` and a disposition
left alone. SECOND, `signal_set` re-queries and REFUSES unless the kernel
agrees, the same argument as the mask above — a signal the kernel still
defaults on kills the shell at the moment the script was written to
survive it. THIRD, td-sh only ever changes a signal it found at `SIG_DFL`,
asked ONCE per signal and cached (dash's `sigmode`, and for dash's reason:
after the first change the process can no longer be asked what it started
with). Every signal is asked at STARTUP rather than on first use, because
lazily is too late once stages run at once: a sibling's guard is an
ignore, and so is the one a sibling's spawn installs for the length of a
`fork`, and a stage resolving a signal inside either window would cache
POSIX's never-touch-this for a signal that started at the default — and a
cache is answered once and kept. `execve` resets every caught signal to
default, so a non-default
answer on first touch was installed by someone else — a parent that
ignored it, which is POSIX's rule that a signal ignored on entry cannot be
trapped or reset and is what makes `nohup` stick, or Rust's own runtime,
which ignores SIGPIPE and handles SEGV/BUS before `main`. The SIGPIPE case
is not academic: un-ignoring it would turn every `yes | head` into a dead
shell. SIGKILL and SIGSTOP are refused before the call rather than after
it, so every refusal that does surface is the kernel disagreeing about
something it could have done — and SIGCHLD is refused as well, though the
kernel would take it, because `SIG_IGN` there is POSIX's request that
children be AUTO-REAPED and would leave every external command reporting
`ECHILD` instead of its status.

Two limits of the ignore are worth writing down beside it. `trap ''`
cannot carry SIGPIPE into a child, because `std::process::Command` undoes
the runtime's ignore in every child it spawns and neither end of that is
reachable from safe code; undoing it in the shell instead would make td-sh
die on a closed stdout as dash does, which is a different failure mode for
every write in the crate and so a separate landing. And a non-empty action
asks for `SIG_DFL` rather than leaving an inherited ignore standing, so the
table and the process never describe different shells.

This surface now PASSES POINTERS, which the umask-only one did not, and
that is what `options(nomem)`'s absence was being kept for: the option is
a promise about the FUNCTION, not about today's calls, and the kernel both
writes the previous action through one address and reads the new one
through another — addresses that escape only as integers, so a `nomem`
promise could let the compiler keep a stale buffer across the call or drop
the one it is about to read.

Deliberately NOT in that surface: reading the mask out of
`/proc/self/status`'s `Umask:` field (real and safe, but it answers only
half the builtin, so it would buy a `/proc` dependency without removing
the syscall); `chmod`/`fchmod` (`std::fs::set_permissions` covers them);
`sigaltstack(2)` — this shell runs on no alternate stack; a handler-bearing
`rt_sigaction`, which is the `SA_RESTORER` question above and lands as its
own amendment when `trap INT` is served for real.

An additional syscall or another `ioctl` request is an amendment here;
`td-sh/src/main.rs`'s confinement tests assert the roster and its
value-pinned numbers, that the five ioctl REQUESTS are value-pinned too
and named three times each — the declaration, the roster the gate checks
against, and the one wrapper that issues them — with the five refused
neighbours (`TCSETSW`, `TCSETSF`, `TIOCSWINSZ`, `TIOCSTI`, `TIOCSCTTY`)
absent from `sys.rs` entirely, since `TCSETS` mistyped as `0x5404` is
`TCSETSF` and the in-code roster cannot tell them apart, that the two
handler words are pinned by value and named in `sys.rs` alone, that the
installed action is `handler` followed by three zeros, the whole `asm!`
block including which register each argument lands in and that
`options(nomem)` stays absent, that the crate names the unsafe lint
only at the root denial, two scoped allows and the forbids in the
shared allocation and hash map modules, that those four modules are the
wrappers' only callers, that no module aliases OR IMPORTS OUT OF the
syscall module, that `syscall4` has exactly the admitted call sites
and that each passes the NAMED number rather than a bare literal (the
number reaches the kernel as an argument, so pinning the declarations
alone does not pin what is issued), that `sys.rs` carries no block
comment — a backstop for the shared comment strip in the one file that
may hold `unsafe`, since a `/* */` between two tokens changes nothing the
compiler sees — and that the scan COVERS every module `main.rs`
declares, whatever its visibility, since a module
missing from that list is one no other assertion can see, and that the
pollfd length is pinned in the SHIPPED build for the reason the termios
and winsize lengths are. `sys.rs`'s own tests then exercise the original interfaces. Two are
checked against `/proc/self/status` — `Umask:` for one, the
`SigIgn:` mask for the other — and `poll` is asked about a real pipe,
whose readiness the test controls from both ends. `term.rs`'s test
issues the fourth against a
descriptor that is not a terminal and requires `ENOTTY` back, since the
gate has no terminal to ask. Every assertion above is about source TEXT,
and a wrapper that returned a plausible value without issuing anything
would satisfy all of them.

The shell shares td-util's mode and width requests and adds the two
foreground-group requests above. The five values form the checked roster
at the single `ioctl` entry point. Deliberately NOT in it: `TIOCSWINSZ`
(the setter; nothing td ships has a reason to resize an operator's
terminal), `TCSETSW`/`TCSETSF` (they drain or discard pending terminal I/O
another process may own), and `TIOCSTI` (it injects input into a terminal,
the classic escape from a restricted session).

`term.rs` is the only module that knows what a `termios` byte means, and
it is a copy of `td-util/src/term.rs` down to the argument for each check:
a termios is never CONSTRUCTED — the kernel's own bytes are read, known
offsets are patched, and the untouched original is what `Drop` writes back
— and raw mode is read back and REFUSED unless the kernel agrees, because
a terminal still in canonical mode is indistinguishable from one whose
reader has not typed yet. Three things are compared on that readback: the
flag bits cleared, `VMIN`/`VTIME` took, and NO OTHER BYTE moved, the last
being what makes "never constructs a termios" a property rather than a
claim, since a ZEROED buffer passes the first two while `c_cflag = 0` is
B0, a hang-up on a serial console. The guard holds a `BorrowedFd`, not a
bare `RawFd`: it issues a syscall from `Drop` on a descriptor it does not
own, so the borrow checker is what stops the terminal being closed — or
closed and RECYCLED — before the restore reaches it.

Where td-sh DIFFERS from the pager is `ISIG`, and it is worth writing down
because it looks like a relaxation and is the opposite. td-util keeps
signal generation on so Ctrl-C can kill a pager stuck on a huge file. A
shell wants the reverse for a reason particular to this one: td-sh
installs no signal handler, so `SIG_DFL` for SIGINT would END THE SHELL at
its own prompt — which is what it did before the editor existed. With
`ISIG` cleared, Ctrl-C arrives as a byte the editor acts on and the line
is abandoned instead. The trade is bounded by the guard's lifetime: raw
mode is taken PER LINE and dropped before any command runs, so a child
still gets all three of Ctrl-C, Ctrl-\ and Ctrl-Z. A foreground external job can be stopped and resumed as described above.
Ctrl-C while a command is RUNNING is the other half, and
`rt_sigaction` serves it too: the shell ignores SIGINT and SIGQUIT for
exactly as long as it waits, so the driver's signal ends the command and
leaves the shell. NOT inside a pipeline, though, and that exception is
load-bearing: stages are threads of one process, so a guard taken by the
stage waiting on `cat` covers the stage running `while :; do :; done` as
well — and that one can only ever be stopped by a signal. The pipeline
became unkillable with no in-band way out, which is strictly worse than
the death the guard replaces. So a pipeline is not covered, which is also
what `bash --posix` does with one — for a signal delivered to the process
GROUP, which is what the terminal driver sends and what the Ctrl-C above
means. For one aimed at the SHELL ALONE bash does not agree, and that
half is a real cost of the exemption rather than a tie: `sleep 1 | cat;
echo AFTER` under `kill -INT <shell>` prints `AFTER` under bash and
exits 130 here, where td-sh survived it before stages streamed. Any
supervisor that signals a shell by pid sees it, so it is not only the
interactive case. Closing it needs the same thing the rest of this
paragraph needs — somewhere to RECORD a signal, or stages in processes
of their own — since what the exemption gives up is the shell's own
protection for exactly as long as a pipeline runs.

A BACKGROUND JOB is exempt for the same reason and by the same flag,
which is named `concurrent` rather than `in_pipeline` because a job and
a stage are the same kind of thing to every mechanism that cares: both
are threads of one process, so neither may take a guard that covers its
siblings or install a disposition they share. Exempting the job is what
keeps `while :; do cmd & done` killable — while `&` was synchronous the
job took the guard and covered the LOOP, which is why the `&` arm used
to carry a job's interrupt back out to end the shell. That propagation
is gone with the reason for it: a background job dying of a signal is
not the shell dying of one, which is what bash reports too.

The exemption is measured rather than argued, on the shape that isolates
it: `sleep 30 & while :; do :; done`, where the job holds a guard for
thirty seconds while a loop only a signal can stop runs inside it. Under
a group SIGINT the shell died 6 times out of 6 with the job marked
`concurrent` and survived 6 of 6 with that one line removed —
`a_shell_with_a_background_job_can_still_be_interrupted` is the
assertion, the background half of the pipeline's.

Both of them, because Ctrl-\ reaches the shell exactly
as Ctrl-C does and a shell that survived one and died on the other would
be a coin toss from the keyboard. The ignore is taken AFTER the child
exists, which is what keeps the child interruptible — a disposition is
copied when a process is created, so one installed later cannot reach
it. The guard therefore covers the WAIT and nothing else: between
commands — PATH resolution, expansion, parsing, the gap between `spawn`
returning and the ignore, and any builtin that blocks (`read` most of
all) — the shell is back at `SIG_DFL` and a signal there still ends it.
That is not a narrow race but a real exposure, and what divides the
covered case from the uncovered one is not how LONG a command runs but
whether an EXTERNAL command runs at all. Measured against the built
binary with a randomly-timed group SIGINT: `while :; do sleep 0.5; done`
and `while :; do sleep 0.02; done` each left the shell alive 30 times out
of 30, `sleep 0.002` 27 of 30, and `while :; do true; done` — `true` is a
builtin, so no guard is ever taken — died every time. A signal that lands
INSIDE the guard with nothing left to die of it is lost outright rather
than deferred, for the same reason: with no handler there is nowhere to
record that it arrived. That is not only a timing tail. `kill -INT $$` is
DETERMINISTICALLY swallowed, and it is the POSIX idiom for a script to end
itself as if by the terminal: this shell has no general-purpose `kill` builtin, so `kill` is
an external command, always inside the guard, and the signal it sends to
the shell arrives on an ignored disposition and is discarded. `sh -c 'kill
-INT $$; echo alive'` prints `alive` here where dash and bash report 130
— OUTSIDE a pipeline, that is. Inside one no guard is held, so
`{ kill -INT $$; echo alive; } | cat` is the opposite failure and the
shell dies of the signal where bash prints `alive`. The two are the same
missing handler seen from either side.
`kill -QUIT $$` matches them, since SIGQUIT infers nothing either way.
Both are inherent to installing none, since a
shell that ignored the signal while doing its own work would lose the
keystroke instead of surviving it. Closing either needs somewhere to
RECORD the signal — a handler — or the child in a process group of its
own. Interactive foreground external commands use that
separate group. The shared-group signal guard still serves scripts.

A BACKGROUND JOB now runs while that guard is held, which nothing did
before `&` became asynchronous, and it is recorded rather than measured:
an interactive `cmd &` puts an external command on a terminal whose
`ICANON`, `ECHO` and `ISIG` the editor has cleared for the line being
typed, and the editor's restore-what-was-there writes back over whatever
mode that command set. Neither half is reachable from a script, and the
guard's lifetime is one line, so this is smaller than it sounds; the fix
is the same one the umask and the ids want, a job in a process of its
own.

Clearing `ISIG` also removes the operator's last in-band escape if the
restore never runs, which is worth stating because `Drop` is not a
guarantee: this crate builds with `panic = "abort"`, so a panic inside
the editor would leave the terminal with no `ECHO`, no `ICANON` and —
unlike the pager, which keeps `ISIG` for just this — no Ctrl-C either,
so `stty sane` would have to be typed blind from elsewhere. What holds
that shut is the crate's own no-panic rule rather than the guard: every
path through the editor returns `Option`/`Result`, `pos` moves only
through the two boundary walkers, and the escape parameter saturates
rather than overflowing a debug build. It is tested the only way an arm
that needs a terminal to type can be — the dispatch is driven headlessly
over a generated keystroke stream, in `line.rs`'s
`no_keystroke_sequence_panics_the_editor`.

`poll(2)` is the fourth, and the narrowest: it exists for ONE builtin,
`read -t`, whose whole question is the one poll answers — would a read
return without waiting, and if not, does that become true within a
deadline. `std` exposes no readiness primitive at all, and the two safe
ways round it are each worse than a syscall. A blocking read is the thing
the timeout exists to avoid. A read on a thread abandoned when the
deadline passes has already CONSUMED what it read — for a shell that is a
line of the script's input lost rather than returned late, on a
descriptor a parent process usually shares.

Before this, the table answered from its own SHAPE, and got it wrong in
two different directions. An inherited descriptor or an internal pipe
stage answered "cannot tell", and the builtin REFUSED — `cannot time this
descriptor without poll(2)`, status 2. Everything else answered "ready",
including the things that are a `File` to the table and not a regular
file to the kernel: a FIFO, a socket, an opened terminal, where the read
then BLOCKS with the deadline already spent. Measured on the parent
commit, `exec 3<>fifo; read -t 1 x <&3` never returned. So the option
served only the descriptors that never needed it, and on the rest it
either refused or hung. A dead variant went with the refusal: `Fd::Pipe`
existed to make the table say "cannot tell", and a pipe is a file in
every other respect, so the question is answered by asking the kernel
rather than by the shape of the table.

`poll` has a single meaning, so unlike `ioctl` there is no request roster
to gate; what is pinned instead is the ARGUMENT, and in three parts. The
buffer LENGTH is asserted in the SHIPPED build rather than only in a
test, for the reason the termios and winsize lengths are: `poll` reads
`nfds * sizeof(struct pollfd)` through the pointer and writes `revents`
back through it with no length negotiation, so a short buffer is an
out-of-bounds kernel write from code the compiler reads as
`deny(unsafe_code)` clean. `nfds` is pinned WITH it and by name, because
a length alone is only half the bound — the kernel writes `nfds` structs
whatever the buffer is, so a bare `2` at the call site reaches past an
eight-byte one exactly as a short buffer would. And the EVENT is pinned:
`POLLIN` by value and named three times and no more, the three
output-only bits by value beside it, and `POLLOUT`/`POLLPRI` absent —
each of those over the SHIPPED half of `sys.rs`, since the crate's own
tests name what they assert about, as the `ioctl` roster's scan does.

The struct is a plain `[u32; 2]` rather than a `#[repr(C)]` type so its
field ORDER is a tested function, as td-ui's winsize is: the two
`short`s share the second word, and a swapped pair is a well-formed
request for a DIFFERENT event, which the kernel accepts and answers.
Composing and reading that word are two named functions for a reason no
runtime observation covers — `events` is `POLLIN`, which is itself a
member of the ready set, so a wrapper that read the REQUEST back as
though it were the answer would report ready whenever poll returned at
all and agree with every other test in the file.

Two arguments are refused before the call rather than passed on, and both
are about an ANSWER rather than a failure — `losetup`'s argument again.
`poll` IGNORES a negative descriptor, reporting it neither ready nor in
error, so `read -t 5` on one would wait the full five seconds and report
a timeout that never happened; and a negative timeout is poll's spelling
of "wait forever", which is the one thing this option exists to prevent.
Neither is reachable from today's callers, which is why they are guards
rather than error handling.

Three output-only bits count as ready beside `POLLIN`: `POLLERR`,
`POLLHUP` and `POLLNVAL`. The kernel reports them whether or not they
were asked for, and each means a read returns AT ONCE rather than blocks
— end of file on a pipe whose writer is gone, an error condition, or a
descriptor that is not open. That is `read -t`'s question, and it is
already what this shell answers for a here-document at EOF and for a
closed descriptor, so the bits agree with the table rather than adding a
rule to it.

What poll can answer bounds how the shell may READ, which is the one way
this syscall reaches past its own call site. `read -t` carries ONE
ABSOLUTE DEADLINE and polls with what is left of it before EVERY byte, as
ash does: a single poll before the loop bounds only the FIRST byte, so a
writer that sends a partial line and keeps the pipe open would leave
`read -t 1` blocked forever, past the deadline it was given. And the
shell must not read AHEAD, because bytes in its own buffer are invisible
to poll, which sees only what is still in the kernel — reading stdin
through `std::io::Stdin`, a `BufReader`, took up to 8 KiB off a shared
descriptor and then reported a timeout for a line already in hand. So the
`read` BUILTIN takes stdin ONE BYTE at a time through an unbuffered
handle, as this shell already did for every other descriptor and as its
line editor already did in raw mode. Nothing in the shell is LEFT
reading ahead on stdin: the editor's cooked fallback and the reader for
a script arriving on stdin end every line with the descriptor exactly
past it, so the script and the commands in it cannot disagree about
where in that descriptor they are.

HOW that position is reached depends on whether the descriptor can be
given back to, and only the `read` builtin needs it a byte at a time —
poll is the reason there, and a pipe has no way to return an over-read.
A script on stdin that is a REGULAR FILE does not need either: `sh <
script` reads a block and REWINDS to the byte after the newline, which
is what bash does and what costs two syscalls a line rather than one a
byte. How much that is worth depends on how long the lines are, since
the old cost was per BYTE and the new one is per LINE: on a 60k-line
script of ordinary length it is about a third of the time, and on one
of two-byte lines it is barely anything. Regular rather than merely
seekable, because a descriptor can answer a position query and still
refuse the negative seek this ends with, and by then the block is read.
That is not a silent loss — the failing seek becomes a
`ScriptLine::Failed` and the shell stops — but a script that stops is
still not a script that ran, so the narrower test is the one taken.

The rewind is not tidiness but the whole of that path's correctness:
without it the block takes lines the script's own `read` is owed, which
`a_file_stdin_script_agrees_with_a_piped_one` pins by running both
paths over one script and holding each to the same expected output
rather than to the other. It is issued before `read_line_block`
returns, so the descriptor is ahead only between that read and that
seek. NOTHING td-sh itself starts can observe that window: a pipeline's
stages are threads joined before the list returns, and a BACKGROUND JOB
— which since `&` became asynchronous really does run while the parser
reads — is given `/dev/null` for stdin, as POSIX 2.9.3 requires of an
asynchronous list wherever job control is disabled. What could is a
process OUTSIDE the shell holding the same file description: a
daemonising child, or a sibling of whoever set up the redirect. For one
of those the cost is worse than seeing a transient offset: the rewind is
RELATIVE, so a sharer that moves the position inside the window sends it
to the wrong absolute place and the reader does not recover. That is
inherent to reading more than a byte and giving the rest back, bash
included.

The job's `/dev/null` is worth recording as the FIX rather than as a
detail, because the alternative was nearly written down here as
impossible. Before it, a 40-line `sh < script` opening with `{ read a;
read b; } &` lost three lines and left the parser resuming MID-LINE,
running `line8` as a command. Neither candidate repair to this reader
helps: a byte at a time while a job is live still interleaves, the job's
own `read` being bytewise too, and seeking absolutely rather than
relatively races the same way, the position query being a second
syscall. Both were tried and measured still broken. The descriptor was
the bug, not the read.

Deliberately NOT done: bash's further trick of deferring the rewind
until it is about to run something that reads stdin. That buys the rest
of the distance to bash and replaces an invariant that holds
unconditionally with one every future command path has to remember.

Nor may a descriptor be LOCKED across that read. The shell's table holds
an open file behind a bare `Arc` rather than an `Arc<Mutex<…>>`, because
a mutex held across a blocking one-byte read is a sibling stage's
`read -t 5` waiting on a lock without ever reaching `poll` — the deadline
missed by the very mechanism meant to keep it. `&File` is both `Read` and
`Write`, so the kernel serialises two stages sharing a descriptor exactly
as it does two processes. What remains is a RACE rather than a wait: a
sibling can take the byte between the poll and the read, and that one is
inherent to sharing a descriptor at all.

Deliberately NOT in that surface: `select(2)`/`pselect6(2)`, `ppoll(2)`
and the `epoll` family — the same question with a larger argument, a
descriptor-indexed bitmask or a kernel object with a lifetime of its own,
where poll's is eight bytes on the stack; `read(2)` itself, since every
read this shell does goes through `std`; `fcntl(2)` with `O_NONBLOCK`,
which would answer the same question by MUTATING a descriptor the shell
usually does not own — an inherited stdin handed back to a parent
nonblocking is a different failure for every program that shares it; and
a deadline built from `alarm(2)` or `setitimer(2)`, which arrives as
SIGALRM and so needs the handler this surface deliberately cannot
install.

Process substitution keeps its existing PID-addressed pipe independent
of the external descriptor handoff. `<(cmd)` expands to a path an arbitrary
program opens. In ash that path can be `/dev/fd/64`, a descriptor the
child inherits. Clearing close-on-exec on a shared pipe for its entire
lifetime would expose it to other stages. The flag belongs to the
DESCRIPTOR and the descriptor table belongs to the PROCESS, while this
shell's subshells are threads, so clearing it hands the end to every
`execve` the shell makes next, the body's own included, where a forking
shell's body cannot see a descriptor its table predates. Two hangs came
of it, both measured: `seq 3 > >(tac)` gave `tac` a copy of the write
end of its own input, and `head -n 1 <(seq 100000)` gave `seq` a copy of
the read end of its own output. td-sh names the descriptor by PID
instead — `/proc/<pid>/fd/N`, which the command OPENS rather than
inherits. That needs no flag, leaks no descriptor into any child, reads
the same in both directions, and costs only the text of the word.

## 9. `td-jail` — the application sandbox

The landed `td-jail` surface carries exactly FOURTEEN syscalls on x86-64
through one `syscall5` body: `unshare(2)`, `close(2)`, `ioctl(2)`,
`wait4(2)`, `kill(2)`, `setsid(2)`, `mount(2)`, `umount2(2)`,
`pivot_root(2)`, `capset(2)`, `capget(2)`, `prctl(2)`, and
`prlimit64(2)`, plus `seccomp(2)` with exactly one operation,
`SECCOMP_SET_MODE_FILTER`=1, and exactly two flag values. Ordinary launches
use flags zero. The dedicated Firefox seccomp-audit proof variant alone uses
`SECCOMP_FILTER_FLAG_LOG`=2 for the already-selected outer filter. That flag
does not change any filter action; it asks the kernel to audit non-allow
decisions so the root-owned proof unit can compare them with the compiled
roster. No application chooses the operation, flags, or BPF program.
The unshare wrapper accepts only the two compiled namespace sets the
application design permits:
`CLONE_NEWUSER|CLONE_NEWNS|CLONE_NEWPID|CLONE_NEWUTS`, with
`CLONE_NEWNET` either absent for a declared shared network or present for
an isolated one. There is no caller-provided flags word.
After stage 2 mounts fresh procfs, a second wrapper accepts no arguments
and issues only `unshare(CLONE_NEWIPC)` (0x08000000). Both the jail and
the builder use the fresh-procfs checks in the builder section before executing a workload.
The ioctl wrapper accepts no caller-provided request, descriptor or
interface. Two requests serve loopback: `SIOCGIFFLAGS`=0x8913 and
`SIOCSIFFLAGS`=0x8914 over a pinned 40-byte `ifreq` naming `lo`, preserving
the kernel-returned flags while adding `IFF_UP`, and reading `IFF_UP` back. A
safe `std` UDP socket is only the ioctl carrier and is dropped before
inherited descriptors are swept. The third is `TIOCSCTTY`=0x540e on
descriptor 0 with argument 0, issued once, by stage 1 alone, only under an
authenticated `devices=tty` grant (APPLICATIONS.md §C). Before the request
the launcher's three stdio descriptors must be one open Unix98 pseudo-terminal
slave, by device, filesystem and inode, and stage 1 must already lead the
detached no-terminal session the containment bootstrap proved, which it
asserts from procfs; after the request, procfs's controlling-terminal field
must decode to that device with session and process group unchanged. The
zero argument never steals: a terminal another session owns is refused by
the kernel and the launch fails with that reason, before any registration,
namespace or cgroup exists. Stage 2 receives the terminal as its stdout, a
clone of that same descriptor 0 taken after the descriptor sweep, re-reads
the same procfs field against that descriptor before it mounts anything, and
hands the entry three clones of it; a launch without the grant proves the
field is zero and the descriptor is the null device, and the transition
probe asserts nothing. The device, filesystem and inode readback is safe
`std` `fstat` on a cloned
descriptor, not a fourth request.

The argv0-selected launch parent first spawns and waits on a later-born stage
1, because that child cannot already be a process-group leader. Stage 1 sets
`PR_SET_PDEATHSIG=SIGKILL` and reads its exact parent back from procfs to close
the death-before-set race. A child whose controlling-terminal field is zero
whose stdin is not a terminal, and whose process group is that exact
parent's pid preserves and reads back
the group, keeping a supervisor's stop containment intact. Every other child
issues `setsid(2)` and requires its process group and session to equal the
returned id while the controlling-terminal field is zero. This happens before
authority resolution, registration, cgroup creation or namespace work. Parent
death therefore still kills stage 1, whose existing proof-pipe and cleanup
protocols tear down stage 2 and its cgroup. The new `setsid(2)` caller and use
of the existing parent-death operation are the application-session amendment;
no syscall or operation was added. The terminal grant's `TIOCSCTTY` is the
one later amendment to this surface: a third value-pinned ioctl request,
still no new syscall.

Stage 1 is single-threaded when it issues the unshare call, writes `setgroups`
deny before the identity gid map, reads both maps back, and checks that
the user, mount and UTS namespaces changed. Application launch derives the
network choice from the authenticated permission policy: isolation additionally
requires that the network namespace changed and brings up loopback, while
`shared=network` requires that the network namespace stayed identical and skips
the loopback ioctl. The probe always selects and reads back isolation. It
enumerates `/proc/self/fd` and closes every inherited descriptor above 2 before
opening the proof pipe. The
`close(2)` entry is a reviewed amendment: safe `std` cannot take
ownership of an arbitrary inherited descriptor, while leaving one open
would preserve an old-root handle across `pivot_root`. An iterator's
already-closed directory descriptor is the sole tolerated `EBADF`.
`td-sh`, which runs both the build-host recipe and the target oracle,
cannot forward virtual descriptors above 2, so each instead asks the
probe to open `/proc/self/status`, transfer its live descriptor with
safe `IntoRawFd`, verify that it is above stderr, and feed it through the
same sweep before stage 2 proves that only stdio survived.

The mount wrapper is reached only with the compiled probe plan or the closed
application plan resolved from a builder-authenticated spec. Stage 1 makes the
tree private, replaces its scratch `/tmp` with a fresh tmpfs, builds another
tmpfs as the root, binds only null/zero/full/random/urandom as individually
read-only mounts into a fresh nosuid/noexec `/dev`, mounts fresh devpts and
`/dev/shm`, mounts fresh `/tmp` and `/var/tmp`, and remounts `/dev` read-only.
The application plan also mounts an 8 MiB nosuid/nodev/noexec `/etc` tmpfs.
It binds only the closed runtime-configuration allowlist and applies the
filesystem-grant hardening loop recursively to every selected directory row;
synthesizes the fixed account, group, host, hostname, NSS and validated
per-application machine-id files; and binds the resolved pinned CA file
read-only. A direct
bounded resolver file is bound read-only only when authenticated policy shares
the network and the file exists. The `/etc` tmpfs is then remounted read-only.
Probe mode overlays the current executable as one read-only, nosuid, nodev,
executable file bind inside the otherwise-noexec `/tmp`, and source-identity
checks that bind before detaching the old root. Ordinary application mode
never creates an executable fixture mount. The dedicated Firefox seccomp-audit
proof variant is the one exception: authority resolves the root-owned,
mode-0555, bounded static seccomp helper from `/var/lib/td-test`, and stage 1
binds that exact inode
read-only, nosuid and nodev at its compiled `/opt` path. Stage 2 requires that
single `/opt` entry and its mount flags before Firefox can start. No manifest,
permission file, application argument, or environment value selects it.
Application filesystem sources are canonicalized outside the namespace;
reserved aliases and overlapping allowed grants are refused, deny
intersections remove the containing grant before creation, and source
type/device/inode are checked before and after the bind. Regular files require
exactly one hardlink throughout the transition. Every source, target, and
visible nested mount is preflighted before creation. Mountinfo device/root
identity comparison covers every visible mount below reserved trees, home
trees, denied sources, and other allowed sources, closing bind-mount aliases
that path canonicalization cannot see. Grant targets that overlap fixed
application state, `/oldroot`, `/root-write-probe`, or compiled jail mounts are
refused rather than replacing their readbacks. Directories use recursive
binds. Every mountinfo row below each
target is remounted `nosuid,nodev,noexec`, deepest first, and every row is also
read-only for a read-only grant; both stages read the complete policy back.
Only the jail target and typed mode cross into stage-2 argv. An absolute target
can have the same spelling as its host source, but stage 2 never interprets it
as mount authority. Stage 2 mounts a
fresh procfs for the PID namespace it inhabits while the old procfs is
still visible (the kernel's `mount_too_revealing` rule requires that),
pivots, changes directory to `/`, detaches the old root, removes its
mount point, and remounts the new root read-only. It reads mountinfo back,
requires only PID 1 in procfs, checks the exact root and device entries,
exhaustively checks every grant-created scaffold outside the dynamic private
home, checks device numbers, modes and every device-bind flag, and proves the
base root, `/dev`, and device binds are read-only while procfs, devpts,
bounded `/dev/shm`, `/tmp`, and `/var/tmp` carry their compiled writable,
no-exec flags and size ceilings. The application action additionally reads
back its bounded private `/run` and exact selective `/etc`, including every
runtime nested mount, synthesized contents, CA PEM shape, conditional resolver
mount, size ceiling and `EROFS` write refusal. Read-only bind metadata does not
prevent the compiled character devices from performing their device
operations; the probe writes to `/dev/null` after the remounts. The mountinfo
`ro` row is the evidence that
the bind remount itself succeeded; the `EROFS` write probes separately prove
there is no writable route at `/app` or `/usr`, even when their source
superblock is already read-only. Writable probes use an unpredictable
create-new path and unlink it before writing through the open descriptor, so
ordinary completion and every failure after unlink leave no state litter. They
do not sweep prefix-matching residue because an application may own such a
lookalike. Interruption in the single create/unlink syscall window can leave the
empty `.td-jail-write-probe-*` name behind in a writable application-state or
granted host directory. A same-uid process can also rename that name during the
window, but it already has direct authority over each writable probe target.

`capset(2)` and `capget(2)` use capability ABI v3 and a compiled
two-word structure. `prctl(2)` has exactly EIGHT operations:
`PR_SET_PDEATHSIG`=1, `PR_GET_DUMPABLE`=3, `PR_SET_DUMPABLE`=4,
`PR_CAPBSET_DROP`=24, `PR_CAPBSET_READ`=23,
`PR_SET_NO_NEW_PRIVS`=38, `PR_GET_NO_NEW_PRIVS`=39, and
`PR_CAP_AMBIENT`=47;
the last has exactly THREE sub-operations, `IS_SET`=1, `RAISE`=2 and
`CLEAR_ALL`=4. Stage 1 preserves its current effective and permitted
sets while making only `CAP_SYS_ADMIN` inheritable, clears then raises
that one ambient bit, drops every capability named by the kernel's
bounded `cap_last_cap`, and reads all of it back. A safe `Command` spawn
creates stage 2;
before releasing it, stage 1 verifies `/proc/<child>/ns/pid` differs
from its own original PID namespace. Stage 2 refuses unless its
namespace PID is 1 and a fresh 32-byte proof arrives on the stdin
descriptor stage 1 explicitly installed. Stage 2 installs a `SIGKILL`
parent-death signal before mounting. On the application-launch path, after the
filter readback, a watcher retries an interrupted read and treats proof-pipe
EOF, unexpected data, or any other read error as fatal, closing the
set-before-check race without relying on a parent PID invisible in the new
namespace. Before
mounting it requires
effective, permitted, inheritable and ambient to equal exactly
`CAP_SYS_ADMIN`, the bounding set to be empty, and the syscall and
`/proc/self/status` readbacks to agree. After the mount readback, stage 2
clears ambient first, empties effective, permitted and inheritable, and
requires all five capability rows to be zero.

`prlimit64(2)` is reached only through `set_and_require_data_limit`. Both
calls fix pid to self (`0`) and resource to `RLIMIT_DATA`=2. The first sets
the soft and hard limits to the same authenticated `memory-max` byte count;
the second supplies no new limit and reads the exact two-u64 structure back.
Stage 2 performs both before it creates its watcher thread or application
child. No caller selects a pid, resource, unequal soft/hard pair, or old-limit
destination.

After capability removal, stage 2 validates the compiled constant cBPF
program, sets and reads back no-new-privileges, installs that exact program,
and requires `/proc/self/status` to report `NoNewPrivs: 1` and `Seccomp: 2`.
It remains single-threaded through installation. Ordinary launches pass flags
zero; only the dedicated Firefox seccomp-audit proof variant passes the compiled
`SECCOMP_FILTER_FLAG_LOG` value. Only after the readback does it create the
liveness watcher, which therefore inherits the filter; the embedded-source
test pins that ordering.
The filter's instruction count is derived from its array, and a safe validator
refuses unknown opcodes, offsets, actions, out-of-range jumps, wrong lengths,
more than the kernel's 4096 instructions, and programs without a final return
before the raw syscall sees them. The program is policy, never caller data.
Its test interpreter executes the exact
array over every rostered syscall and the argument-sensitive rules. A separate
non-shipped C probe recipe, compiled in the Debian build root against td
glibc, consumes a bounded serialized copy and
checks the real kernel's errno and kill behavior on an unconstrained build host
and in the QEMU target fixture. Its standalone mode additionally forks an
unconfined i386 exit(0) through int 0x80, requiring normal exit, then repeats
that pointer-free call after installing the filter and requires SIGSYS.
The kernel enables this ABI for td-jail's development policy, which admits
ordinary i386 code, and so this probe can prove the kill (`linux-x86-64.rs`);
the ordinary filter still kills every non-x86-64 architecture before decoding
syscall numbers.
Only that exact standalone helper's i386-exit kill joins its existing x32
kill as excluded concurrent activity in the Firefox audit parser. It never
counts toward Firefox's 19-probe evidence set.
QEMU builds that helper directly, so host-policy
smoke tests cannot prevent the target oracle from booting. A host with no
filter but inherited no-new-privileges
may skip the impossible pre-install negative leg. One with an inherited filter
validates the artifact but skips behavior because filters cannot be removed and
the outer policy could alter results. The target invocation allows neither case
and requires both initial states to be zero.
QEMU copies both inputs into a root-owned, non-writable `/run` tree before
dropping identity, gates guest health on the exact result, and recognizes only
an exact marker line, a kernel record on its end aside. Reaper descendants
require the installed restriction
and filter readbacks too. The Firefox physical-input boot separately reuses
the static helper after td-jail has installed the outer filter with its exact
LOG flag. The helper issues its 19 probes and then replaces itself with the
authenticated Firefox entry in the same pid. A root-owned bounded parser
requires the complete helper audit set between root-only begin/end records
that traverse the same audit queue. It refuses audit loss anywhere in the
bounded snapshot, plus kernel-log overrun or byte-ceiling truncation,
malformed identities, wrong action classes, or any denial the compiled filter
does not make before QEMU accepts the distinct Firefox audit marker. Exact
returned errno remains the C helper's behavioral check because Linux masks
action data out of the audit record.

`wait4(2)` is pinned to pid -1, a null rusage pointer, and either zero or
`WNOHANG`. `kill(2)` is likewise closed: its pid is always -1 and its signal
is exactly `SIGTERM` or `SIGKILL`; callers choose only between two
argument-free wrappers. After the direct application exits, PID 1 sends
`SIGTERM`, polls and reaps for two seconds, then repeatedly sends `SIGKILL`
while polling and reaping for at most two more seconds. If PID 1 has not yet
observed `ECHILD`, it exits with an error and kernel PID-namespace teardown
supplies the final hard stop. Reap accounting is fixed-size rather than
proportional to a hostile child table.

Through the probe-only single-file bind, the transition probe launches a
zero-capability child that creates a grandchild and
exits without waiting, then requires PID 1 to reap both the direct child
and the reparented orphan with successful raw statuses under one bounded
deadline. Only after `ECHILD` makes the report pipe nonblocking does it
read the orphan PID and verify the exact collected set. It then creates two
long-lived reparented orphans: the production survivor cleanup must reap the
first exact PID with `SIGTERM`, and its shared hard-phase implementation must
reap the second exact PID with `SIGKILL`, both under the installed filter.
Namespace exit removes the probe-only mount.
The same transition now has one closed application action. A `/bin` symlink
selects a name by argv[0]; safe Rust reads the immutable image configuration,
sorted registry and canonical builder-owned spec, then accepts only the
builder-authenticated spec with optional shared network, the Wayland socket and
the closed typed filesystem subset. The runtime parser closes the spec grammar
and uses the shared permission type's exhaustive
network-plus-Wayland-plus-filesystem-and-resources predicate; adding another
policy field cannot silently widen this rung. The image compiler
selects the fixture's empty runtime. Stage 1 binds
authenticated package/runtime trees read-only, the exact compositor socket
read-only, application-owned persistent state read-write, one application-owned
volatile runtime directory read-write, and only the resolved filesystem
grants. Package and runtime binds are builder-authenticated. State sources are
canonicalized and checked for the application uid, private mode, source device
and subtree root before stage 2 can enter them. Grant sources are canonicalized
to regular files or directories and refused when they alias a reserved tree.
The only exception is a source physically and strictly below the exact real
home overlapping a reserved identity that strictly contains that home; the
source cannot carry the reservation's siblings. Exact state and whole-home
aliases remain refused in the shipped topology; the backing-volume
reservation refuses every whole-home alias there. Sources
are pinned by type/device/inode across the bind. Thus the shipped
`/home -> /var/home` alias and
mountinfo's escaped path fields resolve to the same identity the kernel
records. This is not isolation from an unsandboxed same-uid process, which can
replace its own state path during launch; that process already has direct
authority over all application state. The
volatile runtime bind carries the fixture's readiness socket across the
otherwise-private `/run`; safe Rust on the host probes the per-application
end before trusted QEMU evidence. Stage 2
performs the same mount/capability/filter readbacks before spawning the entry.
Before stage 2 is released, stage 1 creates one direct child of the delegated
`/sys/fs/cgroup/td-user-1000` root, writes and exactly reads back
`memory.high`, `memory.max`, `memory.oom.group=1`, and `pids.max`, and moves
the blocked stage-2 pid through `cgroup.procs`. The same safe filesystem path
writes and exactly reads `cpu.max`; diagnostics read the required CFS-bandwidth
rows from `cpu.stat`. Stage 2 re-reads its exact
unified membership from procfs before setting `RLIMIT_DATA`. The cgroup
filesystem remains masked by the mount plan, so the application cannot move
itself into a sibling. Before the leaf exists, stage 1 starts a cleanup
bootstrap with cwd `/` and retains a close-on-exec pipe. The bootstrap issues
`setsid(2)`, proves its new session and zero controlling-terminal field, and
only then spawns the watcher. The watcher issues the same proved detachment and
sends one readiness byte. It was therefore never present in a terminal-member
snapshot that could still signal the bootstrap and stage 1 after readiness.
Stage 1 does not create the leaf until it receives that byte.
After PID 1 and its descendants are reaped, stage 1 reads `memory.events`,
`memory.peak`, and `cpu.stat`, releases the leaf to the watcher, and closes the pipe. Normal
exit, signal, and abort therefore use the same bounded drain and removal. The
watcher's detached session survives both process-group and controlling-terminal
shutdown. Controller operations remain safe filesystem I/O.
It preserves the direct entry's status while bounded survivor cleanup drains
the namespace to `ECHILD`; the transition probe exercises both natural orphan
reaping and forced survivor cleanup. No caller supplies a mount, filter,
namespace or raw syscall argument. The application entry, environment and
argv cross the authenticated stage boundary as inert argv data and are
grammar-revalidated there; binding them to the authenticated spec remains
stage 1's job. Stage 2
itself execs with an empty environment; only the final ordinary application
child receives the compiled environment after the capability and filter
readbacks. Stage 2's argv includes the one-use proof token, entry, environment,
filesystem jail targets and typed modes, and application arguments. Before
launch it becomes non-dumpable, so procfs
denies the unprivileged child PID 1's `fd`, `exe`, and `environ` entries but
continues to expose `/proc/1/cmdline`. None of the stage-2 argv values may be a
secret; the child's own arguments and environment are likewise
application-visible. The child cannot
reopen PID 1's executable or proof descriptor, no td-jail binary exists in its
mount plan, and the installed filter refuses the namespace transition. In
launch mode, stage 2 receives the
proof pipe on stdin, null
stdout and one bounded diagnostic pipe on stderr. It sets and reads back PID 1
as non-dumpable, pre-opens the application's null stdin/stdout/stderr, and
then spawns it. PID 1 retains the proof reader for its filtered liveness
watcher and the diagnostic writer through the application's final status.
Spawn and post-spawn failures therefore still reach stage 1, while procfs
denies the same-UID application access to PID 1's descriptors. A separate
trusted unit probes the post-frame readiness socket before emitting the QEMU
marker; it is not deployment-success authority. The application inherits no
descriptor through which it can emit the marker, flood the console, or alter
terminal state. The readiness socket is same-UID evidence rather than an
authenticated peer: another uid-1000 process can satisfy the probe, so this is
an image-test oracle, not hostile-payload attestation.

The `workspace` launch kind (APPLICATIONS.md §C and §X.8) adds no
syscall, operation, flag value or unshare set. It is reached only as the
exact `td-jail --workspace LAUNCHER-PID SPEC`, refused where the
product configuration is installed. Before the session bootstrap its
outer process sets the existing `PR_SET_PDEATHSIG=SIGKILL` and then
requires its direct parent, read from procfs, to be the named launcher:
a new caller of an existing operation, binding the instance to its
launcher as stage 1 is bound to td-jail. Stage 1 selects the existing shared-network unshare set for the optional
`profile=development` spec, otherwise the isolated set and loopback. It
checks the selected namespace identities and maps the caller to itself.
Development selects a third compiled policy, assembled from fixed x86-64
and i386 instruction tables by `seccomp::development_program`, with its
architecture dispatch and jumps validated before installation. Reviews and
maintenance retain the workspace filter. Development allows ordinary code,
nested namespaces and mounts, with the exact denial roster and inherited-mount
boundary in APPLICATIONS.md §C. The raw installation wrapper is unchanged.
The workspace launch test reads the optional kernel fallback interface
`sit0` through §2's existing `sys::ioctl` on a test-owned AF_INET
datagram socket. Its two requests are SIOCGIFHWADDR and SIOCGIFFLAGS,
each with a 40-byte x86-64 ifreq for that name. It requires hardware
type ARPHRD_SIT and IFF_UP clear.
The standalone Rust development probe under `td-jail/tests/support/`
uses this module's mount and detach wrappers in its own nested namespace.
Its test-only FFI admits three fixed x86-64 calls. It unshares
CLONE_NEWUSER | CLONE_NEWNS, checks keyctl with all-zero arguments for
EPERM and checks open_tree(AT_FDCWD, "../repository", OPEN_TREE_CLONE)
for refusal. The path names the fixture's sibling repository. The call
returns no descriptor for use by the probe. The integration test pins the
calls and flags. Rust file operations set the uid/gid maps and setgroups
policy. The static ELF32 companion only gets its PID and exits. Neither
helper enters a shipped program. Its mount plan
is the compiled base plan, with `/tmp` and `/var/tmp` executable; the
host's compiled system-tree list bound recursively read-only, `nosuid`
and `nodev`, or recreated as the same link; a `/run` holding only a
compiled link name, to a target inside a bound tree; an `/etc` tmpfs of
synthesized files and a compiled allowlist of host entries, bound
read-only and `noexec`; with a spec's Flathub runtime, on td only, the
held runtime tree at `/usr` through the application kind's own bind and
read-only remount (`MS_BIND`, then
`MS_REMOUNT|MS_BIND|MS_RDONLY|MS_NOSUID|MS_NODEV`), `/lib` and `/lib64`
links into it in place of the host's `/usr`, `/lib` and `/lib64`, and
the runtime's loader files in `/etc` in place of the host's, through the
application kind's runtime-entry bind, with no new call, flag or
operation, the descriptor sweep keeping that runtime's lock in stage 1
as an application launch keeps its generation locks (close-on-exec, so
stage 2 starts without it); with `native-glibc`, in place of the host's
`/lib` and `/lib64`, a `/lib` directory of links into td's glibc and
gcc-runtime store outputs on the root tmpfs before its read-only
remount, and a `/lib64` link to it, through the same `mkdir` and
`symlink` the plan already makes, with no new call, flag or operation; at most four admitted program files, read-only
and executable, device and inode checked; and the admitted directories
at their real paths through the same grant bind and hardening loop,
`noexec` but for worktrees and development's private home and shared trees, which keeps
a flag the host set on a row. A sandbox may mount its private home at
the human's home path inside the new root. It prepares each nested view
in the private staging tmpfs, opens or creates real destination directories
relative to pinned parent descriptors, then recursively binds the hardened
view onto the pinned final directory and checks the bind source again.
Development may replace the ephemeral scratch
mounts with four admitted persistent directory binds at compiled targets
`/tmp`, `/var/tmp`, `/dev/shm`, `/run`; only `/dev/shm` is noexec. These use
existing bind operations and identity checks; stage 2 checks mount flags
and writable directories without requiring tmpfs sizes or empty contents.
No syscall surface is added. Admission refuses a pseudo-filesystem mounted below any of them. Stage
2 reads it all back, down to every scaffold directory's names, the
runtime's links, flags and loader entries, and the absence of any
unplanned mount, before it clears capabilities, then
installs the selected profile's filter. For the isolated profile this is
the second compiled program, `WORKSPACE_FILTER`: the standard filter but
for its socket rules, which refuse `socket(2)` for `AF_UNIX` with
`EPERM` and admit `socketpair(2)` only for `AF_UNIX` with `SOCK_STREAM`
or `SOCK_SEQPACKET`, `SOCK_NONBLOCK` and `SOCK_CLOEXEC` masked off. The kind selects
the program; no caller does. The interpreter test runs both programs
over the standard/workspace roster and requires those two to differ only
in their socket rules; development has its own two-ABI interpreter oracle; the C
kernel probe covers the standard, mail, news and web programs, and the workspace
program's kernel behaviour is the ignored live launch tests', which
need unprivileged user namespaces: a Rust probe inside an instance finds
a Unix socket refused, a stream pair made, a datagram pair refused, a
child spawned on std's fork path (which makes a sequenced-packet pair),
and loopback alone. The launcher's stdin and stdout
must be one socket, by `fstat` identity, and an unnamed, connected Unix
stream socket by its row in `/proc/net/unix`, read before the unshare in
the launcher's network namespace: safe file I/O, not `getsockopt`.
Stage 1 keeps it as its
stdio, stage 2 receives the proof pipe, a clone of the socket as stdout
(checked to be a socket, with a zero controlling-terminal field) and the
diagnostic pipe, and the entry receives two clones of the socket and the
null device. Stage 2 sets no data limit: the instance keeps whatever it
inherits. Non-dumpability, the liveness watcher and the reaping are an
application launch's.

There is likewise no `fork`, `pre_exec`, `clone`, `setns`, or caller-
supplied namespace, mount set, or BPF program. A fifteenth syscall, a ninth
prctl operation, a second seccomp operation, a seccomp flag outside the exact
`{0, SECCOMP_FILTER_FLAG_LOG}` set, a fourth ambient sub-operation, a third
unshare flag set, or a compiled seccomp policy beyond the standard, workspace,
development, mail, news and web programs is an amendment here. The mail, news
and web programs (APPLICATIONS.md, "Per-application allowlists") add no syscall or
installation path: stage 2 installs one of them through the same wrapper and
flags, in place of the standard program, for the name and runtime stage 1 selects.

Section 9's development workspace device plan includes /dev/tty through the
existing typed character-device bind, not a new syscall. Its offline variant
uses the existing isolated unshare set and the development seccomp filter.


## 10. `td-busd` — the session bus broker

`td-busd` carries THREE syscalls through one `syscall5` body in
`td-busd/src/sys.rs`: `recvmsg(2)` and `sendmsg(2)` for the SCM_RIGHTS
descriptor passing D-Bus requires of a broker, and `getsockopt(2)` for
exactly TWO value-pinned options at `SOL_SOCKET`, `SO_PEERCRED` and
`SO_PEERPIDFD`. The body is
`syscall5`, like td-compositor now that its private listener also uses
`getsockopt`; the two message calls use three of the five arguments and pass
zero for the rest.

`SO_PEERCRED` is read because the EXTERNAL mechanism in `auth.rs` has
nothing else to check a client's asserted uid against, and the kernel's
answer is the only account of it that the client cannot write. Stable Rust
does not expose it: `UnixStream::peer_cred` is gated behind
`peer_credentials_unix_socket` (rust#42839) and has been since 2017, so
this is an unstable-API gap rather than a preference.

`SO_PEERPIDFD` (value 77, Linux 6.5 and later; td pins a 7.x kernel) is
read because `SO_PEERCRED`'s pid is a NUMBER and the broker's identity
model needs a PROCESS. The kernel samples peer credentials at `connect(2)`
and holds a `struct pid` reference; that keeps the struct alive and does
not reserve the number, which `free_pid` returns to the allocator once the
connecting process is reaped. A peer that connects, hands its socket to a
sibling through SCM_RIGHTS and exits can therefore have its pid recycled
before the broker reads it, and any `/proc` walk built on that number then
describes somebody else — the dangerous direction being a confined peer
resolving unconfined. `SO_PEERPIDFD` returns a descriptor naming the
process itself, and `td-busd/src/lineage.rs` reads
`/proc/self/fdinfo/<pidfd>` before and after its walk: for as long as the
kernel still reports a pid there, the process has not been reaped, so its
number was never free, so every `/proc` read taken in between belongs to
it. Stable `std` has no spelling of this option at all, so unlike
`SO_PEERCRED` it is not even an unstable-API gap.

The pidfd is a liveness ORACLE and not a reservation. The distinction is
worth stating because an earlier draft of `APPLICATIONS.md` §D got it
wrong: holding a pidfd across a reap does not stop the pid NUMBER being
handed out again, which is measured rather than reasoned about — a held
pidfd saw its number reused after some thirty thousand forks. What the
descriptor buys is the ability to ask, and the answer is exact: the pid
while the process is alive, the pid while it is a zombie, and `-1` once it
has been reaped.

Neither wrapper takes a caller-supplied level or option — there is no
general `getsockopt` here, only `peer_credential` and `peer_pidfd` — and
each checks the length the kernel writes back before believing what was
written. A short `ucred` would leave a zeroed uid that reads exactly like
`root`; a short `SO_PEERPIDFD` write is a partly written `i32`, and
adopting an arbitrary descriptor number this process does not own would
hand the broker somebody else's socket to call the peer's identity.

`MSG_CMSG_CLOEXEC` is requested on every receive so a forwarded descriptor
cannot leak through a concurrent `exec`, and `MSG_NOSIGNAL` on every send
so a peer that left mid-write is an `EPIPE` return rather than a signal.
Rust's runtime already ignores SIGPIPE at start-up, so the second flag is
belt-and-braces — but it makes the disposition a property of the call
rather than of process-wide state, which is worth the zero it costs.

### The second scoped allow

This surface has two `#[allow(unsafe_code)]` of different shapes: the `syscall`
instruction, and `OwnedFd::from_raw_fd` for adopting a descriptor the kernel
has already installed. Section 6 preserves that same open-file description for
received SHM pools, keymaps, its descriptor selftest and native clipboard
sources. It keeps server-routed clipboard endpoints in a small safe owner
whose `Drop` reaches its rostered close syscall; consumers needing file I/O
convert that owner into a `File`. The broker instead adopts directly into
`OwnedFd` and has no close syscall: its forwarding needs no file conversion.

A broker forwards whatever an application chooses to send, and
for a socket `open("/proc/self/fd/N")` fails with ENXIO — a socket inode
has no open method — while an `eventfd` or other `anon_inode` fails with
EACCES. Both are ordinary D-Bus payloads. A broker built on the reopen
would therefore refuse to forward exactly the descriptors applications
most want forwarded, and would do it with an errno that looks like a
permissions bug. Reopening also produces a NEW open file description, so
even where it succeeds the receiver gets independent offset and status
flags rather than the shared description SCM_RIGHTS defines; for a pipe
handed between two applications that is a semantic change, not a
different route to the same place.

The adoption appears ONCE, in one private function, and a confinement test
pins that count. Two callers reach it — `receive` and `peer_pidfd` — and
the count that matters is the SITE, because a second adoption site is a
second place to get the ordering rule wrong.

That discipline is an ordering rule rather than a condition, and **the two
callers order it OPPOSITELY**. This is the most confusable thing about this
surface, so both directions are stated here and each is pinned by a test.

`receive` adopts BEFORE it refuses. EVERY descriptor a `recvmsg` returns is
adopted into an `OwnedFd` before `MSG_CTRUNC` is examined, before the count
is compared against the message's UNIX_FDS field, and before any parsing.
The kernel installed those descriptors whether or not the message that
carried them is one this broker will accept, so a check that returns early
ahead of the adoption leaks a descriptor per malformed message — a remote
fd-table exhaustion reachable by a client that only has to be malformed,
not authenticated. There, refusal happens after ownership, never instead of
it.

`peer_pidfd` refuses BEFORE it adopts, and **what that buys is narrower
than a first version of this paragraph claimed.** It keeps `adopt` from
ever seeing a negative number: `OwnedFd` has a validity niche and
constructing one from `-1` is unsound on its own terms, independently of
which descriptor would be closed. That is the whole of it.

It does NOT prevent adopting a descriptor this process never received, and
the first version said it did. A short write cannot produce a foreign
descriptor here: `number` starts at `-1`, this surface is x86-64 by
construction, and a partial write fills from the low byte up — so any
partial answer stays negative and is refused whichever way the two
statements are ordered. What CAN produce one is a wrong option number,
since a different option answers a whole `i32` of something else; a
mutation to `SO_PASSPIDFD` yields `0`, and adopting stdin aborts the process
on the double close. Neither the ordering nor the length check catches that.
The value pin at the constant and its confinement test are what catch it,
and the first version of this paragraph narrated that abort as the thing
the reordering fixed. It fixed nothing about it.

The length is checked because `getsockopt` clamps to whatever the caller
asks for, and a short ask is answered short. Measured against the kernel
rather than inferred: ask for two bytes and it writes two, reports two, and
installs the pidfd regardless — a descriptor whose number was never
delivered and which therefore cannot be closed. So asking for exactly
`sizeof(int)` is the load-bearing part, the check is what notices a kernel
that answers otherwise, and "installed alongside a short length" is a real
kernel behaviour rather than the self-contradiction an earlier draft called
it. Such a leak would also not be bounded by the connection ceiling:
connections come and go, so one leak per accept exhausts the table over
time rather than plateauing.

### Deliberately not here

`close(2)` is NOT on this roster, and its absence is the point of taking the
adoption: `OwnedFd` means `std` performs every close, so the crate has no close
of its own. Section 6 needs one because its server retains exact endpoints in a
safe raw owner and disposes refused ancillary descriptors before adoption.
This broker instead adopts every admitted descriptor immediately
and pays for its second allow by giving back a syscall.

There is no `poll(2)` or `epoll_*`. Stable `std` exposes neither, and
readiness multiplexing would be a FOURTH rostered syscall bought for a
scalability the session bus does not need; `td-busd` serves one connection
per thread and blocks in `recvmsg`, which is the design decision recorded
in `td-busd/src/transport.rs` rather than an oversight. There is no
`socket(2)`, `bind(2)`, `listen(2)`, `accept(2)`, or `connect(2)` — safe
`std` `UnixListener`/`UnixStream` do all of those, and the raw layer only
ever borrows a descriptor `std` already owns. There is no `mmap`, no
`fcntl`, and no credential-changing call of any kind: this broker reads a
uid and never assumes one. A fourth syscall, a THIRD socket option, or a
third scoped allow is an amendment here and to `APPLICATIONS.md` §D in the
same landing.

## 11. `td-profiler` — continuous system observation

The profiler carries exactly TWELVE syscalls through one x86-64 `syscall6`
instruction: `perf_event_open(2)`, `mmap(2)`, `munmap(2)`, `ioctl(2)`,
`close(2)`, `clock_gettime(2)`, `setgroups(2)`, `setgid(2)`, `setuid(2)`,
`socket(2)`, `bind(2)`, and `recvfrom(2)`.
One module-level allowance covers that instruction, atomic acquire/release
accesses to the kernel-owned perf ring head and tail, bounded metadata-header
reads used to validate the data offset and size, and the bounded copy from the
data mapping after the acquired head. `Ring` owns the mapping, checks the
kernel-returned data offset and power-of-two size against the exact mapped
extent, refuses an overrun or malformed record, copies bytes before they leave
the module, advances `data_tail` with the acquire/release ordering the ABI
requires, and unmaps on drop. No raw pointer reaches collection or reporting
code.

`perf_event_open` receives one of two compiled 128-byte attribute layouts. The
metadata event is `PERF_COUNT_SW_DUMMY` and pins mmap, mmap2, comm+exec, task,
`sample_id_all`, `use_clockid`, and the identifier/TID/time/CPU trailer. The raw
schema accepts context-switch records for forward compatibility, but this
layout does not request them until off-CPU attribution is modeled. The sampling
event is `PERF_COUNT_SW_CPU_CLOCK`, frequency mode, the same clock and identity
fields plus IP and callchain, and excludes kernel and hypervisor execution.
Both are system-wide for one compiled CPU number, with pid and group fd -1 and
only `PERF_FLAG_FD_CLOEXEC`; the caller supplies the rate but no event type,
sample layout, flags word, pid, or group.

The `ioctl` entry point is private to this module and is reached with exactly
four pinned requests: `PERF_EVENT_IOC_ENABLE`, `PERF_EVENT_IOC_DISABLE`,
`PERF_EVENT_IOC_SET_OUTPUT`, and `PERF_EVENT_IOC_ID`. SET_OUTPUT redirects the
CPU-clock event into that CPU's metadata ring; ID writes one live `u64`; enable
and disable take argument zero. `mmap` is exactly shared read/write over the
metadata descriptor at offset zero for one metadata page plus a power-of-two
data page count. `munmap` receives only the owned pair. `close` receives only
the event descriptors and the kernel-notification socket created by this module.

`UeventSocket` owns that socket without exposing its descriptor. Creation is
pinned to AF_NETLINK (16), SOCK_DGRAM|SOCK_CLOEXEC|SOCK_NONBLOCK (0x80802),
and NETLINK_KOBJECT_UEVENT (15). Bind takes the owned descriptor and a
12-byte sockaddr_nl with family 16, zero pad and port, and multicast group 1.
Receive takes only that owned descriptor and a borrowed writable byte slice,
with MSG_DONTWAIT|MSG_TRUNC (0x60), a live 12-byte sender address and a
four-byte in/out length. The returned address must have the expected size
and family. Only sender port zero and group 1 reach the kernel-event parser;
other senders are discarded within the same bounded drain. Zero or oversized
kernel datagrams and every error except EAGAIN/EINTR fail observation.
EAGAIN ends a drain; EINTR consumes an attempt. The object closes on every
setup error and on drop. It never sets NETLINK_NO_ENOBUFS and carries no
send, connect, listen, socket-option, ancillary-data or descriptor-adoption
operation. The safe topology module alone constructs and consumes this
endpoint, with the sequence/loss policy in `td-profiler/DESIGN.md`.
Tests pin all request values, address layout, call counts, close-on-exec
and nonblocking flags, and the absence of an export or control operation.

`clock_gettime` is pinned to `CLOCK_MONOTONIC`, the clock selected in both event
attributes, so startup fences, ring records, and capture coverage share one
domain. The credential calls occur exactly once in the security order
`setgroups(0, NULL)`, `setgid(profiler)`, `setuid(profiler)`, after event setup
and startup inventory and before sampling is enabled. Collection reads
`/proc/self/status` through safe `std` and refuses unless all four uid/gid slots
and the empty supplementary group list agree.

Deliberately absent are ptrace, BPF, network/control sockets, `openat`, `statx`, caller-supplied
ioctl requests, another perf event type, kernel samples, and a signal handler.
Ordinary capture files, `/proc` and `/sys` reads, fsync, and atomic rename use
safe `std`. A thirteenth syscall, a fifth ioctl request, another socket
family/protocol/group or receive flag, another event layout, a second
scoped unsafe allowance, or any pointer escape from `sys.rs` is an amendment
here and in `td-profiler/DESIGN.md`.

## 12. `td-portal` — the shared credential-descriptor module

`td-secret/src/sys.rs` carries exactly THREE syscalls through one x86-64
`syscall5` instruction: `recvmsg(2)`, `sendmsg(2)`, and `close(2)`, plus one
function-scoped `File::from_raw_fd` adoption. Safe `UnixStream` carries every
descriptor-free message; the raw layer carries only descriptors. §12 is this
module's canonical record: td-portal, td-secret (§15) and td-open (§23) all
compile the same physical source with `#[path = "../../td-secret/src/sys.rs"]`
and none has an independent copy. The message headers, the bounded ancillary
parser and the receive and send loops are its safe child `scm.rs`, which names
no syscall, number, flag or adoption and reaches the kernel only through this
module's `recvmsg` and `sendmsg` wrappers. td-compositor's raw module (§6)
mounts the same child under its own wrappers, flags, capacity and adoption;
that shares the parser, not this module, so td-compositor is no caller of it.
It borrows the stream and the descriptor it sends; no
socket creation, connection, path lookup, or caller-selected ancillary type
enters the surface.

The private Wayland dialog that was this module's original consumer no longer
uses it. The FileChooser dialog runs over the shared `td_ui::client`, whose own
transport module owns the keymap fd and the SHM pool descriptor passing (§19).
So td-portal passes no Wayland descriptor. Its use of the module is in
`td-portal/src/secret.rs`: the secret store's one send caller, whose exact
provenance §15 details, and the bus reader's one receive with its one
adoption call and one disposal call. The bus reader adopts each received
descriptor at receipt, so OpenURI.OpenFile's descriptor has a single
`File` owner until the frame's consumer drops it.

Every receive requests `MSG_CMSG_CLOEXEC`, parses at most 128 ancillary bytes,
accepts only `SOL_SOCKET`/`SCM_RIGHTS`, and records a content or policy refusal
while valid framing remains walkable. It closes every recognizable installed
descriptor before returning that refusal. A structural framing error closes
everything collected through the last trusted boundary and returns because
later records cannot be identified; Linux closes descriptors that do not fit
the supplied control buffer. The one adoption allowance calls `File::from_raw_fd`
after refusing a negative number; its caller removes the descriptor from its
sole raw disposal queue before adoption, and File owns every subsequent close.
This is a source-pinned provenance contract, not authority conveyed by a raw
integer, and it avoids a procfs reopen and its second inode permission check
across UIDs.

The send path emits exactly one descriptor with a 24-byte control buffer and
fixed `SOL_SOCKET`/`SCM_RIGHTS`. `sendmsg` pins `MSG_NOSIGNAL` so a peer
departure is an error rather than a process-wide signal, and carries the first
bytes and descriptor atomically; a short body write continues through safe
`UnixStream` and the descriptor is not sent a second time. `close_raw` is
private to the raw module; its crate-visible disposal helper takes descriptor
numbers for refused or unused ancillary data, and its callers pass only numbers
returned in a connection's `Received` value or moved into its bounded pending
queue. That provenance is a source-level contract, not something the helper's
raw-fd type can express.

Confinement tests inventory every portal source file and pin the three syscall
numbers, the instruction and exact adoption body with two scoped allowances,
both ancillary constants, and `MSG_CMSG_CLOEXEC`/`MSG_NOSIGNAL`; the secret
store's own send, receive, and discard call sites are pinned in `secret.rs`.
There is no general descriptor-forwarding API, raw descriptor owner, mmap,
fcntl, ioctl, credential call, or network socket in td-portal beyond this. A
fourth syscall, a second ancillary kind, a third scoped allowance, another
production caller, or another raw descriptor adoption is an amendment here and
in `APPLICATIONS.md` in the same landing. A raw module other than this one and
td-compositor's mounting `scm.rs`, or a name added to `scm.rs`'s one pinned
`use super::` import, is an amendment here.

## 13. `td-audio` — the ALSA playback back end

`td-audio` is the audio daemon `APPLICATIONS.md` §K designs: the PCM back
end, the mixer above it, a tone fixture, and the PulseAudio-protocol server
that serves clients over a Unix socket. The dedicated `audio` account §K.5
specifies is a rung of its own and lands separately; nothing here creates an
account or a directory.

The protocol codec, meaning the framing, tagstruct and command table, lives
in `td-pulse`, which the daemon links by path and the td-audio recipe
compiles to an rlib. That crate forbids `unsafe` and names no device or
refused request, and no OS facility outside its `socket` module's
connected Unix stream, the stream's path, its io traits and errors and a
monotonic clock: the safe std transport its controllers share. Its own
tests, and the recipe's scans of every
staged file, pin this, so it adds nothing to this surface.

§I's rung 25 and §K.5 both call this "surface #11". That was already
`td-profiler` when the audio reversal reached the ladder, and `td-portal`
has since taken #12, so both are corrected to #13 in the landing that adds
this section. A surface number that names a different crate is the one
error this roster cannot absorb, because the roster is the number.

**Three syscalls.** `ioctl(2)`, carrying exactly the eleven PCM requests
§K.4 pins and the five control requests of the card's mixer; `poll(2)`, which is how a writer waits for the device to make
room and how the daemon waits on its clients and its device together; and
`getsockopt(2)`, pinned to `SOL_SOCKET`/`SO_PEERCRED` with a 12-byte
`struct ucred`, which is how §K.5 authorizes a peer. Everything else rides
`std`: the PCM node is an ordinary `std::fs::File` opened
`O_WRONLY|O_NONBLOCK`, `/proc/asound/pcm` and each card's `id` are
ordinary reads, and the
socket is a `std::os::unix::net::UnixListener`. There is no descriptor
adoption and no mapping — this is the plain shape §§1–5 and 7–9 have.

**`getsockopt(2)` is one syscall onto a wide space of operations, exactly as
`ioctl(2)` is,** so the surface is the (level, option) PAIR rather than the
number in `rax`: `SOL_SOCKET` (1) and `SO_PEERCRED` (17), both pinned by
value, with the 12-byte length pinned too and the length the kernel writes
back checked rather than assumed. `SO_PASSCRED` is 16 and `setsockopt(2)` is
syscall 54 — the neighbours a slip reaches — and the confinement tests refuse
both by name. A second option, or `setsockopt`, is an amendment here.

**One scoped `#[allow]`, on the raw entry point and nowhere else.** Not on
`mod sys;`: a module-level allowance exempts every line of the module, and a
review demonstrated the consequence by appending a second, arbitrary
`unsafe` block to `sys.rs` and watching every confinement test still pass.
The function-level allowance is sufficient on its own, so the module-level
one does not exist.

**The bound is a count of the keyword, not a match on its shape.** Matching
shapes was tried and does not hold. A second review broke every shape-based
assertion three ways, compiling and running each: a block comment between the
keyword and its brace, which is not whitespace and so survived the squeeze; a
`cfg_attr` wrapping the allowance, which is not the literal the attribute
counter looked for; and `//` inside an ordinary string literal, which blinded
the line-comment strip for the rest of that line. Stripping comments cannot
be made exact either — Rust block comments nest, and a string may contain a
comment opener — so the tests count occurrences of the keyword itself, per
file, against a pinned number. Rust has one spelling of it and no way to
introduce a region without the text being present.

**The pins carry no slack, and that is what makes them a bound.** A
confirmation pass broke the first version of this rule, which pinned counts
that were mostly prose. A count with room in it is a budget: delete a sentence
that names the keyword, add a region that uses it, and the total does not
move. That escape compiled, read arbitrary memory, and passed every test and
the staged-source scan. So the budget is spent to nothing. Each pin equals
exactly the tokens that must be there — the crate-level denial in the root,
the scoped allowance and its block in `sys.rs`, three across the scanned set —
and no comment in either file may name the keyword; the prose says "the
keyword" instead. The staged-source scan in the recipe pins the same numbers
over the bytes that ship, and the conditional-attribute form is refused
outright, since it can spell any attribute the other assertions name.

**And the scanned set is derived, not written down.** Three passes broke this
confinement and the third one named the reason the first two kept working:
both scans read a list somebody typed, and neither list was checked against
the files the compiler actually reads or the recipe actually stages. A file
in `src/` that no list mentions is reached by an include-by-path, which needs
no module declaration, and it was staged, compiled and shipped with its own
allowance while every assertion passed. So the crate's list is now checked
against the directory, subdirectories are refused, include-by-path is
refused, module declarations are read from whole file text rather than line by
line, and the recipe's scan is built from the `WriteFile` steps the recipe
emits rather than from the module table those steps happen to be generated
from. The counts and the shapes bound what is scanned; these are what make
"what is scanned" mean the crate.

**One inline-assembly block, with five argument registers.** `getsockopt(2)`
takes five arguments; the ioctls and `poll` reach the same block through a
three-argument forwarder that supplies zeros. That is deliberately one
register mapping rather than two: `r10`, not `rcx`, is the fourth syscall
argument, and a second block would be a second place to get that wrong.

**The eleven requests, each pinned by value:** `PVERSION` (`0x80044100`),
`INFO` (`0x81204101`), `HW_REFINE` (`0xC2604110`), `HW_PARAMS`
(`0xC2604111`), `SW_PARAMS` (`0xC0884113`), `DELAY` (`0x80084121`),
`PREPARE` (`0x00004140`), `START` (`0x00004142`), `DROP` (`0x00004143`),
`DRAIN` (`0x00004144`), `WRITEI_FRAMES` (`0x40184150`). A twelfth PCM
request is an amendment here. `ioctl(2)` is one syscall onto an unbounded
space of operations, so the number in `rax` is not the surface — the
request in `rsi` is.

**The card's mixer, five control requests, each pinned by value.** A codec
boots with its output amplifiers muted and its master gain at the bottom,
and the kernel leaves them to userspace, so the active output's card,
and for the microphone mute each offered card with a capture device
(§K.4, "The microphone mute"), has its control node,
`/dev/snd/controlC<card>`, opened read-write and
`O_NONBLOCK` by `card.rs` alone (§K.4, "The card's mixer"), for
`ELEM_LIST` (`0xC0505510`), `ELEM_INFO` (`0xC1105511`), `ELEM_READ`
(`0xC4C85512`, the headphone jack's state, §K.4 "Ports"), `ELEM_WRITE`
(`0xC4C85513`) and `TLV_READ` (`0xC008551A`). They are composed through a
second composer over the same shared one, naming the control type byte
`'U'` as the PCM composer names `'A'`. Adding, replacing, removing or
locking an element, writing a TLV, `SUBSCRIBE_EVENTS`, the card, hwdep,
PCM, rawmidi and UMP enumeration requests and the power requests are
refused by name; a sixth control request is an
amendment here. `ELEM_LIST` is the one that carries a pointer: its wrapper
builds the 80-byte `snd_ctl_elem_list` itself, names the page's own
capacity as `space`, and refuses a `used` the kernel reports beyond it.
`TLV_READ`'s wrapper writes the head of `snd_ctl_tlv` itself, so the
`length` the kernel may write past it is the buffer's own room; a longer
tree is the kernel's `ENOMEM`. `ELEM_INFO` and `ELEM_WRITE` take
`ElemInfo` (272 bytes) and `ElemValue` (1224 bytes) newtypes. A test
mirrors each structure from `<sound/asound.h>` with `#[repr(C)]` and has
the compiler measure every length and offset these use.

**No `mmap(2)`, and that is the design rather than an omission.** §K.4
refuses the mapped-ring machinery outright: `SNDRV_PCM_ACCESS_RW_INTERLEAVED`
drives the device through write ioctls and `poll`, and the kernel paces the
writer. Taking the mapped ring would add a status page, a control page,
`SYNC_PTR` and shared-memory boundary arithmetic to the surface in order to
save a copy that is under 200 KiB/s at 48 kHz stereo `S16_LE`. The
confinement tests refuse `SYNC_PTR` by name.

**The control node is named once.** Its path literal appears in
production code in `card.rs` alone, which the tests hold, and the refused
control requests are refused as DECLARED constants; that is a narrower
claim than "refuse the names crate-wide" and it is the accurate one,
because a request number the code composed inline would not be caught by
a name-based scan. What closes that gap is a different test: every call
site is pinned WHOLE, and each composer is used only where a request
constant is declared, so an operation outside the roster has nowhere to
be written.

**No capture.** `READI_FRAMES` and `READN_FRAMES` are outside the surface,
which is what makes §K.5's "no microphone in v1" a property of the code
rather than a policy that could be forgotten.

**The request numbers are composed from the pinned struct lengths.** The
size field of an `_IOC` request encodes how many bytes the kernel copies, so
`0xC2604111` and the 608-byte `snd_pcm_hw_params` are the same fact written
twice. `sys.rs` writes it once: `ioc(dir, nr, LEN)` derives the request from
the length, and changing the length changes the request, which the kernel's
dispatch answers with `ENOTTY` rather than with a copy of a size nobody
intended. A test pins the resulting values against a compile of the UAPI
header, so a WRONG length cannot hold still either.

That prevents one of the two failures, not both. The kernel copies the
encoded number of bytes through whatever pointer it is handed and cannot
know how large the caller's allocation is, so a correct request with an
undersized buffer is still an out-of-bounds write. The second half is
discharged by type: `PcmInfo`, `HwParams` and `SwParams` are newtypes over
fixed-size arrays, one per request, and no call site sizes a buffer or
composes a request by hand. `WRITEI_FRAMES` is the one request whose payload
length is not fixed by its type — it names a frame count the kernel reads
through a caller pointer — and its wrapper refuses a count the slice cannot
back before any pointer is passed.

**Every constant here is an x86-64 fact.** `snd_pcm_uframes_t` and
`snd_pcm_sframes_t` are pointer-width, so the 608-byte layout, the request
that encodes it, `DELAY`'s argument and `snd_xferi` all differ on a 32-bit
target, and `_IOC`'s own bit layout differs on some architectures again. A
`compile_error!` refuses any other target rather than letting a second
architecture inherit these numbers and issue well-formed ioctls with the
wrong size field — which is exactly the out-of-bounds case above.

**The socket is not the gate; the peer's uid is.** §K.5 puts the socket at
`/run/td-audio/native` with mode 0666 in a 0755 directory, deliberately, so
that a jailed application can reach it — and authorizes on `SO_PEERCRED`
instead, "in code that can say why it refused". The credentials are set by
the kernel at `connect(2)` and cannot be forged by the peer, which is why
§K.3 authenticates this way rather than by the cookie; the cookie is still
parsed at its exact 256-byte length and then ignored.

Confinement tests inventory every source file, pin all three syscall numbers
by value, pin the socket level and option by value, pin all sixteen request
compositions, pin the single inline-assembly block whole and every call site
whole, hold the raw entry point private and unnamed outside its definition
and calls, pin the per-file count of the keyword itself, count unsafe regions
in every syntactic form, check the scanned list against the files on disk and
the recipe's scan against the steps it stages, refuse the inner attribute form
of the allowance, refuse a conditionally written attribute, a block comment, an
include-by-path, a subdirectory, and a module declared outside the crate root,
and refuse the mmap family, the capture transfers, the control requests
outside the five, and the control-node path literal outside `card.rs`. A
fourth syscall, a twelfth PCM or sixth control request, a second socket
option, a second scoped allowance, or any descriptor adoption is an
amendment here and in `APPLICATIONS.md` §K in the same landing.

## 14. `td-editor` — the Wayland scratch editor

The editor's `sys.rs` imports two safe wrappers from `td-fs/src/entry.rs`.
That shared module carries exactly TWO x86-64 Linux syscalls through one
function-scoped instruction: `flistxattr` (196) and `renameat2` (316). It
adopts no descriptor: the Wayland transport — `recvmsg`, `sendmsg`,
`fcntl` pinned to `F_DUPFD_CLOEXEC` and the one adoption site — and the
clipboard destination owner's `fcntl` pinned to `F_GETFL` and `F_SETFL`
are td-ui's (§19), which the editor depends on by path and reaches only
through the toolkit's connection and its `clipboard::Outgoing`. Safe
`std` owns file creation/unlinking and every close. No raw pointer
escapes this private module. Other architectures are refused at compile
time rather than inheriting its ABI.
The core, layout, renderer and controller still have no raw boundary.

`flistxattr` is the file adapter's attribute query. `files.rs` alone calls
`has_attributes` with a borrowed, opened regular file: the destination before
replacement and the prepared/published temporary inode. Copy also queries
its already-opened parent directory before and after its permission probe.
A minimal default ACL can override umask and collapse into ordinary mode
bits on the child, so inspecting only that child cannot exclude inheritance.
Confinement pins both parent inspections and the shared query helper.
The wrapper fixes
both list pointer and size to zero, returns whether the kernel reports any
listable names, and propagates every query error. No name, value, allocation,
attribute mutation, descriptor adoption or caller-selected pointer crosses
this boundary. Stable `std` has no extended-attribute query. File ownership
and mode use safe `fchown`/`File::set_permissions`, with readback; ordinary
open/read/write, hard-link publication, rename, unlink and sync use `std` too.
An unsupported query refuses saving, not just replacement. Attributes hidden
from the calling credentials are not proven absent by Linux's listing API;
the exact supported-file boundary is recorded in `td-editor/DESIGN.md`.

The td-util tar writer also queries the opened archive and staged file for
attributes before replacing a regular archive. It uses the same size-only
wrapper.

The editor file adapter, td-util tar writer and td-ssh-keygen signature publisher call
`rename_entry`, borrowing opened source and
destination directories and two literal Unix basenames. The wrapper rejects empty, dot, dot-dot,
slash-containing, NUL-containing and over-4096-byte names, owns both C
strings across the call, pins the first and third arguments to those borrowed
descriptors, and fixes flags to `RENAME_NOREPLACE` (1). It cannot overwrite,
exchange, follow a final symlink, or adopt a descriptor. The file adapter
permits cross-parent moves only for regular files; cross-filesystem moves
fail without copying or deleting anything as a fallback. Both parent handles
are checked before publication and synced and checked afterward.
The one instruction now accepts five arguments (r10/r8 for the last two);
the existing three-argument callers pass zero for both extra registers.
Unsupported kernels/filesystems return an error; there is no fallback to
overwriting std rename or a copy/unlink sequence. Source observations and
no-follow O_PATH handles use safe std; they detect stale entries but cannot
provide a source-inode compare-and-swap against a same-authority racer.
After kernel success the worker always reports publication and updates file
paths, even when sync/readback fails. See the editor rename contract.

The clipboard destination owner and its `fcntl` status commands are
td-ui's (§19), reached as `td_ui::clipboard::Outgoing`, which the
editor's `transfer` module re-exports as its `Outgoing`; the editor
keeps `transfer::Incoming`, the receiver over a private socket pair
this process makes nonblocking with safe `std`. The window hands
`Outgoing` the send right td-ui's client delivers typed and passes the
client a fresh private socket endpoint for receiving selected UTF-8
text.

Received rights reach the editor only through td-ui's client (§19), which
pops every right it consumes: the keymap's, whose compiled or refused
outcome the editor acts on without seeing the descriptor, and the data
source's send, whose right the client hands the editor as an owned
descriptor after checking the complete schema. The editor pops no right of
its own. Tests inspect sent SHM pools through td-ui's `peer::drain` (§19).

The editor's one descriptor consumer is td-ui's `clipboard::Outgoing`,
which takes the send right the client hands on for a live source and a
supported MIME; the editor drops it while an outgoing writer is pending;
what the client drops before handing on is §19's. No clipboard endpoint
is reopened through procfs or admitted as a regular file. Destination
writes use std and assume Rust's ignored SIGPIPE disposition, as
documented by the transfer API.

The editor hands td-ui's descriptor send (§19) only the producer side of
a fresh private UnixStream pair for `wl_data_offer.receive`; the SHM
backing files are td-ui's client's. The receiving side uses safe
std nonblocking mode, is bounded to 1 MiB and is never mapped or written to
disk. The local producer owner is dropped after the request is sent.

Confinement tests derive the local source inventory from the directory and
pin that no source is mounted by path (the shared font, font data and wire
sources are reached through td-ui), per-file keyword counts without prose
slack, the function-only allowance, the complete raw source fingerprint,
syscall values, all production wrapper call sites, that no file adopts a
descriptor, that the Wayland adapter pops no right and that neither it
nor the transfer module names the raw module.
Conditional allowances, include paths, nested source directories and
generated source includes are refused. Kernel tests of the transport and
of the clipboard destination owner are td-ui's (§19); the editor's
exercise its paste receiver over real sockets and the file transaction
against a scripted peer.

No mmap, ioctl, GPU access, poll, close syscall, credential call, child exec,
raw environment-fd adoption or other received-fd consumer is authorized here. A
third syscall, another caller, incoming descriptor consumer, or
additional allowance amends this section and `td-editor/DESIGN.md` in the
same landing.

## 15. `td-secret` — the credential portal client

The explicit `check-portable-token --create-test-credential` diagnostic
adds one function-scoped syscall instruction in `pin_sys.rs`. It admits
Linux x86-64 only. Its safe wrappers borrow a live terminal descriptor and
own all kernel buffers until return. `ioctl(16)` has exactly TCGETS
(0x5401) and TCSETSF (0x5404), each operating on the kernel's 36-byte
termios layout, not libc's structure. TCSETSF flushes pending input on
entry and restoration; it can wait for terminal output to drain. The PIN
reader clears echo, canonical processing, signals and input transforms,
checks the accepted mode, and restores the exact saved mode. Restoration
is attempted on every normal error and Drop; process termination or a
failed terminal driver cannot guarantee restoration or bounded teardown.
This is host-owned input, not secure attention or a td authorization path.

`poll(7)` receives one eight-byte repr(C) pollfd, requesting only POLLIN
with a fixed 50 ms timeout. Disconnect/error events refuse. The safe reader
uses O_NONBLOCK and checks the original operation deadline around input;
poll readiness alone grants no secret release. `prctl(157)` is fixed to
PR_SET_DUMPABLE(4, 0), followed by PR_GET_DUMPABLE(3) requiring zero.
Unused syscall argument registers are zero. There is no restore-to-dumpable
API. The diagnostic calls this before PIN/crypto work and also requires
td-secret's memory rule: no swap on storage (zram without a writeback
device keeps its pages in memory) and a zero core soft limit. A trusted
host kernel, root and
terminal are prerequisites; suspend/hibernation integration and
ordinary-account Guix use are not admitted by this diagnostic. The portable
vault's standalone host adapter calls the same protection, under the same
swap and core-limit requirements, before any PIN or vault key enters an
ordinary desktop account's process; it adds no syscall or request.

The private notebook service uses that same process protection through
`portable_host.rs`, after its immutable service-identity and inherited
root-owned socket admission. It accepts no storage-swap override. Its
`notebook_wire.rs` framing, private token-result adapter and service engine
use only safe std and add no syscall or descriptor-adoption site. The shared
`frames.rs` endpoint helper also admits an explicitly reserved non-root
service UID; the existing token and storage workers still require UID zero.
The notebook startup additionally verifies GIDs, supplementary groups and
zero effective capabilities before duplicating stdin.

Only `pin_terminal.rs` calls the terminal wrappers; only `token_check.rs`
and `portable_host.rs` call process protection. No descriptor adoption,
mapping, signal handler or general request interface is added. Tests pin
the raw surface and use real PTYs for echo, cancellation, timeout and
restoration. Those real PTYs come from the test-only fixture T4 records.

td-secret is a library with a binary that only calls its `run`. The
library's one other public module, `pass`, the notebook API td-pass
links (`td-secret/PORTABLE.md`), reaches these surfaces only through the
portable host adapter's process protection and token worker, and the
host-event watcher's descriptor receive below; linking it adds no
syscall, request or allowance. td-pass itself forbids unsafe code, and
its confinement test confines td-secret to its backend file, which holds
the vault thread and the host-event watch, and its worker dispatch.

The client compiles surface 12's `td-secret/src/sys.rs` directly: the
same three-syscall instruction and exact descriptor-adoption allowance.
`client.rs` and the host-event watcher below are its only descriptor
receivers. Each D-Bus frame retains at most one SCM_RIGHTS descriptor;
an owning guard closes it on every refusal and drop. An authenticated
`td.Secret1.Retrieve` reply transfers that one descriptor through the
shared exact adoption function. The file must be regular, unlinked, and
at most 4096 bytes. The client reads it positionally from zero, checks
for growth beyond its advertised extent, and writes the credential to
its stdout pipe, which td-mail captures directly without a shell.
Applications import no cryptographic implementation.

The receive loop reads exactly the current D-Bus frame, negotiates descriptor
transfer, checks the declared descriptor count, and never assigns a descriptor
from another frame to a reply. One deadline bounds the whole exchange and a
32-frame limit bounds unrelated traffic. Confinement tests pin the shared
module, sole receive/adoption sites and disposal guard.

The portable vault's host-event watcher, `portable_events.rs`
(`td-secret/PORTABLE.md`), reads the system bus through the same receive
wrapper after negotiating descriptor transfer. A frame keeps at most one
descriptor under an owning guard that closes it on every refusal and
drop; any more are closed as they arrive and the frame is passed over.
Only an `Inhibit` reply whose one `h` argument names it gives up its
descriptor, through the same exact adoption function: logind's
sleep-delay inhibitor, held until its owner drops it. It adds no
syscall, request or allowance; confinement tests pin its sole receive,
adoption and disposal sites and these two files as the crate's only
receivers.

Surface 12 also has one additional send caller in `td-portal/src/secret.rs`.
It sends only a read-only descriptor for an already-unlinked regular file,
after obtaining the requester application identity from the broker and
reading that application's named credential. Secret bytes are written only
after unlinking. The credential method accepts no incoming descriptor.

After fd negotiation, the portal's bus reader also uses the shared receive
wrapper. It adopts every received fd at receipt through the one adoption
function, each number leaving the received list before its adoption; if an
adoption is refused, the numbers not yet adopted are disposed of through the
crate-visible helper and the reader stops. The frame carries the adopted
`File`s with its count for bounded D-Bus decoding. Only OpenURI.OpenFile
keeps one, which it reads with positional reads and drops after copying it
for Firefox (APPLICATIONS.md §E row 4); every other descriptor-carrying call
drops them and is answered with InvalidArgs rather than terminating the
service. Oversized frames retain the existing bounded drain. This adds a
production caller of the existing adoption function and no syscall,
ancillary kind or allowance.
This receive, adopt and dispose set is confined to secret.rs and pinned in tests.

## 16. `td-authd` — the secure-attention authority channel

The initial private-channel surface has four x86-64 Linux syscalls through one
function-scoped instruction: recvmsg(47), setsockopt(54), getsockopt(55), and
poll(7). Another function-scoped allowance adopts freshly installed nonnegative
descriptors into OwnedFd. Safe std owns byte sends, stdin duplication, socket
timeouts/shutdown, descriptor metadata and every close. Other architectures
are refused. This prerequisite enables no consent or secret-store operation.

The socket options are fixed to SOL_SOCKET(1), SO_PASSCRED(16)=1,
SO_PASSPIDFD(76)=1, and SO_PEERCRED(17) with an exact twelve-byte ucred result.
The latter authenticates the root socketpair creator, not its later peer.
Each receive instead admits one SCM_CREDENTIALS(2) and one SCM_PIDFD(4).
The kernel supplies the message sender's identity. Its uid must match the
configured peer, and a retained live pidfd's device/inode identity must match
each subsequent receive. A PID is never used to authenticate or signal it.

Recvmsg fixes MSG_CMSG_CLOEXEC(0x40000000), one borrowed byte slice, and 128
aligned control bytes. Recognizable SCM_RIGHTS(1) and SCM_PIDFD descriptors
are immediately owned, including after a policy refusal while framing remains
trustworthy. Truncation, unsupported records, duplicate/missing identities,
invalid fields or bounds drop all delivered owners. No received descriptor is
exposed beyond the private channel implementation. Only the admitted peer
pidfd remains open. Poll uses one borrowed pidfd, POLLIN(1), and timeout zero;
any event or error refuses liveness, including when stream bytes remain.
The workspace intake also borrows one UnixStream for `channel_open`,
requesting only POLLRDHUP(0x2000), with timeout zero and unused arguments
zero. Any returned event or syscall error ends its owned helper. The fixed
repr(C) eight-byte pollfd remains alive through the synchronous call; no
pointer escapes, no byte is read, and no descriptor is adopted. This wrapper
is unused by the compositor which compiles the same module.

Confinement tests inventory the complete production source, pin keyword counts
without prose slack, function-only allowances, both bodies, ABI layouts, all
syscall and option values and production callers. A fifth syscall, new option,
caller, descriptor consumer or allowance amends this section and
td-authd/DESIGN.md in the same landing. The fixed-program launch consumer adds no
raw syscall or descriptor-adoption surface. Its startup admits only the three
standard descriptors before the channel greeting. Safe std replaces all three
with `/dev/null` for every child; the Channel sender-pinning greeting
precedes the first spawn. The unprivileged terminal-exec path checks its
already-dropped identity and exact session cgroup before a fixed exec. Safe
std creates a new process group for the terminal helper; neither path adds
a raw syscall or credential switch.
The closed request roster also admits task manager request 07. After the
same credential and cgroup checks, it execs only /bin/td-taskmgr with no
arguments and the fixed human Wayland socket. This ordinary human program
retains the system PID view and current signal permissions; it gains no
elevation or authority descriptor. Requests 08, 09 and 0b are the same
fixed exec of /bin/td-editor, /bin/td-photo or /bin/td-dua with no
arguments, request 0a of /bin/td-review with the one fixed argument
--choose-repo, and request 0c of /bin/td-agent with no arguments and
three fixed environment variables, each started in the verified account
home. Request `22` is the same fixed exec of /bin/td-software, started
at / with one fixed environment variable and either no arguments or the
one pair `--select NAME`, for an application name in the registry
grammar that root checks and terminal-exec checks again. Request `30`
is the task manager's fixed exec of /bin/td-mixer, the sound panel, with
no arguments and the fixed human Wayland socket. They add no raw
syscall, descriptor or credential operation.
Request 0d starts no human program: root itself runs the fixed
/bin/td-svc client with `start NAME`, for an application name in the
registry grammar that root's immutable registry holds, through the same
cleared spawn, and nothing else; 0f runs it with `status NAME` for such
a name. Request 0e, which started the retired update unit, is refused.
They add no raw syscall, descriptor or credential operation either.
Request 24 starts no human program either: root runs its own fixed
/bin/td-authd application-cache with the human's UID, a validated
application name and one of five fixed verbs through the same cleared
spawn, reading its output through a safe std socketpair; it adds no raw
syscall, descriptor or credential operation.
Confinement pins the complete startup and launch sources as well as the raw
channel boundary.

The compositor's optional authority client compiles §16's exact channel and
raw modules under `authority::{channel,sys}`. This adds the shared fixed
setsockopt and pidfd poll calls and their two function-scoped allowances to
surface 6; it adds no operation to the shared raw module. The Wayland raw
module remains separate and unchanged. Only the authority client calls the
shared Channel constructor; no private-channel descriptor reaches the
Wayland or clipboard interfaces. Its greeting occurs before the first
worker; one worker then owns framed exchanges, and the authority-mode launcher
creates no child process. Original stdin remains exclusive in the compositor.
Both crates pin the shared source, while compositor confinement pins the two
shared include paths and the startup/worker caller roster. The target recipe
stages those exact sources and runs their transport and client-policy tests.

### Named credential intake boundary

The named-write intake has a separate shared raw module,
`td-authd/src/secret_sys.rs`, compiled by td-secret's console client as
well as td-authd. It never changes the private compositor channel's
ancillary policy. Its one function-scoped x86-64 instruction carries
recvmsg(47), sendmsg(46), setsockopt(54), getsockopt(55), poll(7),
fcntl(72), and memfd_create(319); one separate scoped adoption owns newly
installed descriptors. Safe std owns listeners, connections, deadlines,
metadata, positional reads, buffer writes and every close.

The receiver enables exactly SOL_SOCKET(1)/SO_PASSCRED(16) and
SO_PASSPIDFD(76), each with a four-byte value 1, before sending its greeting.
The peer-UID query uses only SO_PEERCRED(17), with an exact twelve-byte
ucred result. The console accepts only a root peer; root intake admits
only its configured human owner. Each receive retains exactly one valid
SCM_CREDENTIALS(2), one SCM_PIDFD(4), and at most one SCM_RIGHTS(1)
descriptor. Every recognizable delivered descriptor is owned before any
policy or truncation refusal. The control area is 128 aligned bytes and
MSG_CMSG_CLOEXEC is mandatory. Each request frame must carry exactly one
credential descriptor in total; continuations must retain the same live
sender pidfd identity. The existing private channel still refuses rights.
Poll checks one borrowed sender pidfd, POLLIN(1), with timeout zero; any
event or error means the submitting process is no longer live.

The console creates one memfd with a fixed NUL-terminated diagnostic name
and exactly MFD_CLOEXEC(1)|MFD_ALLOW_SEALING(2). It writes the bounded
credential, then applies F_ADD_SEALS(1033) with exactly
F_SEAL_SEAL(1)|F_SEAL_SHRINK(2)|F_SEAL_GROW(4)|F_SEAL_WRITE(8).
F_GET_SEALS(1034) checks those four bits before transfer and before root
reads the descriptor. Additional seal bits do not weaken those required
restrictions. The receiver requires a regular file of 1..4096 bytes and
uses positional reads from offset zero while retaining the exact received
file. There is no path reopen, shared-offset mutation, memory mapping,
caller-selected fcntl command, or arbitrary descriptor forwarding.
The sender carries one borrowed descriptor in exactly 24 ancillary bytes,
SOL_SOCKET/SCM_RIGHTS, with MSG_NOSIGNAL; a short send continues only its
ordinary bytes and never retransmits the descriptor.

Confinement pins the complete shared raw source, syscall and option values,
ABI layouts, the two scoped allowances and the caller roster. Kernel
oracles cover sealed-descriptor immutability and transfer, sender identity,
refused ancillary cleanup and descriptor-count limits. New commands,
options, syscalls, descriptor consumers or allowances amend this section
and both `td-authd/DESIGN.md` and `td-secret/DESIGN.md` in the same landing.

### Local installation intake

`td-authd/src/deployment.rs` is an additional safe consumer of the unchanged
`secret_sys.rs` transport. Its root receiver and human client use the fixed
peer-UID query; every request fragment uses the existing credentials/pidfd
receive and liveness wrappers. It refuses all received SCM_RIGHTS owners,
closing them by drop. No memfd, seal, send-descriptor or arbitrary descriptor
forwarding API is used. The request contains a bounded source path and
manifest ID. Root opens and pins that requester-owned directory through safe
std and later transfers only its own directory File as the fixed installation
helper's stdin. The private compositor channel still transfers no descriptors.
Since L5 it keeps the queue's backoff row through `td-authd/src/backoff.rs`,
as the hostname intake below does, and answers a refused frame with one
byte through safe std. The complete controller source and fixed child argv
are pinned by confinement and behavioral tests. No instruction, syscall,
option or allowance is added.

### Whole-disk installation intake

`td-authd/src/disk_install.rs` is a further safe consumer: it calls only the
fixed peer-UID query, on each accepted setup connection, and receives
nothing through the credentials/pidfd or SCM_RIGHTS wrappers. It passes the
accepted socket and one end of a socketpair it creates as the fixed
installation service's stdin and stdout through safe std `Stdio`, and
forwards no other descriptor. The consent channel it speaks is a byte codec
compiled from td-install, with no descriptors. The controller source, its
fixed child argv and the codec's freedom from unsafe and I/O are pinned by
confinement tests. No instruction, syscall, option or allowance is added.

### Workspace launch intake

`td-authd/src/workspace.rs` is a further safe consumer: it calls the
fixed peer-UID query, on each accepted connection to the workspace
intake, and receives nothing through the credentials/pidfd or SCM_RIGHTS
wrappers. It passes the accepted socket as the fixed credential helper's
stdin and stdout, and one end of a socketpair it creates as its stderr,
through safe std `Stdio` from `OwnedFd`, and forwards no other descriptor; the helper execs `workspace-exec`,
which execs td-jail with those descriptors, so the connection becomes
the jail's channel without a descriptor ever being sent. Root reads the
helper's stderr through its own end. For a workspace instance it retains a
clone of the connection for the fixed `sys::channel_open` poll above,
checks every 20 ms while draining bounded stderr work nonblocking, and
kills and reaps the owned helper on disconnect, poll failure or unwinding.
Sandboxes retain their relay's existing lifetime protocol. Its grant verbs and a deletion's
clear run the grant table's writer through `grant_requests.rs`'s one
spawn path. A deletion's emptying of a sandbox's home runs as the
account, through the same credential helper, as `workspace-empty`: safe
std opens each directory by an `O_PATH | O_NOFOLLOW | O_DIRECTORY`
handle, restores its owner's mode through that handle's procfs path,
reads it through a second open of that path, and removes entries
without following links. Root reads a sandbox's home only by its
top-level listing and one fixed name in it, the deletion mark
`.td-deleted`, through an `O_NOFOLLOW | O_DIRECTORY` descriptor of the
home's, and makes or removes that mark through the same descriptor's
procfs path, created exclusively with `O_NOFOLLOW`. A workspace slot's
instance (td-authd/DESIGN.md, "Workspace instances") passes the same two
descriptors the same way and no other; its views are published through
`grant_views.rs`'s one publication path below. A deletion first ends the
account's processes through plain files of its `td-workload-UID`
delegation: safe std opens the delegation by an `O_NOFOLLOW |
O_DIRECTORY` descriptor, writes `1` to its `cgroup.kill` and reads its
`cgroup.events` into a fixed 4 KiB buffer, each opened with `O_NOFOLLOW`
through that descriptor's procfs path, and sleeps between reads to a
deadline; it signals no process itself. Root reads a workspace's scratch
tree's four directories only by their top-level listings, each through
an `O_NOFOLLOW | O_DIRECTORY` descriptor that must be the account's. The
controller source, its fixed helper, jail and emptier argv, its peer
rule, its one kill write and its one call of each prior check are pinned
by confinement tests. No instruction, syscall, option or allowance is
added.

### Elevation: `deploy-rollback`

`td-authd/src/rollback.rs` and `td-authd/src/elevation.rs` are safe std
consumers on the private channel's request `1d`; neither touches the raw
modules or receives a descriptor. `elevation.rs` opens `/etc` and the
principal table read-only through std with fixed `O_NOFOLLOW`,
`O_NONBLOCK` and `O_DIRECTORY` flags, and creates, writes and spawns
nothing. `rollback.rs` holds `/run/td-volume/td` open as a directory
through the shared `login_tier.rs` reader, reads two selector links
through it with safe std, and joins the confinement-pinned fixed child
argv roster with one spawn: `/bin/td-boot on-volume rollback
/run/td-update CURRENT PREVIOUS`, an empty environment, cwd `/`, null
stdin and stdout and inherited stderr, the operands the two IDs root
read and the person approved. Confinement tests pin both sources, the
argv, the second selector read and the absence of any other process,
descriptor or write API. No instruction, syscall, option or allowance is
added.

### Elevation: `set-hostname`

`td-authd/src/set_hostname.rs` is a further safe consumer of the
unchanged `secret_sys.rs` transport, on the intake
`/run/td-authd/1000/hostname` and the private channel's requests `1e`
and `1f`. Its root receiver binds through `deployment.rs`'s
`bind_intake`; it and its human client use the fixed peer-UID query, and
every request fragment uses the existing credentials/pidfd receive and
liveness wrappers. It refuses all received SCM_RIGHTS owners, closing
them by drop, and sends none; its replies are single bytes written
through safe std. `td-authd/src/backoff.rs` opens its directory and file
read-only through std with fixed `O_NOFOLLOW`, `O_NONBLOCK` and
`O_DIRECTORY` flags. When the directory is missing it creates it with
std's `DirBuilder`, mode 0700, beneath a parent it has checked by path,
then sets mode 0700 again with std's path-based `set_permissions`.
Otherwise both write files only through `td-firstboot/src/saved.rs`,
compiled by `#[path]`: safe std's removal of a leftover temporary,
create-new temporary, permissions, sync and rename, with no owner
change. The time-setting extension additionally starts only the fixed `/bin/td-time`
helper through the existing bounded Inspection launcher after matching consent;
its typed operands are the shared time codec's action and canonical value.
The shared settings intake itself never calls `sethostname` or writes
`/proc/sys/kernel`. Confinement tests pin the three sources, the socket,
greeting and write paths, the directory creation and its permissions
call, the backoff's write before admission, the order of consume, clear
and write, and the absence of any other process, descriptor or write
API. No instruction, syscall, option or allowance is added.

### Revocation

`td-authd/src/revocation.rs` (`td-authd/DESIGN.md` amendment 7) is a
safe std consumer that touches neither raw module and receives or sends
no descriptor. It reads the cutover record and the boot ID through std
with fixed `O_NOFOLLOW` and `O_NONBLOCK` flags, and `/proc/uptime` and
a leader's `/proc/PID/stat` through std. It writes the record only
through `td-firstboot/src/cutover.rs`, compiled by `#[path]`: std's
lock-file open, `fchown`, permissions and `File::lock`, removal of a
leftover temporary, create-new temporary, sync and rename, and the
record's removal under the same lock. The reboot guard's directory is
walked and held by the shared login-state predicate's `Directory`; the
guard is a std create-new file with `O_NOFOLLOW` through that held
directory, `fchown`, permissions and syncs of it and its directory, and
std's removal. The line's hand-back is std's `symlink_metadata`,
`lchown` and path-based `set_permissions`. Its fixed children,
`/bin/td-firstboot console-login-state`, `/bin/td-svc reboot` and each
control exchange's `/bin/td-svc status|restart greeter`, start
through `inspection.rs`'s bounded launch with an empty environment, cwd
`/` and a socketpair end as stdout, where the existing helpers have it
as stdin; that choice, a failed exit's output reported to its caller,
and a teardown reap bounded in time are the launch's only changes.
Confinement tests pin the source, the shared file, every argv, path and
deadline, and the counts of each write and process API. No instruction,
syscall, option or allowance is added.

### File-grant mount boundary

`td-authd/src/mount_sys.rs` is separate from the channel module shared with
the compositor. It has one function-scoped syscall instruction and one
function-scoped adoption of a freshly returned mount descriptor. On Linux
x86-64, unshare(272) accepts only CLONE_NEWUSER (0x10000000), in the
dedicated root-started namespace helper. open_tree(428) clones one borrowed
directory descriptor with an empty path and exactly OPEN_TREE_CLONE(1),
OPEN_TREE_CLOEXEC(0x80000), and AT_EMPTY_PATH(0x1000). It is nonrecursive.
mount_setattr(442) accepts that detached mount and one borrowed namespace
descriptor. Its fixed 32-byte mount_attr sets MOUNT_ATTR_IDMAP(0x100000),
RDONLY(1), NOSUID(2), NODEV(4), and NOEXEC(8), with zero attr_clr and
propagation; flags are exactly AT_EMPTY_PATH. move_mount(429) publishes
through borrowed source and destination descriptors, two empty paths, and
exactly MOVE_MOUNT_F_EMPTY_PATH(4)|MOVE_MOUNT_T_EMPTY_PATH(0x40).

The writable profile admits exactly MOUNT_ATTR_IDMAP|NOSUID|NODEV|NOEXEC
(0x10000e), with the same zero clear and propagation fields. It does not
clear an inherited read-only attribute; a resulting read-only view fails
the required writable-view check. Two executable profiles are the same
words without NOEXEC: MOUNT_ATTR_IDMAP|RDONLY|NOSUID|NODEV (0x100007) and
MOUNT_ATTR_IDMAP|NOSUID|NODEV (0x100006), with the same zero clear and
propagation fields, so they add no execution a source's own mount
forbids. The one public wrapper takes a four-valued access
(`ViewAccess::ReadOnly`, `Writable`, `ReadOnlyExecutable` or
`WritableExecutable`) that selects one of these four fixed words; no
caller supplies a flags word, and no profile clears an attribute. The
grant-view consumer selects an executable word only for a sandbox's or
workspace's ledger account, by the account's kind (`executable_views`),
never by a table row, a request or a caller; an application account's
views stay noexec, and no row is an exec grant. A source whose own
mount is noexec gets no executable view at all, since the view would
inherit noexec. The shared namespace helper may map human UID/GID 1000
to portal UID/GID 991 for the portal's read-only Downloads view, or to
an application account in the ledger's application range, or a
sandbox's or workspace's account in its sandbox and workspace range, for
that account's grant views, which root publishes at its launch from the
root-only workload grant table, or for a workspace's account from the
plans of its running instances, which root admitted by the same path
validator (td-authd/DESIGN.md, "Workload grant table", "Workspace launch
intake", "Workspace instances"). It may also map the Firefox UID/GID
to portal UID/GID 991 for the portal's writable handoff view of
Firefox's private `Opened` directory, the one use of the writable
profile with a portal destination. Mapping, publication and release are
root-only. The same instruction and
adoption sites serve all four mount profiles.

The wrappers accept neither paths nor flags. Safe std owns all descriptors
and closes the detached mount on failure. No descriptor from this boundary
is received over D-Bus or the attention channel. The portal consumer
selects the fixed human Downloads source and read-only portal destination,
only while Firefox holds the Downloads grant; the grant-view consumer
selects a source only from a root-only table row or a running workspace
instance's plan entry held in root's memory, validated by the one shared
path validator (for a workspace's account, or td-agent's own trees in
their exact shapes, `validate_view`), opened below the human home without following
links and on the home's own mount, and a destination only below
`/var/lib/td/grant-views/UID`, a root-owned tree outside every
workload-writable home; the handoff consumer selects only Firefox's
`Opened` directory and the fixed portal destination. No consumer provides
a general mount operation or accepts a path from an application.

## 17. `td-mail` — retired

td-mail, td's JMAP mail client (APPLICATIONS.md §W.8), carried
`src/term_sys.rs`, the terminal half of td-sh's surface (§8): one
`syscall4` body under one function-level allowance, `ioctl(2)` with three
value-pinned requests (`TCGETS`, `TCSETS`, `TIOCGWINSZ`) and `poll(2)` on
one descriptor, minus td-sh's `umask(2)` and its `rt_sigaction(2)`, the
terminal's size asked for on each input tick rather than signalled. It now
draws in a td-ui window (APPLICATIONS.md §W.8, td-ui's `window`): the
terminal file is deleted, the crate root `#![forbid(unsafe_code)]`s, and
its raw Linux boundary is td-ui's transport (§19), which it reaches as a
sibling path dependency. The number is kept so the roster's entries stay
stable; the surface it recorded lives on only in td-sh's own entry.

## 18. `td-news` — retired

td-news, td's feed reader, carried `src/term_sys.rs` byte for byte as
td-mail does, under the same crate-root deny and the same single
function-level allowance, because the gate held every root crate to a
one-package lock when td-news was imported. It now draws in a td-ui
window (APPLICATIONS.md §W.8, td-ui's `window`): the terminal file is
deleted, the crate root `#![forbid(unsafe_code)]`s, and its raw Linux
boundary is td-ui's transport (§19), which it reaches as a sibling path
dependency. The number is kept so the roster's entries stay stable; the
surface it recorded went with td-mail's (§17) and lives on only in
td-sh's own entry.

## 19. `td-ui` — the shared Wayland client transport

td-ui's `sys.rs` carries exactly FOUR x86-64 Linux syscalls through one
function-scoped instruction: `recvmsg` (47), `sendmsg` (46), `fcntl` (72)
pinned to `F_DUPFD_CLOEXEC` (1030) for the transport and to `F_GETFL` (3)
and `F_SETFL` (4) for the clipboard destination owner, and `poll` (7) for
the connection's wait once a consumer holds its waker. A second
function-scoped allowance adopts newly installed nonnegative descriptors
into `OwnedFd`. Safe `std` owns
connection setup, byte-only sends, timeouts, pool file creation and
unlinking, positional pixel writes and
keymap reads, and every close. No raw pointer or unowned received
descriptor escapes the private module; the crate root denies `unsafe`,
and the two allowances are the module's only ones. Other architectures
are refused at compile time rather than inheriting its ABI. The rest of
the toolkit — the client over the transport, the raster, the chrome
bands, the keymap compiler, the repeat policy, the pointer and
data-device decoders, the widget window, the terminal model, renderer,
keyboard encoder and terminfo compiler, and the mounted font, wire and
report-text sources — has no raw boundary.

This surface is the editor's transport subset, moved here so that every
td-owned graphical program shares one client, with one change: the
ancillary length is written as the 8-byte `size_t` it is; and, moved
after it, the editor's clipboard destination owner, so that every such
program's clipboard writes through one owner; §14 records what the
editor kept. Reusing this module does not transfer its authorization to
a new consumer: a program that depends on td-ui inherits the transport
through `wayland::Connection`, alone or beneath `client::Client`, and
the destination owner through `clipboard::Outgoing`, and nothing else,
and one that needs a raw surface of its own gets its own roster entry.
The PTY, which came here from td-compositor (§6) when td-term became its
own program over the toolkit, is td-pty's (§29).

The inherited-stream `fcntl` caller is pinned to `F_DUPFD_CLOEXEC`,
minimum descriptor 3. It duplicates the borrowed `WAYLAND_SOCKET`
descriptor; it never adopts or closes that original. The kernel's
successful returned descriptor is adopted once and converted to
`UnixStream`, then checked with safe `peer_addr`. Duplication works for
sockets, where reopening procfs does not. The original remains open until
its existing owner or process exit closes it. This mode requires exclusive
use of the inherited stream; socket timeouts are shared with the original.
Failed duplication adopts nothing.

The status `fcntl` callers are the clipboard destination owner's,
`status` pinned to `F_GETFL` (3) and `set_status` to `F_SETFL` (4), with
the caller's flags word. The private `Destination` in `clipboard.rs`
converts the supplied `OwnedFd` into a safe `File`, refuses anything but
a pipe/socket and writable access mode, captures the original status
word, adds only `O_NONBLOCK` (0o4000), and reads the exact status back
before writing; a readback that differs restores the word on the way
out. Safe `File` writes are bounded by `Outgoing`'s chunk, work and
deadline limits. No descriptor number or caller-selected command escapes
the raw module, and the flags word a caller passes is the one it read
back with `O_NONBLOCK` set, or the original. Only `Outgoing` constructs
and uses the owner. The owner exists before the flag is set, so every
exit after it restores the word: explicit completion and cancel restore
the original with readback and report restoration failures; a refused
readback in the constructor and drop make the same best-effort cleanup.
The owned `File` remains live until restoration has been attempted, then
std closes it: no adoption site or close syscall. Flags are shared with
the sender's open-file description; the caller must supply an
exclusively used write endpoint, not one concurrently used or
reconfigured by another writer. `Incoming`, the reader, owns no received
right: it makes its own socket pair nonblocking with safe `std` and hands
the client the producer end to send.

The receive callers are the connection's reader, `Connection::read_more`,
and `peer::drain`, which reads the far end of a socket pair a consumer's
tests own and hands the rights it adopts to the test as `File`s; it is
public because those tests are another crate, and it is held to the
connection's own byte and right budgets. `recvmsg` always requests
`MSG_CMSG_CLOEXEC` (0x40000000), with one borrowed byte slice and 128
aligned ancillary bytes. The bounded walk adopts every recognizable
nonnegative `SOL_SOCKET` (1) / `SCM_RIGHTS` (1) descriptor before checking
truncation or policy, continuing past unknown records and invalid descriptor
entries while record boundaries remain trustworthy. A broken boundary stops
the walk; Linux supplies conforming framing and closes rights that do not
fit. Truncation, unknown control kinds, invalid entries and broken framing
are refused after ownership has been established, so drops close all
delivered descriptors. Valid rights move into the connection's FIFO, bounded
to eight pending descriptors independently of its byte queue. Queue
overflow, parse failure, disconnect and connection teardown drop all
remaining owners. The FIFO is never lent out: the client pops one right at
a time in arrival order, and its only other writer is the test-support
`peer::push_descriptor`, held to the same bound. The client's two consumers,
the keymap reader and the data source's send, are recorded below; a
consumer of the toolkit with objects of its own pops their rights through
the client's accessor under its own contract (§14 records that the editor
has none).

The poll caller is `Connection::read_more`, and only once a consumer has
asked for the connection's `Waker`. `readable` builds a two-entry `pollfd`
array on its own frame — the connection's stream and the waker's own end
of a private nonblocking datagram pair, each borrowed, each `POLLIN` (1)
only — and passes its length and a timeout of at most 65535 milliseconds
taken from the connection's bounded wait, never a negative (infinite)
one. It returns which entries reported any event; a hangup or error is
readiness, so the read that follows reports it. Interruption is readiness
of neither. No descriptor is adopted, closed or chosen by the caller: the
two are the connection's own, and the waker's end is drained with at
most 64 safe nonblocking receives. The pollfd layout is asserted at
eight bytes.

The only send caller is the connection's descriptor-send path. `sendmsg`
carries exactly one borrowed `File` in a 24-byte ancillary extent,
`cmsg_len=20`, and fixed `SOL_SOCKET`/`SCM_RIGHTS`. The caller supplies only
the client's unlinked 0600 regular SHM backing files, or a fresh private
endpoint a consumer's clipboard hands it. `MSG_NOSIGNAL` (0x4000) makes peer
loss an error. A successful short write transfers the descriptor once; only
the remaining ordinary bytes are retried. Interrupted calls transfer
nothing. The complete message has one five-second write deadline, including
retries, capped by the startup deadline while the consumer holds one.

The client is the toolkit's one consumer of a received right, through two
pops. `client::read_keymap` pops exactly one per `wl_keyboard.keymap`,
including unsupported formats and events queued on a retired keyboard, whose
descriptor is dropped without reading it. An active text-v1 map converts the
owner to `File` with safe `From`, requires a regular file covering the
advertised 1..=1 MiB extent, and reads exactly that extent with
`FileExt::read_exact_at` at offset zero, so the compositor's shared offset
never moves. The payload must be UTF-8 with one trailing NUL, and the
complete bounded compiler must accept it before any press translates. No
mapping or procfs reopen is used; a concurrent truncation returns an I/O
error, not SIGBUS. Reads of an admitted regular file are synchronous; no
hard latency claim is made for a stalled filesystem. A refused map leaves
the keyboard without one until a later map succeeds. The other pop is a
source's send, `wl_data_source.send` or, for a consumer that asked for the
primary selection, `zwp_primary_selection_source_v1.send`, at one site for
both: after the complete schema is checked, exactly one right is popped
per send; for the live source and a supported text MIME it
is handed to the consumer as an owned descriptor inside the typed outcome,
otherwise it is dropped, closing the descriptor, and the consumer's use of a
handed-on right is its own contract: the widget window and the editor's
window (§14) each hand it to `clipboard::Outgoing`. A missing descriptor
waits in the loop for at most the write deadline, without assuming
ancillary boundaries coincide with wire-message boundaries.

Confinement tests pin the complete raw source fingerprint, the syscall and
flag values, the two function-only allowances, the single instruction and
adoption sites, that no other td-ui module names the raw module and that
only `wayland.rs` calls its four transport wrappers (the poll with two
readable-only entries) and only
`clipboard.rs` its two status wrappers, through the destination owner
alone, whose whole implementation is fingerprinted and whose five status
calls are pinned each at its exact site and in its exact form, that
the crate root denies `unsafe`, that the keymap reader and the send
are the only pops beyond the FIFO's own accessor, the reader with its
format, size and regular-file checks, and that the module names no
terminal request, session call or signal mask. Kernel tests exercise
transfer, close-on-exec duplication, refusal cleanup and truncated
rights, poll readiness per entry with timeout and hangup, and the
destination owner over real pipes and sockets: nonblocking mode and its
restoration through a shared alias on completion, cancel and drop, the
refusals, the deadline and the byte budget; a byte-level synthetic
control test checks cleanup beyond unrecognized records and invalid
entries.

No mmap, ioctl, session call, signal mask, GPU access, poll beyond the
connection's two-entry wait, close syscall, credential call, raw
environment-fd adoption or received-fd consumer beyond the keymap reader
and the send hand-off is authorized here. A fifth syscall, fourth fcntl
command, another caller, or additional allowance amends this section
and `td-ui/DESIGN.md` in the same landing; a consumer that takes a right
from the FIFO records that consumer in its own section.

## 20. `td-taskmgr` — descriptor-bound process signals

`signal_sys.rs` carries exactly one x86-64 Linux syscall instruction:
`pidfd_send_signal` (424). Its private wrapper accepts a borrowed live
`File` retained from a procfs process-directory open and a closed `Signal`
enum. Signal numbers 1 through 31 are resolved only in this platform
adapter; a distinct fixed self-probe uses signal zero. The `siginfo`
argument is null and flags are zero, giving process-directed ordinary
signal semantics without queued payloads. Neither a PID nor an arbitrary
number, flag, pointer or descriptor integer is an accepted caller input.
The kernel checks descriptor kind, lifetime and caller permission.

The paired desktop also accepts physical Super+Shift+Q on the focused
public client. For a native application td-authd executes the fixed
td-taskmgr peer-stop operation through td-login as the human. This second
call to the existing signal adapter accepts only SIGKILL. The helper
opens the named process directory, compares its inode to the one pinned
by the requester, checks caller and target UIDs match and are non-root,
and rejects itself and namespace init before sending on that descriptor.
The kernel enforces the human account's signal permission at delivery.

For a selected sandbox process or its observed subtree, the paired
authority retains the procfs identities and binds one trusted approval
to that exact set. td-login starts the fixed td-taskmgr delivery helper
in the host PID namespace with the target workload's credentials.
The third signal call accepts only a named signal. Each helper inherits
one retained process directory as standard input. It checks the workload
UID and nested namespace protection and delivers on that same descriptor. Kernel permission checks apply after the credential drop.
Crash, cancellation and a stale identity never retry a signal.

`action_linux` is the sole production caller. Its startup probe retains
its own procfs directory, validates stat/status against the caller PID and
requires one NStgid value, proving the procfs PID view is the caller's
own under the kernel's procfs contract. Missing or inconsistent fields
refuse controls while monitoring remains available. It probes that same
descriptor with signal zero; no user-selected target is probed as an
implicit action. Selected-only preparation opens its numeric directory
once. Subtree preparation scans numeric directories, then reopens each
listed member and verifies its identity and parent against the scan before
retaining it. Both read bounded confirmation details through the retained
directory. Descriptor-relative
reads use `/proc/self/fd/FD/NAME`, with NAME chosen from fixed components;
std owns all opens, reads and closes. A prepared member is never reopened
by PID at delivery, and no numeric kill fallback exists. A stale procfs
descriptor cannot retarget PID reuse. A start-time key alone is not authority:
the confirmation authorizes the presently pinned instance.

The independent action worker retains every member descriptor from
preparation through confirmation and delivery. One request is outstanding,
with a bounded typed handoff to the UI; fresh scan and confirmation limits
are specified in `td-taskmgr/DESIGN.md`. Cancel, geometry change, physical
focus loss and close retire pending consent and any remaining confirmed
delivery; cancellation is checked between reads and sends. Already sent signals are
not undone, and closing never joins a stalled filesystem operation. The
manager and any observed namespace-init member (an NStgid value of 1) are
protected; a subtree containing either is refused as a whole. Every send
reports its own result under existing credentials, without retry,
elevation, process-group delivery, namespace changes or descriptor adoption.

The crate root denies unsafe code. One function-scoped allowance contains
the one instruction; there is no pointer dereference, mapping, FFI, signal
handler or raw ownership conversion. Unsupported architectures fail at
compile time rather than inheriting x86 register or signal-number choices.
Confinement tests pin the complete raw source, fixed syscall/argument
mapping, allowance and instruction counts, closed module inventory and
production callers. Kernel tests use only child processes the fixture owns.
Any additional syscall, raw caller, signal value, flags, queued information,
allowance or authority channel amends this section and the component design.

## 21. `td-install` — publishing through a loop over the claim

`loop_sys.rs` carries exactly one x86-64 Linux syscall instruction, in a
private `syscall3` under the crate's one function-scoped allowance: `ioctl`
(16), with exactly two value-pinned requests. `LOOP_CTL_GET_FREE` (0x4c82)
on `/dev/loop-control` returns the index of an unbound loop device, adding
one if none is free. `LOOP_CONFIGURE` (0x4c0a) on that device binds a
backing file at an offset and size limit in one call. The two wrappers
borrow live `File`s and take typed values: `configure` accepts the loop
device, the backing file, an offset, a length and a block size, never
bytes, a raw descriptor, a request or a flags word. `loop_device.rs` is
their only caller.

The installer needs them because publication must reach a volume it has
just written while it still holds the whole-disk claim (`td-install/DESIGN.md`
"Publishing through a loop over the claim"). That claim is an `O_EXCL`
block-device open, which refuses a mount of any partition of the disk, and
the kernel's partition table may still describe the disk as it was. A loop
over the volume's byte range, backed by the claim's own open file, is a
device a mount can take without releasing the claim or naming the disk by
path. The loop holds its own reference to that file, so the claim lasts until
the loop clears.

`LOOP_CONFIGURE` rather than `LOOP_SET_FD`, which td-init's read-only
`losetup` uses: an offset needs `struct loop_info64` either way, and
`LOOP_SET_FD` followed by `LOOP_SET_STATUS64` would expose the whole disk
at offset zero, writable, between the two calls. So this surface lays out a
304-byte `struct loop_config`, the risk td-init declined. `loop_sys.rs`
alone knows the layout. It writes five fields — the backing descriptor
taken from the borrowed file, the block size, `lo_offset`, `lo_sizelimit`
and `lo_flags` fixed to `LO_FLAGS_AUTOCLEAR` — and leaves every other byte
zero, so the loop is neither read-only nor partition-scanned nor direct-I/O.
A unit test compares the bytes with the layout `linux/loop.h` gives, written
out independently; that test, not the read-back below, is the evidence for
the layout, since a misplaced block size can be masked by the kernel
defaulting to the backing device's.

After binding, `loop_device.rs` reads the kernel's own account back by the
device number of the opened node: major 7, then `loop/offset`,
`loop/sizelimit`, `loop/autoclear`, `loop/partscan`, `loop/dio`, `ro`,
`size` and `queue/logical_block_size` under `/sys/dev/block/7:MINOR`, and
the file `loop/backing_file` names, which must be the backing file by
device number (or inode, for a regular file). It refuses any mismatch. The
node is opened read-write for `LOOP_CONFIGURE`, since a loop configured
through a read-only open is read-only, then held through a read-only
descriptor of the same device number opened before the writer closes: the
pinned kernel lacks `CONFIG_BLK_DEV_WRITE_MOUNTED`, so a mount of a device
another descriptor holds open for writing fails with EBUSY, which the first
QEMU run measured. After publication the formatter closes that descriptor
and requires `/sys/dev/block/7:MINOR/loop` gone within a second before it
syncs and reports, so no loop outlives a reported success.

`LOOP_CLR_FD` is deliberately absent: the loop clears itself when its last
opener closes. `LOOP_CTL_REMOVE`, `LOOP_SET_STATUS64`, `LOOP_CHANGE_FD`
and every other request are absent. A free index is a hint rather than a
reservation: another process binding or mounting it first makes the
read-write open or `LOOP_CONFIGURE` fail with EBUSY, and binding is tried
at most four times, each with a fresh index.

The crate root denies unsafe code and the library root forbids it. The
binary also links td-protector, td-luks, td-tpm and td-json for the
device-bound service's TPM probe and formatting; each forbids unsafe
code and adds no syscall, the TPM being td-tpm's safe file I/O on
`/dev/tpmrm0` and the recovery key and protector secret td-protector's
read of `/dev/random`.
Device-bound formatting hands key material to td-luks through
td-protector's runner, whose std pipes and child processes add no
syscall surface either. The
`asm!` block leaves out `options(nomem)` because the kernel reads the
configuration through the pointer. Confinement tests in `main.rs`, over
every file the binary compiles, pin: the keyword only in the one block and
the lint only in the crate deny and the one allowance; the allowance on the
private entry point; that entry point whole, from its attributes to its
last token, registers included; the syscall number, both request values,
the configuration length, every field offset and the flag, each declared
once and named only where counted; both wrappers whole, so the
configuration is built once from the wrapper's own arguments and nothing
alters it before the call; each wrapper
named, as a whole identifier, only at its definition, its one call in
`loop_device.rs` and its test; and `loop_device.rs` as the only module
naming the layer, through one plain import. Kernel tests issue both
requests on a regular file and require ENOTTY. Binding a real loop needs
privilege. The booted installation fixture validates this path and requires
the loop to clear after publication, including a reinstall after interruption.
It uses optical and read-only raw media with 512-byte and 4Kn virtio targets
on td-vmm, and optical and USB media with 512-byte and 4Kn NVMe targets
and 512-byte AHCI targets on QEMU. The full-system diagnostic, whose guest
already holds a read-only root loop, runs the same fixture route.

Residuals. The claim's: a non-exclusive raw writer, or a privileged process
opening or detaching the loop device while it is bound, is not excluded.
A process that rebinds the same minor while the release is polled makes
it report the loop still bound, failing closed. A kernel booted with
`loop.max_part` forces partition scanning, which the read-back refuses;
td sets no such parameter. If
the kernel ever took the configuration without autoclear, a refusal would
leave the loop bound, holding the claim's file, until a privileged process
detached it; the read-back reports that case rather than hiding it. Any
further syscall, request, configured field or flag, caller, or allowance
amends this section and `td-install/DESIGN.md`.

## 22. `td-mta` — termination signals and the PostgreSQL client

The library denies `unsafe_code`. Its single function-scoped exception,
`readiness_sys::ppoll`, invokes Linux `ppoll` (271 on x86-64, 73 on
aarch64). Each eight-byte C-layout pollfd holds a transparent
`BorrowedFd` and two 16-bit event fields. HTTPS and direct SMTP each admit
at most 113 entries: one private Unix wake receiver, up to 16 listeners
and up to 96 connected sockets, 64 ordinary HTTPS connections and 32 event
streams; SMTP uses at most 64 of them. SMTP borrows TCP sockets. HTTPS also
admits Unix sockets. The ACME HTTP-01 responder borrows a private stop
receiver, at most one TCP listener and up to eight connected TCP sockets.
Only connected sockets can request writable
readiness. The single-socket transport wait passes one connected TCP
socket and no wake receiver; a PostgreSQL connection does not use
`ppoll`.
All descriptors remain borrowed through the call. The syscall receives
the length of the initialized slice and a mutable two-i64 timespec. Its
signal mask is null and the mask size argument is eight. The kernel
sets revents and may update the timeout before returning. The caller
recomputes the remaining monotonic deadline after EINTR, treats a
hangup or error as readiness and rejects POLLNVAL. Confinement checks
pin the boundary, its callers and the private wake sources.

The binary denies unsafe code, with one
function-scoped allowance in `signal_sys.rs` and two in `listener_sys.rs`.
The signal module's private four-argument entry has one instruction per
supported architecture: x86-64 `syscall`
and aarch64 `svc 0`, selected at compile time. Other platforms refuse to
compile. The signal module has no FFI, pointer dereference, descriptor
adoption or handler. Its only two safe callers supply fixed operations:

- `block`: `rt_sigprocmask` (x86-64 14, aarch64 135), SIG_BLOCK (0), a
  pointer to the eight-byte mask containing SIGINT (2) and SIGTERM (15),
  null old-mask output, and kernel sigset size 8.
- `requested`: `rt_sigtimedwait` (128, 137), that same mask, null siginfo
  output, a live sixteen-byte `[i64; 2]` zero timeout, and sigset size 8.
  It consumes at most one request, maps EAGAIN/EINTR to no request, and
  refuses other unexpected returns. Neither call retains its input pointers.

Serve calls block after cold configuration/storage setup, immediately
before control binding and any worker creation; workers inherit the mask. The one-command binary exits after serve, so the
mask remains blocked through teardown and is not restored. Main checks
pending requests after control binding; the control
worker polls on each turn, even during listener resource-pressure backoff,
and sets the existing orderly stop flag. Its local two-second exchange can
delay signal observation. Cold startup retains inherited signal behavior. Blocking native storage
I/O during serving retains its existing interruption limits. The blocked
signals request stop even with inherited SIG_IGN; no disposition is
rewritten. Only process-directed SIGINT/SIGTERM are this control interface.
A thread-directed request can remain pending on a different thread; it is
not a supported stop mechanism. SIGKILL remains abrupt. Source confinement pins the complete raw
module, allowance/instruction counts, import and caller inventory. Real
child-process tests exercise both signals and cleanup; T3 records their
separate signal sender. Both architectures require execution qualification.

The separate Rust deployment controller imports this signal module for
its root supervisor. It blocks both signals after acquiring the activation
lock and before spawning workers. Its command loop latches a stop request
and enters the existing cutover recovery path. Child commands reset both
signals through GNU env so PostgreSQL utilities retain normal shutdown
behavior.

Service-credential clock transfer in the deployment controller uses one
function-scoped allowance in `isolation_path_sys.rs`. Its sole FFI entry
is Linux libc `openat` with a borrowed directory descriptor, one checked
1–255 byte component in a NUL-terminated 256-byte stack buffer, and
`O_PATH | O_NOFOLLOW | O_CLOEXEC`. Ancestor opens also set `O_DIRECTORY`.
The leaf name is fixed to `queue-clock`. The caller supplies no flags or
creation mode. A successful return transfers one new descriptor to a Rust
`File`. The kernel retains no pointer. This allows a search-only parent
and pins the leaf inode before any data read, including with static musl,
where `OpenOptions::custom_flags` masks `O_PATH` as an access-mode bit.
The confinement test pins the entire module and its callers.

The native ACME command uses the same fixed signal operations: it blocks
before binding HTTP-01 and creating its sole responder worker, then polls
between bounded issuance turns and during scheduled waits. A network turn
may delay shutdown by its 100-second cap plus bounded database operations.
The mail coordinator also polls before starting another certificate-reload
cycle. No additional syscall, mask, pointer shape or unsafe block is added.

The supervised replica-copy command uses those same operations before its first
bounded copy round, polling between rounds and every 100 ms during idle/backoff
waits. A round may delay orderly stop by its 60-second work deadline; blocked
host filesystem or output I/O retains its existing limits. It retires database
sessions before status publication or waits. Its caller is included in the
source confinement roster; no syscall, mask or pointer shape changes.

The binary's `listener_sys.rs` binds IPv6 sockets with an explicit
IPv6-only policy before exposing a listener. IPv4 still uses safe std's
binding path. Its private five-argument instruction admits exactly:

- `socket` (x86-64 41, aarch64 198): AF_INET6 (10), SOCK_STREAM (1) plus
  SOCK_CLOEXEC (0x80000), protocol 0.
- `setsockopt` (54, 208): the newly owned socket, SOL_SOCKET/SO_REUSEADDR
  (1/2) or IPPROTO_IPV6/IPV6_V6ONLY (41/26), a live four-byte signed 1,
  and option length 4. Both options precede bind.
- `bind` (49, 200): that socket and a live 28-byte repr(C) sockaddr_in6,
  family 10, network-order port, sixteen address octets, zero flow and
  scope. Scoped, mapped and nonzero-flow bind values are refused.
- `listen` (50, 201): that socket and backlog 128.

A second function-scoped allowance adopts exactly the successful socket
result into OwnedFd, once. All subsequent errors close it through std;
success transfers ownership into TcpListener. No arbitrary descriptor,
option, syscall number or pointer enters the safe public binding function.
No pointer is dereferenced by owned code or retained by the kernel. The
instruction uses x86-64 syscall or aarch64 svc 0; layout size and the
complete module/caller inventory are pinned by confinement tests. The safe
SMTP and HTTPS adapters additionally read back IPV6_V6ONLY and refuse a
caller-bound dual-stack socket. Ambient sysctl defaults grant no exception.
Native tests bind both wildcard families on the same port, exchange bytes
on each, refuse IPv4 through the IPv6 listener and rebind after use. Both
architectures still need their own execution qualification.

Filesystem operations use safe std APIs under STORAGE.md's stable-path
contract. The separate test executables retain T1 and T3 below.

The PostgreSQL client is the local `td-postgres`, which forbids
`unsafe`; td-mta's adapters over it add no unsafe, FFI, scoped allowance
or syscall. They retain the bounded I/O and authentication boundary in
td-mta/POSTGRES.md.

## 23. `td-open` — one descriptor to the portal

td-open, the `$BROWSER`/`$OPENER` helper the mail and news packages ship
(APPLICATIONS.md §W.6), compiles §12's `td-secret/src/sys.rs` by `#[path]`
to hand one local file to `OpenURI.OpenFile`. It adds no syscall, ancillary
kind or allowance: the module's two scoped allowances are its own, the crate
root `deny`s `unsafe_code`, and td-open's production source calls exactly
one function of it, `send_with_fd`, once. The descriptor is a `File` td-open
itself opened read-only from the path or `file://` URL it was given, after
checking that it is a regular file, and it is borrowed for the one
`sendmsg`; the frame it starts is OpenFile's, declaring one descriptor, on a
connection that negotiated descriptor passing with the bus. td-open receives
no descriptor, so it makes no receive, adoption or disposal call; the module's
receive path is reachable only from its own tests. A confinement test in
`td-open/src/main.rs` pins the mount, the `deny`, the one send call site,
and the absence of every other module call, of `unsafe` blocks or functions,
of a scoped allow and of `from_raw_fd`. Receiving a descriptor, a second send
site or any other use of the module is an amendment here.

## 24. `td-luks` — device-mapper activation and reencryption

The library keeps `forbid(unsafe_code)`. Only the x86-64 Linux program
uses `deny` with one function-scoped allowance in `bin/dm_sys.rs`:
`syscall3` emits one syscall instruction. Its sole caller borrows the
opened `/dev/mapper/control` File and a live, eight-byte-aligned owned
64 KiB packet. Open uses O_NOFOLLOW and checks a character device with
major/minor 10:236. There is no descriptor adoption, mapping, FFI,
pre-exec hook or owned pointer dereference.

The only syscall is ioctl(16). Its private request enum selects exactly
DM_VERSION(0xc138fd00), DM_DEV_CREATE(0xc138fd03),
DM_DEV_REMOVE(0xc138fd04), DM_DEV_SUSPEND(0xc138fd06),
DM_DEV_STATUS(0xc138fd07), DM_TABLE_LOAD(0xc138fd09),
DM_TABLE_CLEAR(0xc138fd0a), DM_TABLE_DEPS(0xc138fd0b), or
DM_TABLE_STATUS(0xc138fd0c). No caller supplies a raw request, descriptor
or address. The assembly accounts for rcx/r11 and memory effects. Calls
are not blindly retried on EINTR: a secure request can have cleared its
input, and a mutating request can have changed kernel state.

Packets carry ABI major 4 and need minor 20 or newer, when secure-data
was added. All requests set DM_SECURE_DATA_FLAG (0x8000), including
key-bearing table queries. User buffers are zeroed on drop; key hex is
written directly into that buffer, never a String. A fixed 312-byte
header includes seven padding bytes; successful fixed-header replies
may report only 305 bytes. Every output is bounded by the allocation,
variable payload offsets and lengths are checked, and BUFFER_FULL is a
refusal. Dependency lists admit at most 256 devices. Table queries must
return one to three crypt or linear targets. Input target `next` offsets
are relative to each target; kernel reply offsets are relative to the
payload base. Only the final reply may point into up to seven alignment
padding bytes beyond data_size; the parser never reads those bytes.
Encoded extents are contiguous from zero, positive and aligned to eight
512-byte units, with checked offset and IV ends. Table comparisons check
every target and parameter, and creation verifies backing dependencies.
No kernel-held pointer outlives the call.

Activation loads aes-xts-plain64, a 64-byte key, IV offset zero, data
sector 32768 and sector_size:4096, then resumes and checks its UUID,
name, table and backing device. Read-only activation sets
DM_READONLY_FLAG (0x1) on TABLE_LOAD and verifies that DEV_STATUS
reports it after resume, before publishing the mapping. Ordinary
activation verifies the flag is clear. Load/resume failure clears the inactive
table and removes the created device. Reencryption additionally permits
crypt targets at validated segment offsets/IVs and linear targets over
owned helper mappings or the raw data region. Keys still enter only the
wiped packet. Suspend requests fix NOFLUSH and SKIP_LOCKFS. Temporary
crypt mappings may use DM_DEV_REMOVE with DM_DEFERRED_REMOVE (0x20000),
requiring ABI minor 27 or newer; a held safe std File keeps the mapping
alive until its final close, including process exit. Safe std publishes `/dev/mapper/NAME` as a symlink to the
verified devtmpfs node; names cannot contain path separators, and an
unrelated regular file or live mapping is never replaced. Safe std's
existing lock-file protocol serializes td-luks open/close by mapping
name; kernel CREATE must succeed before a stale entry is unlinked,
including when competing with stock cryptsetup. Reencryption's UUID lock
precedes header and mapping-name locks. Initial UUID discovery uses a
nonblocking shared header lock, so open/start/resume refuse an active
exclusive owner without waiting for its full operation. Close takes the UUID lock, refuses
an active reencryption, and traverses bounded dependencies to remove at
most the expected overlay and hotzone helpers, checking exact names,
volume-bound UUIDs and device identities. Unreferenced helpers at those
two names are admitted bottom-up only with matching UUIDs and dependencies
on the same backing device or an already verified helper. Authenticated restart cleanup
also removes orphan td-luks temporary maps with the matching volume UUID
and raw-device dependency. Busy retained stacks require close or reboot;
no force-remove or error target is exposed.

The safe runtime uses std's O_DIRECT file opens for raw and temporary
crypt devices, verifying block-device identities against the held device
and created mapping. A 4096-aligned zeroed-on-drop buffer carries one
plaintext sector. Header/resilience I/O stays on the locked buffered
File. Recovery and resume sync authenticated metadata before modifying
data or reusing resilience; clean/final commits follow the data sync.
`td-luks/DESIGN.md` records the stack and crash ordering.

`tests/confinement.rs` pins the complete syscall module, allowance and
program module inventory; packet tests exercise exact encoding and
malformed replies. `fixtures/activation.rs` compiles the same module
into a disposable QEMU oracle to inspect both programs' tables, exercise
suspend/resume and failed-load cleanup, and verify cross-program
activation, plaintext and removal. That helper runs control ioctls only
as guest PID 1; host preparation adds no target input or syscall surface.
`fixtures/reencryption.rs` also uses this pinned module only in its guest,
covering both resilience modes, stock interruption prefixes, live process
kills, concurrent data I/O, UUID exclusion and helper cleanup. Its host
owns a bounded QEMU child and temporary image; it does not issue ioctls.

## 25. `td-time` — UTC system and hardware clock writes

The library forbids unsafe code. The Linux x86-64 binary denies it,
with one function-scoped allowance around one private syscall instruction
in `clock_sys.rs`. Its two wrappers admit only clock_settime(227) with
CLOCK_REALTIME(0), a live sixteen-byte pair of signed seconds/nanoseconds,
and ioctl(16) with RTC_SET_TIME(0x4024700a), a borrowed RTC File and a live
36-byte array of nine signed calendar fields in Linux rtc_time order.
Both wrappers validate the supported 2020 through 2099 range; unused
fields are zero. The assembly accounts for rcx/r11 and memory effects.
There is no caller-selected clock, request, pointer or raw descriptor,
no mapping, adoption, FFI or process-wide environment mutation. Safe std
owns device opens, lock files, processes, bounded network I/O and status.
The safe runtime validates `/dev/rtc0` against sysfs's device number and
reads the RTC back through sysfs after writing. A failure is reported
separately from a successful system-clock correction.

Only the binary's runtime calls the wrappers, after either physical
consent or the automatic synchronization policy. Confinement tests pin
the complete raw module, instruction/allowance counts, constants, argument
layouts and caller inventory. Host tests never issue clock_settime or a
real RTC write. The QEMU oracle owns the mutable clocks. Any additional
syscall, request, clock ID, caller or allowance amends this section and
`td-time/DESIGN.md` in the same landing.

## 26. `td-primitives` — instructions a runtime check found

This surface is no syscall. The crate reaches the kernel only through std,
to read `/dev/random`. It denies unsafe code, with six function-scoped
allowances in `src/accel.rs`. Each holds one call to a `#[target_feature]`
function from code compiled without that feature, which is sound only on a CPU
that has it:

| Proof | Calls | Features asked and enabled |
|---|---|---|
| `AesClmul` | `aes_ni::new_key`, `encrypt_block`, `ctr`, `ghash` | `aes`, `pclmulqdq`, `ssse3`, `sse4.1` |
| `Avx2` | `chacha_avx2::crypt` | `avx2` |
| `ShaNi` | `sha_ni::compress256` | `sha`, `ssse3`, `sse4.1` |

Each method takes a proof value. A proof's field is private, and its only
constructor, `detect`, asks std's `is_x86_feature_detected!` for exactly the
features its module enables, so holding one means the question was asked in
this process. std's check includes the kernel's support for the AVX state.
The three modules hold no `unsafe`: since target-feature 1.1, functions with
matching features call each other safely, as they do the intrinsics that touch no
pointer, and these are the only intrinsics they use. Values enter registers
from integers through `set` and `insert`, and leave through `extract` and
`cvtsi128`, so there is no load, store, gather, raw pointer, `transmute`, `asm!`,
FFI or mapping, and every memory access is an ordinary bounds-checked Rust one. A
CPUID that lies, as a hypervisor could, faults the process on an illegal
instruction.

All of this is compiled only for x86-64; elsewhere the crate is safe Rust. Without
the features, its software paths run. A wrong answer from a backend is not a memory
matter and `td-primitives/DESIGN.md` owns it, with what is claimed about side
channels and the registers and stack these calls leave uncleared.

`td-primitives/tests/confinement.rs` holds the whole of `accel.rs` and `lib.rs`,
comments aside, against expected text, so each `detect`, each call and its proof,
the absence of any other constructor, and the modules' privacy are pinned at once.
It also pins that `accel.rs` alone holds `unsafe` and the three modules alone hold
`target_feature`; that each called function is defined in its module under exactly
the features its `detect` asks, with no `cfg` there; the banned forms above; the
absence of macro definitions, `include!` and module paths anywhere in `src/`, of
a leading `#!` on any file, and of another crate root in the manifest. A unit test
compares each `detect` with `/proc/cpuinfo`. This stops mistakes and makes a way
round it visible in review; it is not proof against a hostile author, who could
edit the test. Any additional instruction family, call or allowance amends this
section and `td-primitives/DESIGN.md` in the same landing.

## 27. `td-ssh` — a reduced SSH client and server

The local key tool also uses §14’s shared `td_fs::rename_entry` to
publish a complete signature under an exclusively claimed destination.
Both directory descriptors stay open across the no-replace rename.

The primitives are `td-primitives`, whose `unsafe` is section 26's and for CPU
instructions alone. The `td-ssh` library and its binaries deny it, with two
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

## 28. `td-alloc` — fallible heap ownership

The `no_std` library root `src/owned.rs` denies unsafe code. `src/raw.rs` has
nine narrowly scoped allowances: seven functions (`vector`, `grow_vector`,
`grow_string`, `Shared::new`, `Shared::inner`, `Shared::drop`,
`SmallText::as_str`) and the Send/Sync implementations for
`Shared<T: Send + Sync>`. No other module has an allowance. The source-mounted
`src/lib.rs` retains forbid and never imports this boundary, so the engine
and direct-rustc helper consumers retain their existing safe-only contract.

`vector` validates Layout::array, skips zero-sized layouts, admits the owning
budget's allocation attempt, calls the global `alloc::alloc::alloc`, refuses
null and transfers the exact pointer/layout once to Vec::from_raw_parts
with zero initialized elements. Layout comes from `core::alloc`. The raw
module also uses the matching `alloc::alloc::{realloc, dealloc}`.
Safe Vec operations and destruction then own initialization, moves and free.
Budgeted growth never exposes the inner Vec and reserves before an operation
could grow it. Both old and new layouts stay charged during replacement.
`grow_vector` validates the new array layout before calling global realloc
with the old Vec's exact nonzero layout and unchanged alignment. It keeps
the original Vec intact on null. Success consumes that allocation and
preserves every initialized element; an immediate pointer write replaces
the Vec descriptor without dropping the consumed descriptor. No callback
or fallible step occurs between realloc success and descriptor replacement.
An empty Vec uses vector; zero-sized elements never need growth.
`grow_string` lends its private byte Vec only to grow_vector, which leaves
length and initialized bytes unchanged on success and failure, preserving
UTF-8. The allocator may extend in place; accounting still admits the full
replacement beside the old layout before calling it.

The private Shared block contains an atomic strong count and initialized T.
Creation admits the metadata allocation through its caller's policy, allocates the nonzero exact layout,
refuses null, and writes both fields before publishing. A live handle lends
only shared references. Clone uses checked atomic increment capped at
isize::MAX; there is no weak count, mutable access, or public raw conversion.
Release decrements with release ordering; the last owner acquires a fence,
moves the initialized block into a local, deallocates its exact original
layout, then drops the local. No Pin or address guarantee escapes Shared.
State returns its parent metadata charge only after the block is freed;
a panicking T destructor cannot leak that block or expose freed memory.
Shared is Send and Sync only when T is both. Production T is the private
budget State or a private SharedValue<T> containing a value followed by its
Charge. State's parent-chain depth is bounded at construction. The public
safe BudgetShared wrapper admits the complete SharedValue control-block
layout before construction; after the last reference frees that block,
field order drops the nested value before returning this admission. Any
nested allocation requires its own budgeted owner. No Pin guarantee escapes.

SmallText<N> has private fixed bytes and a u8 length, limiting its content
to min(N, 255) bytes. Empty construction and Copy preserve validity;
copy/append accept only complete str values, check the length and slice
before copying, then update length. Refusal leaves the value unchanged.
ASCII lowercasing preserves UTF-8. The sole additional conversion,
SmallText::as_str, lends from_utf8_unchecked over that initialized prefix.
No mutable byte view or raw constructor escapes, and the returned borrow
excludes mutation. The fixed storage itself allocates nothing and belongs
to its enclosing owner's accounting; it is not independently charged.

Tests cover alignment, zero-sized values, layout overflow, null-equivalent
injected refusal, rollback, replacement overlap, concurrent admission,
worker handoff, owner lifetime, typed destruction and unwind. The source
confinement test pins the allowances and keeps unsafe out of other modules.
No allocator override, syscall or external dependency is introduced.

## 29. `td-pty` — the PTY device, its child's session and the foreground relay

td-pty's `sys.rs` carries exactly FOUR x86-64 Linux syscalls through one
function-scoped instruction: `ioctl` (16) pinned to five PTY requests and
two termios requests, `setsid` (112) for a PTY child that leads a
session, and `rt_sigprocmask` (14) and `rt_sigtimedwait` (128) for the
foreground relay described below. A second function-scoped allowance
adopts the slave descriptor `TIOCGPTPEER` installs into `OwnedFd`, and a
third installs a PTY child's pre-exec hook. Safe `std` opens the master
and owns every read, write, thread and close. No raw pointer or descriptor
escapes the private module; the crate root denies `unsafe` and is the
module's only caller, the bounded keyboard queue has no raw boundary, and
the three allowances are the module's only ones. Other architectures are
refused at compile time. The crate depends on nothing but `std`.

The PTY is a crate of its own, apart from the toolkit (§19), so that a
program running a child on a terminal or a test needing a real one does
not stage the UI toolkit for it: td-term
and td-sandbox depend on td-pty, and so do the PTY tests of td-init (§3)
and td-sh (§8) as a dev-dependency. A consumer inherits the device
through `Pty` and `window_size`, its child's session through `spawn`
with `ChildCommand::leads_session`, and the relay through
`RelayTerminal`, and nothing else; one that needs a raw surface of its
own gets its own roster entry. td-term and td-sandbox forbid `unsafe`.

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
that the crate root is its only caller, each device, session and relay
wrapper at one site. The installer is called only under `leads_session`,
the master is opened with `O_NOCTTY`, and every published size is read
back. The tests also pin that the source is exactly the crate root, the
queue and the raw module, and that the manifest and lock name no
dependency. Kernel tests exercise a real PTY's unlock, peer, published
and read-back sizes, a child's view of them and of its session with and
without `leads_session`, and the relay's exact restoration of terminal
attributes.

### Foreground terminal relay

The private sys module carries TCGETS=0x5401 and TCSETS=0x5402 over a
borrowed File and exactly 36 bytes of Linux x86-64 kernel termios. The
crate root's `RelayTerminal` is the only caller. It preserves the original bytes, changes the
compiled raw-mode flag masks plus VTIME/VMIN, and restores the original
bytes. No arbitrary request, descriptor adoption or FFI is added.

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
crate root's `RelayTerminal`. td-sandbox's frontend is safe Rust and
consumes the relay through td-pty only.

No mmap, ioctl beyond the five PTY and two termios requests, session call
beyond the child's pre-exec hook, signal set beyond the compiled relay
mask, descriptor adoption beyond the slave, close syscall or credential
call is authorized here. A fifth syscall, eighth ioctl request, another
caller, or additional allowance amends this section and
`td-pty/DESIGN.md` in the same landing.

## 30. `td-db-server` — the btrfs no-copy-on-write flag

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
request, flag, caller or allowance amends this section and
`td-db/DESIGN.md` §3 and §20 in the same landing.

## 31. `td-math` — scalar square roots

The library denies unsafe code. Two function-scoped allowances in
`td-math/src/sse2.rs` load a scalar into a register, take its square
root and extract its low lane. The module is compiled only under
`all(target_arch = "x86_64", target_feature = "sse2")`. This guarantees
both SSE and SSE2 for the binary32 and binary64 intrinsics. Every input
bit pattern is valid. The functions take and return values and have no
pointer, memory operand, assembly, foreign call or runtime dispatch.
Other targets compile the safe integer-based implementation.

The crate denies unsafe code in its manifest. The portable modules also
forbid it. The confinement test pins the source roster, build predicate
and two intrinsic wrappers. The root tests compare portable and selected
results against the host square root across all exponent classes.

## H1. `td-vm-registrar` — host Git account enrollment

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
sites. Existing binary roots stay forbidden; new code outside this one raw
function cannot add a scoped allowance. Kernel tests check actual connected
credentials; parser tests refuse short, zero and unmapped results. A second
syscall, option, caller or allowance amends this section and `td-vm/DESIGN.md`
in the same landing.

## T1. td-mta — test-only Rust allocation observation

The human-approved test instrumentation exception is confined to
`td-mta/tests/support/allocation_shim.rs`, included only by the separate
`tests/rust_alloc_probe.rs` integration executable. Cargo marks this target
`harness = false`: one main runs each observation sequentially without libtest
workers. The root is `cfg(test)` and denies unsafe code. The production
library forbids the keyword; the binary has only the section-22 boundary.
No runtime feature enables a probe.

One impl-scoped allowance covers `unsafe impl GlobalAlloc` and exactly four
methods (`alloc`, `alloc_zeroed`, `dealloc`, `realloc`). Each has exactly one
block forwarding to the matching `std::alloc::System` method. Nine occurrences
of the keyword and one scoped allowance are the complete inventory. There
are no pointer dereferences, FFI declarations, allocator substitutions,
changed layouts or manually owned allocations. The caller's GlobalAlloc
contract supplies nonzero valid layouts, live pointers with matching layouts,
and valid nonzero replacement sizes. Forward those values unchanged; return
System's pointer including null unchanged. A failed realloc retains the old
allocation and counter charge. Successful realloc charges only the change in
requested bytes; it cannot observe System's transient copy/allocator overhead.

Bookkeeping uses fixed atomics, checked arithmetic and a sticky invalid bit;
it never allocates, formats, locks, unwinds, or changes allocator success.
There is no counter reset or sampling enable switch. Underflow or overflow
invalidates evidence. Requested live bytes and the lifetime high-water mark
are observations at the wrapper's atomic accounting points, not native heap
usage. Concurrent calls remain memory-safe, but individual snapshot fields
are not coherent during activity; qualification reads at quiescent boundaries.
No simultaneous-worker or thread-specific attribution is claimed here.

The safe model fixture covers success/failure, grow/shrink, underflow and
counter overflow. Safe Vec/Box operations exercise real forwarding, zeroed
memory, over-alignment, failed growth preserving data, and released charges.
These observations are not memory-safety assumptions: optimizing Rust may
eliminate allocation calls. The pinned artifact must produce positive control
observations before the probe accepts zero-call hot-path evidence.

`tests/allocation_confinement.rs` pins the complete shim and accounting source,
checks the exact keyword/allowance inventory, the test root/manifest, and
refuses additional owned code surfaces or production imports. The portable
builder admits one additional qualification artifact, validates its static
ELF, and uses its declared binutils nm to require the counter symbol only in
that executable and refuse probe symbols in all other retained executables.
No linker flags or production allocator change. The admitted closure
compiles no C, so every allocation td-mta's own code and its crates make
goes through the global allocator T1 wraps; libc's internal allocations,
which do not, stay outside the count, and Rust counts must not certify the
complete service ledger.


## T2. td-mta — retired

No surface. T2 named a libc-boundary allocation observation executable that
wrapped libc's allocator entry points; the admitted closure compiles no C,
and no executable wraps them. The portable builder refuses any `__wrap_`
symbol in every retained executable. The number is not reused.

## T3. td-mta — test-only termination sender

`tests/support/termination_sender.rs` is included only by the
`postgres_probe` process test, whose root denies unsafe code. Its one
function-scoped allowance contains two architecture-selected instructions,
x86-64 `kill(62)` or aarch64 `kill(129)`. The safe function borrows the
fixture's retained Child, derives its positive PID, and accepts only an enum
selecting SIGINT or SIGTERM. There is no process-group or arbitrary-PID API,
FFI, pointer, descriptor adoption or signal handler. Tests call it only on
a serving child that reported readiness, before reaping it; the guard kills/reaps that
same child on failure. The exact source and sole inclusion are pinned by
confinement tests. It is absent from every production binary and library.

## T4. td-secret — test-only PTY fixture

`td-secret/src/pty_fixture_sys.rs` is declared only as `#[cfg(test)] mod
pty_fixture_sys;` in td-secret's library, and only `pin_terminal.rs`'s
tests call it, to open real PTYs for the PIN terminal (§15). It has one
function-scoped x86-64 syscall instruction, ioctl(16) with exactly two
requests, TIOCSPTLCK(0x40045431) with a pointer to i32 zero and
TIOCGPTPEER(0x5441) with flags RDWR|NOCTTY|CLOEXEC(0x80102), and one
function-scoped adoption of the peer descriptor TIOCGPTPEER returns. It is
td-authd's former test-and-relay PTY allocator, which td-secret's tests
compiled by path, cut to those two requests when the relay left td-authd;
td-pty carries the same two requests (§29); this fixture remains a
second, test-only copy of them.
td-secret's confinement test pins the instruction, both requests, the
flags, the adoption, both scopes and the test-only declaration. It is
absent from the production binary.


The notebook mail intake is another safe caller of td-authd's existing
`secret_sys::peer_uid` SO_PEERCRED surface. It compares the accepted Unix
socket's peer UID to the fixed portal UID 991 before reading a frame. It
adds no raw syscall or unsafe block. AppId authentication remains in the
portal's broker query; peer UID is not treated as the mail application ID.

Firefox's jail binds each admitted physical FIDO hidraw node and its
sysfs leaf using td-jail's existing mount boundary. Stage 1 checks the
report descriptor against td-fido's shared CTAP HID profile, verifies
both bind identities, and holds the opened nodes until the instance
ends. The kernel retains each minor while its open file is held, even
after unplug. td-authd uses the standard library's descriptor-based
ownership and permissions operations for the reserved Firefox group.
Stage 2 checks the exact device and sysfs name sets and the mount
restrictions. Stage 1's device descriptors do not cross exec.

## H2. td-vmm host KVM machine

The host tool's three function-scoped allowances in `td-vmm/src/kvm.rs`
cover one x86-64 syscall instruction, one adoption of the fresh RAM file, VM or vCPU
descriptor and one bounded mutable slice over a live read/write mapping.
The raw calls are memfd_create, mmap, munmap, ioctl and getsockopt.
The paired NIC reads only SOL_SOCKET/SO_TYPE on its cloned stdin descriptor
and requires SOCK_DGRAM and two unnamed AF_UNIX endpoints. memfd_create
takes one fixed name and MFD_CLOEXEC. mmap maps the private memory file
or vCPU descriptor shared read/write at offset zero. Only the memory file
has positioned I/O, which checks every guest range. The optional Linux
framebuffer reader uses positioned reads from its fixed visible rows while
the vCPU runs. Firmware scanout instead reads bounded visible rows from a
separate 4 MiB memfd. The screen socket supplies no address or length.
The ioctl requests are GET_API_VERSION, GET_VCPU_MMAP_SIZE,
GET_SUPPORTED_CPUID, CREATE_VM, SET_TSS_ADDR, SET_IDENTITY_MAP_ADDR,
SET_USER_MEMORY_REGION, CREATE_IRQCHIP, CREATE_PIT2, CREATE_VCPU,
SET_CPUID2, GET_SREGS, SET_SREGS, SET_REGS, RUN and IRQ_LINE in the KVM
namespace. Low RAM occupies slot zero. RAM above 3 GiB occupies slot two at
4 GiB in the same sparse mapping. The intervening PCI aperture is
unregistered and all virtio rings and descriptors exclude it. Firmware boot adds an owned
memfd in slot one with KVM_MEM_READONLY, ending at 4 GiB. Its mapping
outlives the VM. The adjacent variables area is outside the slot. Bounded
MMIO accesses reach a private byte array owned by the monitor. For firmware video, slot three maps only its dedicated
memfd at a 4 MiB aligned PCI BAR between the end of low RAM and the
IOAPIC. Disabling or relocating the BAR removes the old slot before a
new one is registered. The video mapping also outlives the VM.
The VMX identity map is at 0xff7fc000 and the three
TSS pages start at 0xff7fd000, below either supported ROM.
The monitor drives COM1 IRQ 4 and the shared virtio interrupt on IRQ 11.
Under the bus lock, the playback clock reads bounded descriptor and sample
ranges through the RAM file, publishes the used entry, then tests interrupt
suppression and updates IRQ 11. The clock only borrows file descriptors.
The registered mapping and the vCPU descriptor remain on the vCPU thread.
The optional pointer receiver writes complete virtio-input events into
bounds-checked guest buffers through the RAM file under that same lock.
It borrows the VM descriptor for IRQ 11 and never receives the vCPU.
The optional PCIe slot receiver updates slot presence and drives IRQ 10
under the bus lock. It has no access to guest memory or the vCPU.
The optional i8042 keyboard uses IRQ 1. Its receive thread can change
that line under the same controller lock as the vCPU port handler.
It receives neither a vCPU descriptor nor access to guest memory.
The optional COM1 receiver has the same limits and drives IRQ 4
under the UART lock shared with the vCPU port handler.
The mapping and descriptor lifetimes and the guest interface are specified
in `td-vmm/DESIGN.md`.


## H3. td-vm host disk exclusion

Only `td-vm/src/disk_lock.rs` calls libc fcntl with x86-64 Linux
F_OFD_SETLK (37) or F_OFD_GETLK (36) on a borrowed regular file.
The idle check holds an exclusive lock from zero through EOF. The
template and raw-copy readers hold read locks at 100 and 201–203 and test for
conflicts at 200 and 101–103, matching QEMU's permission-byte
protocol. All ranges use SEEK_SET. A 32-byte initialized C flock
outlives the synchronous call. Closing the file releases any locks.
Confinement tests pin the raw source and its callers. Image I/O uses std.

## T5. td-cloud-fixture guest metadata addresses

A single function-scoped allowance in `td-cloud-fixture/src/address.rs`
calls Linux x86-64 `ioctl(SIOCSIFADDR)` (0x8916) on a borrowed UDP
socket. Its 40-byte, eight-byte-aligned ifreq contains one fixed alias
name, AF_INET, a zero port and the corresponding IPv4 octets. The only
callers set 169.254.169.254 on lo:imds and, for Azure, 168.63.129.16 on
lo:wire. All storage lives through the call. The integration-only binary
runs inside the private peer VM. Its source confinement test pins the
request, call sites and raw boundary.
