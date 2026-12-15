# `td-dmabuf-probe` — the dmabuf boot check's guest client

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first. `td-dmabuf-probe/DESIGN.md` is the crate's
contract.

The probe is test-only. Its recipe builds a static binary that only the
dmabuf boot check's disposable volume carries, at
`/var/lib/td-test/td-dmabuf-probe`; no image ships it and nothing links
it. It runs as root in a td-vmm guest booted for the check.

The crate `deny`s `unsafe_code`; `src/sys.rs` alone carries the
module-level allowance, and its `unsafe` is this, every call through the
glibc the static binary links, declared in one `extern "C"` block of
eight functions:

- `ioctl(2)` with four value-pinned requests on vgem's card node,
  which the probe opened as root: `DRM_IOCTL_MODE_CREATE_DUMB`
  (0xc020_64b2) at 32 bits a pixel, `DRM_IOCTL_PRIME_HANDLE_TO_FD`
  (0xc00c_642d) with `DRM_CLOEXEC | DRM_RDWR`,
  `DRM_IOCTL_VGEM_FENCE_ATTACH` (0xc010_6441) with `VGEM_FENCE_WRITE`,
  and `DRM_IOCTL_VGEM_FENCE_SIGNAL` (0x4008_6442). Each takes one live
  struct of the kernel's size, asserted at compile time.
- One adoption of the descriptor the PRIME export returns, and one of
  the memfd's.
- `mmap(2)` once, `PROT_READ | PROT_WRITE` and `MAP_SHARED` as
  constants, offset 0, over the probe's own exported buffer for the
  exporter's size, which the dmabuf itself reports through `lseek` and
  `fill` checks against the length before it maps (any other length is
  refused); each 32-bit word is stored through the raw pointer with
  `write_volatile`, no slice is formed, and `munmap(2)` unmaps exactly
  that mapping. Nothing executable is mapped.
- `memfd_create(2)` once, one fixed name and `MFD_CLOEXEC`: the memfd a
  hostile client offers where a dmabuf belongs.
- `sendmsg(2)` once, one iovec over the request's bytes and one
  `SCM_RIGHTS` control message carrying one descriptor, with
  `MSG_NOSIGNAL`; a short send is an error.
- `setgroups(2)` with an empty list, then `setresgid(2)` and
  `setresuid(2)` with the human's ids for real, effective and saved
  alike: the drop from root after vgem's card node is opened, before any
  Wayland connection or thread.

`tests/confinement.rs` pins the one module, the eight declared
functions, the fourteen unsafe blocks, each request's value and single
use, the mapping's flags and its unmapping, the memfd and send call
shapes, the order of the drop's three calls, and, in `main.rs`, that the
card node is opened before the drop and the drop comes before the first
connection and the first thread. The probe is absent from shipped
binaries and libraries and adds no target syscall exception to the
roster.
