# td-gpu-linux client images and offscreen diagnostic

The encoder and CLI wrapper forbid unsafe code. The Linux library
denies it with three function-level exceptions in
`td-gpu-linux/src/sys.rs`. The x86-64
Linux instruction in `syscall` takes six integer arguments and returns
the raw signed result. It declares rcx and r11 clobbered, permits
memory effects and has six call sites for five syscall numbers.

## prctl (157)

In compositor mode, before touching the card the helper sets PR_SET_PDEATHSIG (1) to
SIGKILL (9) for itself. It then writes two bytes to the private stdout
pipe held by its supervisor. A supervisor lost before the signal was
armed has closed the only reader, so the helper exits before probing.
The supervisor thread stays alive through child exit.

## ioctl (16)

With no arguments the diagnostic borrows stdin, a duplicate of the
compositor's card. It checks for a primary DRM character device before
VERSION. Each client surface, copy worker or client test opens a fresh render node read-write
with O_NOFOLLOW. It accepts only `/dev/dri/renderDN` with decimal N
from 128 through 191 and checks the open character device's full
device number against major 226 and that minor. Both modes require
the exact amdgpu name before any driver request. An invocation
under another account acquires no new rights. Only the copy worker
accepts received descriptors. All programs and operand sizes are fixed.

The shared ioctl helper exchanges stack arrays of u64 words, checking
the encoded request size against the array. The PRIME helper admits
only export and import with exactly three u32s. Linux consumes all nested user pointers
during the call. The driver retains the GEM object for GPU execution.
An interrupted query retries once with the original operands. Mutations
fail closed on interruption because replay could duplicate a submission
or act on a handle that has already been freed.

| Request | Number | Fixed operand and lifetime |
| --- | --- | --- |
| VERSION | 0xc0406400 | 64 bytes with a live writable 16-byte name and no date or description |
| GEM_CLOSE | 0x40086409 | 8 bytes naming one owned object |
| PRIME_HANDLE_TO_FD | 0xc00c642d | 12 bytes for the render client's output handle, DRM_CLOEXEC and returned fd |
| PRIME_FD_TO_HANDLE | 0xc00c642e | 12 bytes for the returned handle, zero flags and the diagnostic's live image or worker's borrowed plane fd on a separate render file |
| GEM_CREATE | 0xc0206440 | 32 bytes for 3229 CPU-accessible GTT pages on the card. The render producer creates one executable page and two allocations of up to 8192 pages each (74 and 2024 in the diagnostic). Readers create one executable page and a destination of up to 8192 pages (2024 in the diagnostic). |
| GEM_MMAP | 0xc0086441 | 8 bytes exchanging an owned handle for a mapping offset |
| CTX | 0xc0106442 | 16 bytes for normal allocation, QUERY_STATE2 and free |
| CS | 0xc0186444 | 24 bytes pointing to two live chunk pointers, their headers, one BO list with one or three entries and one descriptor for a 256-, 512- or 768-byte compute IB |
| INFO | 0x40206445 | 32 bytes pointing to a writable 40-byte HW_IP_INFO result for compute instance zero |
| GEM_VA | 0x40406448 | 64 bytes for one of six fixed card ranges or three ranges per render file, MAP or UNMAP only |
| WAIT_CS | 0xc0206449 | 32 bytes polling the returned fence on that context and ring zero |

## mmap (9) and munmap (11)

The second exception is `Buffer::transfer`. It maps the exact length
used at creation, at the page-aligned GEM offset with MAP_SHARED, read-write for
upload and read-only for verification. The mapping exists only inside
that function. Raw volatile u32 accesses stay below the mapped byte
count divided by four. On the card the object has 13,225,984 bytes.
The first four pages correspond to the fixed host array. The remaining
1200 source and 2025 output pages are generated on upload and verified
on readback without a second allocation. A mismatch still unmaps the
CPU view before returning. No Rust reference is constructed
over device memory. The same address and byte count go to munmap before
return. A mapping fault can terminate the calling process. The client
maps only its own fixed-size GEM allocations, never a received image.

