# td-gpu offscreen diagnostic

The encoder library forbids unsafe code. The diagnostic binary denies
it with two function-level exceptions in `src/sys.rs`. The x86-64
Linux instruction in `syscall` takes six integer arguments and returns
the raw signed result. It declares rcx and r11 clobbered, permits
memory effects and has exactly four callers by syscall number.

## prctl (157)

Before touching the card the helper sets PR_SET_PDEATHSIG (1) to
SIGKILL (9) for itself. It then writes two bytes to the private stdout
pipe held by its supervisor. A supervisor lost before the signal was
armed has closed the only reader, so the helper exits before probing.
The supervisor thread stays alive through child exit.

## ioctl (16)

The diagnostic borrows stdin, a duplicate of the compositor's card.
It checks for a primary DRM character device before VERSION and
requires the exact amdgpu name before any driver request. An invocation
under another account acquires no new rights. No received descriptors,
application buffers, arbitrary GPU programs or variable operand sizes
enter this interface.

Each ioctl exchanges a stack array of u64 words. The request's encoded
size must equal the array size. Linux consumes all nested user pointers
during the call. The driver retains the GEM object for GPU execution.
An interrupted query retries once with the original operands. Mutations
fail closed on interruption because replay could duplicate a submission
or act on a handle that has already been freed.

| Request | Number | Fixed operand and lifetime |
| --- | --- | --- |
| VERSION | 0xc0406400 | 64 bytes with a live writable 16-byte name and no date or description |
| GEM_CLOSE | 0x40086409 | 8 bytes naming only the diagnostic object |
| GEM_CREATE | 0xc0206440 | 32 bytes for 3229 CPU-accessible GTT pages |
| GEM_MMAP | 0xc0086441 | 8 bytes exchanging their handle for a mapping offset |
| CTX | 0xc0106442 | 16 bytes for normal allocation, QUERY_STATE2 and free |
| CS | 0xc0186444 | 24 bytes pointing to two live chunk pointers, their headers, one BO list with a single entry and one descriptor for a fixed 256-byte or 768-byte compute IB |
| INFO | 0x40206445 | 32 bytes pointing to a writable 40-byte HW_IP_INFO result for compute instance zero |
| GEM_VA | 0x40406448 | 64 bytes for one of six fixed ranges, MAP or UNMAP only |
| WAIT_CS | 0xc0206449 | 32 bytes polling the returned fence on that context and ring zero |

## mmap (9) and munmap (11)

The second exception is `Compute::transfer`. It maps exactly 13,225,984
bytes at the page-aligned GEM offset with MAP_SHARED, read-write for
upload and read-only for verification. The mapping exists only inside
that function. Raw volatile u32 accesses stay below BYTES/4 words.
The first four pages correspond to the fixed host array. The remaining
1200 source and 2025 output pages are generated on upload and verified
on readback without a second allocation. A mismatch still unmaps the
CPU view before returning. No Rust reference is constructed
over device memory. The same address and byte count go to munmap before
return. A mapping fault terminates only the diagnostic process.

The object is private to the compositor's DRM file. The GPU mappings
grant RX for shader instructions and indirect commands, R for source
and RW for output. Neither GPU-executable page is GPU-writable.
Upload ends before any submission. Every verification follows a
completed fence and a clean context query. No retry, unmap of GPU
addresses or explicit recycling follows an ambiguous submission,
timeout or reset. One run per compositor bounds the resources left on
the shared file. See [td-gpu](../td-gpu/DESIGN.md) for the schedule.

The host tests pin the syscall and request roster, allowance sites,
access flags and instruction count, and exercise refusal to read or
reuse on a failed wait, timeout or reset.
