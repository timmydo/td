# GFX11 compute encoding

`td-gpu` is a core-only, allocation-free encoder. It takes numbers and
returns words. It opens no device, accepts no descriptors, and submits
nothing. The compositor has no dependency on this crate yet. The
integration contract lives in
[Hardware rendering](../applications/hardware-rendering.md#td-gpu-the-compositors-gpu-backend).

## Targets

| GC IP | Compiler target | Shader and PM4 layout |
| --- | --- | --- |
| 11.0.1 | gfx1103 | Wave32, five user SGPRs for fill and seven for transfers |
| 11.5.1 | gfx1151 | Same |

Match the complete device IP tuple. Linux
`drivers/gpu/drm/amd/amdkfd/kfd_device.c` distinguishes IP revisions
from compiler targets. In particular GC 11.0.3 is a different device.
Other revisions, even ones sharing a compiler target, stay on the CPU.

## One solid fill

`Chip::fill` produces one fixed program and its dispatch fragment.
Coordinates are relative to the first byte of a linear XRGB8888
rectangle. Width and height must be positive. The pitch must be a
multiple of four and cover the row. There is no padding requirement
after the last pixel. The final byte must be inside the supplied span
and its displacement must fit in 32 bits.

The encoder accepts nonzero low-half GPU virtual addresses below
2^47. It reserves a 256-byte aligned slot of 256 bytes for the program
and requires a dword-aligned output span. The two ranges must be
disjoint. These arithmetic checks cannot establish ownership, backing
storage, permissions or physical non-aliasing. The eventual submitter
must derive both ranges from its own live allocations and keep them
alive until retirement. A client must never supply a program, packets,
addresses or writable storage.

`SET_SH_REG` programs the code address in 256-byte units, resources,
32 × 1 × 1 threads and five user words. The resource fields select
the minimum VGPR allocation, workgroup processor mode, ordered memory
and X and Y group IDs. Each fill zeros `COMPUTE_PGM_RSRC3` so shared
VGPRs, instruction prefetch, traps and image operations cannot carry
over from a different program. There is no scratch, LDS or floating-point
arithmetic. `DISPATCH_DIRECT` launches one wave per group, starting
at zero, with one group row per pixel row.

| Register | Initial value |
| --- | --- |
| s0, s1 | Low and high halves of the output address |
| s2 | Color as 0x00RRGGBB |
| s3 | Pitch in bytes |
| s4 | Width in pixels |
| s5, s6 | Group X and Y |
| v0 | Local X in 0 through 31 |

The shader computes the row offset in s6 and X in v0. A compare
narrows EXEC to lanes with X below width before the only store.
Each active lane adds four times X to the row offset and stores v1
through the base address. All paths end with a store wait and
`S_ENDPGM`. A wave-local wait provides no host completion signal.

## Linear transfers

`Chip::blit` takes two equally sized pre-clipped rectangles. Both
follow the fill span rules and must also be disjoint from each other.
The seven user registers hold the destination and source address
pairs, their respective byte pitches, and width. Group IDs move to
s7 and s8. The shader derives the row offsets in s9 and s8, masks
the last wave before any memory access, then uses v1 and v0 for the
source and destination offsets. Both programs fit the same 256-byte
slot and minimum register allocation on both chips.

Copy masks off the high byte. Over reads premultiplied ARGB8888 and
an opaque destination. It extracts each channel, multiplies the
destination by inverse alpha and computes floor division by 255
with a multiply by 32897 and a right shift of 23. The largest
intermediate fits a u32. Saturating the sum with the source channel
also matches the CPU for malformed premultiplied input. Both modes
write XRGB8888 with a zero high byte. Each invocation owns its pixel.
Ordering across invocations that touch the same pixel is the caller's
responsibility.

## Verification and limits

The instruction fields follow AMD's
[RDNA 3](https://gpuopen.com/download/rdna3-shader-instruction-set-architecture-feb-2023.pdf)
and [RDNA 3.5](https://gpuopen.com/download/rdna35_instruction_set_architecture.pdf)
ISA references. The test records the assembly beside independently
assembled words for both targets. No assembler is needed to build or
test the crate. The packet fixture follows Linux
`drivers/gpu/drm/amd/amdgpu/soc15d.h`, the GC 11.0 and 11.5 offset
and mask headers, and AMD's
[SH register addresses](https://github.com/GPUOpen-Drivers/pal/blob/dev/src/core/hw/gfxip/gfx9/chip/gfx9_plus_merged_offset.h).
Packet and instruction words serialize little-endian.

This fragment alone cannot be submitted. Queue initialization, code
padding and cache visibility, buffer residency, fences, reset handling
and the independent fallback chain belong to the device integration.
Before enabling composition, compare against recorded hardware packets
and run the fixed-scene selftest on both targets. A word comparison
or a CPU model of the lane addresses cannot certify execution.