The card object is private to the compositor's DRM file. The GPU mappings
grant RX for shader instructions and indirect commands, R for source
and RW for output. Neither GPU-executable page is GPU-writable.
Upload ends before any submission. Every verification follows a
completed fence and a clean context query. No retry, unmap of GPU
addresses or explicit recycling follows an ambiguous submission,
timeout or reset. One run per compositor bounds the resources left on
the shared file. See [td-gpu](../td-gpu/DESIGN.md) for the schedule.

## Client export

The render client maps separate code and IB (RX), glyphs (R) and
image (RW) objects with unmapped guard pages between them. It initializes
all bytes, including zeroing unused storage. Each redraw updates
private uploads only after the last fence and a clean context check.
Only the private input can use sparse writes. Compare equal-length
CPU slices after validating the current layout and input length.
Write changed blocks by their word indices, checking each index against
the full mapping's word count at the same volatile store as full uploads.
No byte of the mapped input is read back to decide what changed.
The library exports only after the first completed draw. The diagnostic
also checks every word and the context on the first and last frames
of both series. `export_image` alone adopts the fresh nonnegative descriptor
returned by a successful PRIME call. This third scoped exception uses
`File::from_raw_fd` once. The output handle is fixed by the caller.
No other object is exported. No CPU mapping survives export. The file
owns cleanup even on a length mismatch. A failed submission ends the run
and closes the private render file without further submissions or
explicit GPU address reuse.

The client owns one render file per surface. The queue owns the file
and supplies it to operations on that surface's three handles. The
card diagnostic instead borrows the supervisor's descriptor. A redraw
consumes the previous surface and returns it only on success. Only
the diagnostic maps output for verification, including two redraws
while the export is still private. Application redraws never map
the exported image and must wait for compositor release. See
[td-gpu-linux](../td-gpu-linux/DESIGN.md) for the caller contract.

## Diagnostic import

The render-node diagnostic passes its own completed export to
PRIME_FD_TO_HANDLE. Check the second file's device number and chip
against the producer and require the fixed surface layout. Use one
import on a fresh file so a returned GEM handle has one owner even
when PRIME would reuse an existing handle. Keep the image descriptor
open. The consumer has no CPU mapping offset for the import. Bind
its full size read-only in the GPU address space. A private RX page
holds the program and IB and a private RW object holds the result.
One unmapped page separates each pair. The imported pixels can never
be commands. Include all three handles in the submission. Retire
each reader before the next producer write and each writer before
the next read. An error ends the diagnostic, leaving any uncertain
work to file teardown. Only after successful retirement may the
reader unbind and close its handles explicitly.

## Worker import and pwrite64 (18)

`Snapshotter` owns a fresh gfx1103 render file. It exports nothing.
The helper measures the received plane, checks the complete image and
keeps both received descriptors live throughout the copy. Import one
plane at a time with the diagnostic's read-only GPU binding and guards.
Never request a CPU mapping offset for that plane. Submit only locally
encoded work. Retire the import after a signalled fence and clean
context, then unbind and close its handle before receiving another.

For a direct copy the compositor supplies a second PRIME descriptor
for a private idle snapshot. Import that destination on the same worker
and reject a handle equal to the input or code. Bind the measured
page-rounded object read/write at the guarded output address. The
shader writes at the crop offset and full destination stride. Retire
and close both imports before success. No CPU map or pwrite is involved.

For a packed copy `SnapshotOutput` retains a shared read-only CPU mapping of the private
GTT result across jobs. Unmap the exact address and object length on
replacement or drop. After retirement, pass the raw address and checked
visible byte count to pwrite64 at offset zero on the borrowed destination.
The GPU writes packed rows. No page padding is sent and no reference
is formed into the mapping. A short write, reset or any other failure
consumes the worker and ends the process. The parent discards the result.
Until submission has confirmed retirement, failure or loss of the reply
requires disconnect without releasing the plane.

The host tests pin the syscall and request roster, allowance sites,
access flags and instruction count, and exercise refusal to read or
reuse on a failed wait, timeout or reset.
