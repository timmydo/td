# Linux render-node images

The [td-gpu encoder](../td-gpu/DESIGN.md#client-rendering) owns
the programs, geometry, address layout and exact grid format. This
library owns [Linux device access](../unsafe/td-gpu.md) on x86-64.
It has no Wayland connection and grants no device permissions.
An application on another distribution uses that host's permissions.

## Application contract

Open one `RenderNode` per reusable image. Require a canonical render
path, the matching DRM character device, amdgpu, a compatible compute
ring and a qualified chip. Only gfx1103 is admitted for applications.
`discover` tries the canonical local render paths in ascending minor
order (128 through 191) and returns the first qualified device.
`reopen` accepts only a render device number on DRM major 226 and
performs the same path, identity and chip checks for each new image.
Match `device()` against compositor feedback before allocating images.
A primary device number is usable only when the caller has independently
matched it to that same GPU. Require explicit linear XRGB8888 support.

`RenderNode::render` takes a checked layout and a complete glyph grid
or a [mixed text frame](../td-gpu/DESIGN.md#mixed-text-and-graphics).
The latter always uses whole redraws and resolves coverage in a single
dispatch. The client retains the original pixels until submission so
it can resolve the same colors on the CPU if needed.
It consumes the private file, creates one normal-priority context and
three GTT objects, and zeros the entire output. Encode commands locally.
Never take code, addresses, handles, descriptors or command lengths from
the application. Export only the completed output with close-on-exec.
The image starts at offset zero and its byte pitch and padded byte length
come from `layout().output()`. Keep the surface with its imported
Wayland buffer. Import the borrowed image descriptor once per slot.

Wait for compositor release before calling `Surface::redraw`. A frame
callback alone does not return ownership. A redraw consumes the surface,
replaces the commands and returns the same image only after its fence
and a clean context check. The caller may supply the exact previous
input for this image. Compare complete CPU encodings in 1024-byte blocks,
one terminal glyph mask per block. Write every differing block including
any short final block. Unchanged input and zero page padding remain in
the private read-only GPU input. Without a matching history, replace
the complete input. This decision is independent of output damage.
Supply a pixel band to
repaint only the intersecting cell rows when the rest of this image
already matches the grid. Otherwise submit a full frame. Application fence
polling has a 16 ms budget. This cannot bound a blocking system call.
Any failure returns no surface. Close the private file and let the kernel
retire its resources without further submissions. Discard any associated
Wayland slot and fall back to shared memory. Use a fresh image after a
resize or cell-size change. Dropping a surface closes its files. Other
holders of the exported image can retain its contents.

A caller can keep one `MixedImage` per import slot for mixed frames.
The caller supplies the discovered device, checks compositor feedback
and decides when the slot is released. A fresh slot opens a private
file on that device. An existing slot requires the same device and
extent and uses the same export for every successful redraw. A mismatch
or a failed redraw empties the slot. Retire its import on failure.

## Diagnostics

The standalone `td-gpu-selftest` wrapper calls `diagnostic()`. Only
this entry uses the fixed-scene tests, the inherited primary card and
the supervisor handshake. The [card test](../td-gpu/DESIGN.md#offscreen-diagnostic)
and [client test](../td-gpu/DESIGN.md#render-node-diagnostic) cover
both supported chips so a new device can be qualified offline. The
client test shares the application driver, allows a longer fence wait
and verifies readback before and after export. Its second render file
imports the same image once with PRIME_FD_TO_HANDLE. The GPU reads
that object through a read-only mapping and writes a private copy.
Only the diagnostic's own completed export is eligible. No peer can
supply a descriptor or hold the image during reuse. Invert and restore
the palette using sparse input writes and verify changes through the
same mapping across redraw and producer teardown.

Use the byte-preserving snapshot program for the import. The linear
plan takes a page-sized allocation or a multiple of one, up to 32 MiB.
Require a word-aligned plane offset and pitch, at most 8192 pixels
on either axis and the entire last visible row within the allocation.
The read-only binding starts at offset zero. Advance only the shader's
source address. Give the private copy its own 256-byte-aligned pitch,
with the same allocation limit and a guard page between objects.
The diagnostic supplies its own fixed image at offset zero. The host
model also checks offset planes with nonzero alpha and unequal pitches.

## Copy helper

`Snapshotter` is a disposable consumer for td-dmabuf-copy. Open and
probe a dedicated gfx1103 render file before accepting a client plane.
Keep one private context and code page. Require the same linear plan
as the diagnostic with a packed destination pitch of four bytes per
pixel. The helper waits for the compositor's producer-fence check and
supplies the measured plane size. For a crop it advances the source
offset and narrows the dimensions, retaining the plane pitch and size.
Import once per job and retire the read-only binding and handle
before accepting another. No client object
reaches the display file. Never export a worker object.

For direct copies use a separate compositor-owned spare as the destination.
Bind it read/write on the worker at a guarded address distinct from the
producer. Check the output pitch, offset and last visible byte, reject
aliased handles, and unbind and close both imports after completion.
Drop a cached packed output before using its address for an import.
The worker never maps the spare on the CPU.

For packed copies reuse the output and its read-only CPU mapping while base and allocation
size agree. After a completed submission and clean context query, write
the visible bytes to the supplied memfd at offset zero in one call.
Allow up to 750 ms for fence polling inside the parent's one-second
request deadline. Any error consumes the worker. Report uncertain
retirement from dispatch after the initial context check through completion
and a clean context query. Killing the process alone cannot establish
that a client plane is reusable. See [the syscall contract](../unsafe/td-gpu.md).
