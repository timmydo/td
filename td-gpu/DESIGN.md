# GFX11 compute encoding

`td-gpu` is a core-only, allocation-free encoder that forbids unsafe
code. [td-gpu-linux](../td-gpu-linux/DESIGN.md) owns the client
render-node driver and the offscreen diagnostic. The diagnostic
submits work on a card inherited from the compositor or on a newly
opened render node for the separate client test.
The compositor submits its own client layers on validated GPUs. The
integration contract lives in
[Hardware rendering](../applications/hardware-rendering.md#td-gpu-the-compositors-gpu-backend).

## Targets

| GC IP | Compiler target | Shader and PM4 layout |
| --- | --- | --- |
| 11.0.1 | gfx1103 | Wave32, five user SGPRs for fill, seven for transfers, twelve for glyph grids |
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
alive until retirement. The compositor must never take a program,
packets, addresses or writable target storage from a client.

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
source and destination offsets. All programs fit the same 256-byte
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

`Chip::snapshot` uses the same geometry, disjoint spans and register
layout to preserve all four bytes of every pixel. The shader moves
the loaded word to the store register after the load wait. This keeps
the alpha of a linear ARGB8888 image intact for later composition.
Only the final draw interprets the snapshot's format.

## Opaque glyph grids

`Chip::glyph_grid` draws a rectangular array of equal cells with
one color pair. Both the offscreen diagnostic and the client encoder
use it. Its private read-only span contains 256
top-left-aligned 32 × 32 A8 masks (256 KiB), a 256-word XRGB table
indexed by coverage, then one little-endian word per cell in row order.
Only the low byte of a cell selects a mask. The table can contain the
same rounded foreground and background mixtures as a CPU renderer.
Zero coverage writes the background. Overlapping or transparent
glyphs and partial cells are outside this contract.

The shared terminal renderer (`td_ui::vt_render::glyph_grid`) can
prepare this input in caller storage. It draws each distinct cell
once in white on black to recover coverage, including inverse video
and the cursor. Default ink, cell-local rules and whole cells fit this
representation. More than 256 distinct cells, other colors, hovered
links, rules phased across cells and visual bells require the ordinary
painter. A caller must clear any right and bottom margins separately
with table entry zero and keep the scratch apart from retained pixels.
This encoder has no device access or presentation side effects.

Both cell axes must be in 1 through 32 and divide the target exactly.
The output follows the fill bounds. Require the complete input span,
output span and program slot to be pairwise disjoint. There are no more
index words than output pixels, so their byte offsets also fit in
32 bits. The submitter owns and pins all storage through retirement.

The first eight user registers supply the output, atlas, table and
index base address pairs. The next four supply output pitch, cell
width, column count and cell height. Workgroup X, Y and Z in s12
through s14 select a column, cell row and scanline within the cell.
One wave masks out lanes past the cell width before any memory access.
It fetches the cell index, an aligned word of four coverages and the
selected color in order. Neither high index bits nor unused mask bytes
can select another slot. Each active lane owns exactly one output pixel
and clears the high byte.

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

The host-only instruction model in `td-gpu-linux` follows the IB descriptor, decodes
the emitted PM4 and runs each lane of the supported Wave32 subset.
It checks fetch, read and write permissions against the mapping table,
checks for duplicate stores and compares all pages after each pass
with the separate scalar reference. Clipped, overlapping plans also
run as batches against a per-pixel reference across wave boundaries.
The model requires a drain and cache invalidation between dispatches.
The fake device uses the interpreter to produce its readback. Execution is
serial and cannot establish cache coherence, scheduling or timing.

Qualify each chip independently before enabling live composition.
Run the fixed-scene selftest on that chip, compare all submitted IBs
with the verified hardware readback and require acceptance of both
private KMS framebuffers. Only gfx1103 has passed all six passes,
including the offscreen glyph grid. Keep gfx1151 on CPU
composition until its own validation. A word comparison or a CPU
model of the lane addresses cannot certify execution.

## Client rendering

`client::glyph_frame` builds a full linear XRGB8888 image in the
application's own GPU address space. Only that image can be shared
with a Wayland compositor through standard Linux DMA-BUF. Fonts,
glyphs and command buffers stay in the client. There is no td drawing
protocol. This is a command encoder only. It neither opens a device
nor grants GPU access. Applications still present through shared
memory without a qualified rendering and presentation path.

Use a dedicated zero-initialized output object, including row padding
and trailing pages. The caller supplies the same cell and surface
dimensions used to produce the grid, its exact bytes in a separate
read-only mapping and a private executable allocation. Validate all
three spans, including the full executable reservation, before writing
the upload. The first two 256-byte slots hold the glyph and fill code.
Only the following indirect buffer is submitted. The upload includes
the padded IB and excludes unused trailing storage.

Draw whole cells and fill any right and bottom margins from table
entry zero. The right margin ends where the bottom margin starts.
Each visible pixel is written once. Leave pitch padding untouched.
Keep mappings stable until the GPU has retired the job and keep the
image unchanged until the compositor releases it. The test-only
td-widgets dependency supplies real terminal grids and CPU reference
frames to the host instruction model.

`client::Layout` reserves one image per fresh GPU address space.
Start the executable page at 4 GiB. Leave one unmapped page before
the input and another before the output. Round the input and output
allocations up to 4096 bytes and the row pitch up to 256 bytes.
Each surface axis is at most 8192 pixels. Each object is at most
32 MiB including padding. Require at least one complete cell and
the exact unpadded grid length on each upload. A change of surface
or cell dimensions requires a new layout.

For a released image, `Layout::encode_rows` takes a complete grid
and a nonempty pixel band within the whole cells. Round the band
outward to cell rows. Advance the cell list and destination by the
same number of rows. Keep the mask and color table addresses fixed.
Leave the margins and other rows untouched. The caller must know
that those pixels already match this grid.

### Mixed text and graphics

`Layout::text` uses the same three guarded allocations. A 16 KiB
prefix holds sixteen 256-entry XRGB coverage ramps. Tight little-endian
words follow, one per pixel. Bit 31 selects literal RGB. Otherwise the
low twelve bits index the prefix, with coverage in the low byte. The
fixed transfer shader loads both operands, selects the low 24 bits of
one and stores a single XRGB pixel. No input word addresses memory
outside the prefix. The pixel offset includes its length and the
combined input fits the 32 MiB limit. The output has its own padded
pitch. Encode only whole frames, with exact input length.

### Render-node diagnostic

From the native graphical session, run the compositor's sibling
`td-gpu-selftest --client /dev/dri/renderDN` with the actual render
node path. The diagnostic admits only the dedicated render minor
range 128 through 191. It declines extended minors, which require a
separate node-type check. The helper uses only the caller's existing device access.
It opens its own render node, checks the DRM device and compute engine
and creates a normal-priority context. It receives no card descriptor
or Wayland connection and does not run the compositor's test.

Use the existing diagnostic's video pattern as a 191 × 51 grid of
10 × 21 cells. Encode it with the client path into a 1919 × 1079
linear XRGB8888 image with 7680-byte pitch. Each row ends with one
unused word. The right nine columns above the bottom eight rows and
those eight whole rows use the background color. Three independent
GTT objects hold code and IB, input and output. The GPU has read and
execute, read-only and read-write access respectively. Clear the
entire output including padding once before drawing.
List all three handles in every submission on compute ring zero.

Upload the private objects, submit once and verify, time 120 more
submissions without uploads and verify again. Then time 120 redraws
into the same image. Invert every RGB entry in the grid's table before
each redraw. Verify the first inverted image and the last restored one.
This exercises both new glyph colors in the input and new margin
colors in the commands without clearing any previous pixels.
Each wait uses the offscreen test's one-second budget and reset checks.
Compare every word of the input, code and image against the CPU
reference, including zero padding through the end of each allocation.
Any failure ends this attempt. Only then export the finished image
through PRIME with close-on-exec and check its size. Import once on
a fresh render file on the same device. Give the reader its own
context, executable page and destination. Copy the entire visible
image on the GPU and verify every word, including the unchanged
destination canaries in the padding and allocation tail. Check the
executable page too. Redraw the inverted image and verify both the
producer and the reader. Restore and verify the producer, then retire
its mappings, release the objects and context and close its DRM file.
Use the existing import to copy and verify the restored pixels, time
120 more copies and verify again. Retire the reader and check the
export size again.

Report `TD-GPU-CLIENT` with `reuse=ok import=ok`, chip, node, geometry,
byte count and three latency distributions. `submit_to_fence` isolates
submission and completion. `encode_to_fence` includes encoding, both
uploads and the initial context check. Both exclude grid preparation,
readback and export. `copy_to_fence` measures a GPU copy of the
already imported image, excluding import, setup and readback.
Require the final `TD-GPU-SELFTEST PASS`.
Wayland import, compositor release and presentation remain separate
checks. The helper drops the export without displaying it.

## Linear scene planning

`scene::Scene::plan` encodes one damaged rectangle into caller-owned
scratch. The caller supplies the union of all damage owed by that
particular output slot, including changes made during CPU fallback.
Use the whole output for a new or invalidated slot. Layers run from
bottom to top, already cropped, unscaled and with pixel alpha applied.
Resolve busy client fences to the previous stable content before
planning. Keep all referenced storage alive through retirement.

Clip damage to output bounds, then each layer to damage, retaining
both original pitches. A copy covering the entire clipped damage
replaces the background clear and all earlier layers. A blend never
does. Validate the full spans of visible inputs and output against
each other and the three consecutive program slots before encoding.
Read-only inputs may alias one another. Only the returned prefix
describes work. Empty damage needs no dispatch. Insufficient space
or invalid geometry requires CPU fallback.

Each step is a separate dispatch fragment. A caller staging its own
opaque grids may interleave `Step::Glyphs` with linear operations. It
must reserve separate program storage for the grid, validate complete
spans against the other allocations and supply whole cells. The linear
planner alone uses only its three slots. The diagnostic and compositor
share the batch encoder for single and mixed dispatches.
`batch::encode` packs the
plan into caller storage with one preamble and a trailing type-3 NOP
to pad the IB to a 256-byte multiple within the 20-bit dword limit.
Only submit the returned nonempty prefix, with
resident code and data independent of command storage. Use one
kernel acquire before the IB and one release and fence after it.
Between dispatches on either supported MEC, EVENT_WRITE requests
CS_PARTIAL_FLUSH (index 4 with offload) before ACQUIRE_MEM invalidates
vector L0 and L1 across the full range. The global loads and stores
share L2. See AMD PAL's `gfx9CmdUtil.cpp` (BuildNonSampleEventWrite)
and the Linux amdgpu `nvd.h` GCR fields. The planner and encoder do
not authorize client memory or present a frame.

## Output ownership

`frames::Frames` models two private scanout slots and at most one GPU
submission or flip in flight. It holds no kernel handles. Keep one
instance per session, with the display thread serializing transitions.
The submitter pins the inputs, commands and selected slot through
retirement. Each job has a unique serial in addition to the device
fence, which can repeat across contexts. Deliver a poll only with
the job that was actually queried. KMS completion must likewise match
the job associated with that commit.

A busy poll leaves the job pending. Missing a deadline permanently
disqualifies that job for presentation. Use the separate CPU chain
until the late fence signals. A late completion only retires storage.
The public status strip alone may be the last opaque copy from private
CPU staging in a job with no client objects or fences. All other trusted
drawing stays on CPU. Only the callback for a timely signalled job may
finish CPU drawing on the slot and queue it. A refused flip leaves the
front unchanged.
A definite refusal before submission also permits retry. A queued
flip holds both slots until completion or a blocking recovery modeset.
Even CPU fallback must respect KMS serialization. Call `cpu_presented`
only after confirmed displacement onto independent CPU storage by
a blocking modeset or a matching primary flip. A cursor-only commit
never displaces the primary. Only an idle, healthy output can supply
its front slot for cursor-only recovery. The caller serializes that
commit with submissions and checks the slot again before restoration.

Reset status takes precedence over a fence signal. Any reset requires
a whole repaint. After an innocent reset, retain even a submission
without a returned fence until retirement. Use the latest recovery
token to confirm retirement and CPU displacement via `retired_onto_cpu`,
then confirm context and resource recreation via `rebuilt`. A guilty
reset or ambiguous submission, wait or flip disables GPU use for the
session. Disable on failed recovery too. Retain uncertain resources on
the device file. This recovery sequence is exercised on the host.
The live path conservatively disables compute for the session after
any reset. The diagnostic uses a separate offscreen object.

## Offscreen diagnostic

The compositor supplies a duplicate of its authenticated primary
descriptor on standard input once per session. Before device access
the helper arms a parent death signal with prctl and confirms its
supervisor is alive through the stdout pipe. The diagnostic borrows
it, checks the node, driver, compute ring, alignments and discovered
IP, then creates a normal-priority context and one 13,225,984-byte GTT object.
The [Linux boundary](../unsafe/td-gpu.md) owns the nine DRM requests,
the syscall instruction and transfers through the GEM mapping.

Map six contiguous GPU ranges starting at 4 GiB without replacement.
Four 4 KiB pages hold code, commands and the small scene's input and
output. Then come 1200 read-only source pages and 2025 read-write output
pages for the desktop scene. Both the
shader and indirect buffer pages require GPU read and execute access.
The command processor fetches the indirect buffer as instructions.
Only the two output ranges are GPU-writable. All pixel data is
non-executable. Each program
has its own 256-byte slot padded with S_CODE_END. Four 256-byte IBs
and two 768-byte IBs each end with a type 3 NOP. Every IB starts by restoring compute
resource limits, all eight static thread masks, scratch ring size,
dispatch interleave and user accumulators to their reset values.
This keeps scheduling independent of prior users of the shared queue.
Pass the object
in the residency list and set EMIT_MEM_SYNC for the kernel's acquire
before the IB. The kernel emits the release and fence. Submit one pass
at a time to compute ring zero. Poll its exact sequence for up to a
second. Check QUERY_STATE2 before dispatch, on each poll and after
readback. Any flags, error, timeout or mismatch end the test.

Fill 65 by 4 pixels, copy an XRGB layer, then blend a different
ARGB layer over it. Source and destination rows contain 72 and 80
words respectively. Compare all six ranges against a scalar CPU
reference after each initial pass, including the right edge, unused rows,
input, code and commands. The fourth submission uses one batch for a
1920×1080 fill, two placements of a 1280×720 opaque image and an
overlapping 640×480 translucent popup. Clipping one placement at the
left edge leaves 799 pixels and a partial final wave. Both that window
and the popup extend below the output. Move the popup from x=1103 to
x=769 in a fifth pass, repainting only the 974×449 visible union.
Generate and compare the large ranges word by word.

After these checks, alternate 120 full repaints and 120 moves in
that order with one submission in flight and no intervening readback.
Verify all ranges after the last move and again after one final full
repaint. Then interpret the existing read-only video pattern as
an atlas, table and index words. Render 191 × 51 cells of 10 × 21
pixels into the upper left of that desktop. Check the complete result,
including the ten right columns and nine bottom rows retained from
the desktop. Repeat the grid 120 times without changing the inputs,
then verify it again. Only the endpoints have pixel checks during
repeat tests. Every submission requires its own clean completion. Report
nearest-rank p50, p95, p99, maximum and count over one 60 Hz period
for each set of 120 samples. These are offscreen latencies with no
pacing, presentation or client work.
Each reported time runs from before submission to observing a clean
fence. It includes polling delay and excludes readback and comparison.

After final readback verification and successful release, log one
`TD-GPU-PM4` line per pass from the verified command page. Each line
contains the chip, pass name and entire indirect buffer in order,
eight lowercase hex digits per u32 including preamble and padding.
The line and newline fit together in one pipe write. Only the six
fixed-scene command ranges appear. This captures the submitted user
packets, excluding kernel-generated synchronization and queue state.
The host test `packet_records_cover_exactly_the_submitted_words` prints
the encoder's matching lines for each chip with `--nocapture`.

Only a successful run unmaps and releases
the object and frees the context. Failure can retain that single
allocation and context until the DRM file closes. Nothing in this
test is presented or reused for a display frame.
