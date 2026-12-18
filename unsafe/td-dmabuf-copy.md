# `td-dmabuf-copy` — the compositor's copy helper

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first. `td-dmabuf-copy/DESIGN.md` is the crate's
contract.

The crate `deny`s `unsafe_code`; `src/sys.rs` alone carries the
module-level allowance, and its `unsafe` is this:

- One `syscall6` body, the crate's one `core::arch::asm!`, six argument
  registers because `mmap(2)` takes six. Its callers are the typed
  wrappers in the same module, and they issue x86-64 `write(2)` (1),
  `mmap(2)` (9), `munmap(2)` (11), `ioctl(2)` (16), `recvmsg(2)` (47),
  `prctl(2)` (157) and `seccomp(2)` (317), nothing else.
- `prctl` is issued once, with `PR_SET_NO_NEW_PRIVS` and 1; `seccomp`
  once, `SECCOMP_SET_MODE_FILTER` with no flags over the caller's
  program slice and its length. That is the helper confining itself
  before it reads a request.
- `recvmsg` reads into the caller's record with `MSG_CMSG_CLOEXEC` and a
  64-byte control buffer. Every `SCM_RIGHTS` descriptor the kernel
  installed is adopted into an `OwnedFd` at the one `from_raw_fd`, before
  anything is refused, so a record carrying too many closes them rather
  than leaking them; a truncated control message (`MSG_CTRUNC`) ends the
  helper as surplus descriptors do. `write` sends the one-byte reply.
- `ioctl` carries one request, `DMA_BUF_IOCTL_SYNC` (0x4008_6200), with
  an 8-byte `u64` operand fixed by its two callers to read-start (1) or
  read-end (5). The CPU filter admits that request alone.
- The mapping class, the helper's shape of it: `Mapping::read_only`
  issues `mmap` with `PROT_READ` and `MAP_SHARED` as constants, offset 0,
  the whole length the dmabuf measured, over a descriptor the request
  carried; the type owns the base and that length, `Drop` issues the one
  `munmap`, and the type is neither `Clone` nor `Copy`. It differs from
  td-compositor's scanout regions (`unsafe/td-compositor.md`, "The
  mapping class") in what it lends: nothing. The client owns and may
  still write the memory, so a slice over it would be a reference the
  compiler assumes stable over bytes another process changes.
  `Mapping::read` instead checks the span against the owned length and
  copies through raw pointers into the caller's buffer: volatile byte
  loads, or, on a CPU that reported SSE4.1, `movntdqa` streaming loads
  for the 16-byte-aligned middle under a `target_feature` function. A
  fault on that memory is `SIGBUS` in this process, which is the reason
  the process exists.

GPU helpers use the [td-gpu-linux boundary](td-gpu.md) for PRIME,
submission and packed readback. The filter additionally admits the
eight `SNAPSHOT_IOCTLS` on the pre-opened render descriptor only,
checking both words of its number and the request. This pins a number,
not a file description. No further receive follows render file loss.
The GPU filter also permits nanosleep, clock_gettime and clock_nanosleep.

The confinement test (`main.rs`) pins the one allowance and its module,
the one assembly block, the seven call numbers, the protection and
visibility constants, the request value and its agreement with the
filter, the one adoption site, the one mapping construction, and the
absence of `from_raw_parts`, `PROT_WRITE` and `PROT_EXEC`.
