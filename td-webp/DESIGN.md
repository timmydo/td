# td-webp

Normative contract for the shared WebP and VP8 decoder. The crate is standalone,
`no_std` (`td-std/DESIGN.md`) and forbids unsafe code. It takes borrowed
bytes and returns owned pixels or a typed error; it opens no files,
creates no threads and reads no ambient state.

## API and coverage

`header(&[u8])` reads the RIFF header and first image or extended header,
returning bounded canvas dimensions. It requires the declared RIFF extent
to exist, but does not validate compressed pixels. `decode(admission, bytes)` returns
straight-alpha eight-bit RGBA, top-to-bottom rows without padding.

Decoding covers VP8 key-frame (lossy) and VP8L (lossless) pictures,
both simple RIFF and VP8X containers. Lossless decoding supports all four
reversible transforms, palette packing, color caches, spatial prefix
groups, literal pixels and overlapping backward references. Lossy decoding
supports the four VP8 versions, segmentation, one to eight coefficient
partitions, every key-frame prediction mode, inverse transforms and simple
or normal filtering. VP8 dimension scaling hints are ignored. WebP refuses
interframes and invisible pictures. Both APIs refuse reserved versions
and reserved key-frame color spaces.

## Raw VP8 video

`vp8_header(bytes)` reads bounded dimensions from a raw VP8 key frame.
`Vp8Decoder::default()` starts an empty stream. Supply one complete raw
VP8 packet per `decode(admission, bytes)` in decode order, starting at a
key frame. Container parsing, frame timing and playback are the caller's
responsibility. A displayed packet returns `Some(Rgba8)` with opaque
alpha and the same color conversion as lossy WebP. An invisible packet
returns `None` while still updating the stream. A new key frame resets
stream state and can change dimensions. A failed packet preserves
prediction state for retry. Resume at a key frame after a lost packet.

For direct output, `advance(admission, bytes)` performs the same packet
decode without allocating an RGBA image. It returns whether a picture
is displayed. When true, `yuv_row(row)` borrows the unpadded luma row
and two corresponding half-width chroma rows in Y, Cb, Cr order.
Chroma rounds up at odd edges. Out-of-range rows, invisible pictures
and any subsequent decode attempt invalidate access to that row or
picture.

`retain_display()` keeps the current planar display for redraw across
subsequent packet attempts, including invisible pictures, failed
packets and keyframes with different dimensions. `retained_yuv_row(row)`
borrows the same slices under the retained dimensions. Each call to
`retain_display()` replaces that selection or clears it if there is
no current planar display.

The decoder retains last, golden and alternate reference pictures as
indices into a five-slot pool. The current and retained displays can
share those slots. A new picture and its state become visible only
after successful reconstruction and output admission. Slots needed
by neither prediction nor either display are released immediately.
The stream carries segmentation, filter deltas
and entropy probabilities between frames according to refresh flags.
Inter prediction includes intra-coded blocks, neighboring and explicit
vectors, all four split partitions, border extension, chroma vector
averaging and six-tap or bilinear subpixel prediction.

For a shared motion vector, interpolation processes the entire luma or
chroma block. Each horizontal result rounds and clips to a byte before
vertical filtering. A bounded stack buffer holds at most 21 rows of
16 pixels, including the five tap rows beyond a luma macroblock.
Scalar tests cover all subpixel phases, block sizes and picture edges.
Skipped blocks clear coefficient contexts and ignore residual storage
left by earlier blocks. Boolean range normalization consumes at most
one byte per symbol, including the same final-byte check as serial
shifting. Every symbol still counts against the packet work limit.

## WebP containers and alpha

Lossy alpha can be raw or VP8L-compressed, with all four alpha filters.
Alpha preprocessing hints are not applied. Lossy color uses bounded integer
BT.601 YUV-to-RGB conversion with nearest chroma samples; chroma edges can
differ from viewers using interpolated chroma. Lossless RGBA is exact.

Animations return only the first ANMF image, placed at its declared offset
on a transparent logical canvas. ANIM must precede it. The background-color
hint is ignored; blending into transparent canvas retains source colors,
except fully transparent blended pixels become transparent black. The
no-blend flag preserves their hidden RGB. No later frame or animation tail
is parsed. The complete declared RIFF extent must still be present.

The RIFF extent bounds every chunk, including its zero-valued padding.
Coded dimensions must agree with the canvas or animation frame rectangle;
the rectangle must fit the canvas. A second still image, duplicate alpha,
alpha beside VP8L, nested animation or misplaced VP8X is refused. Unknown
chunks and metadata are skipped by length; ICC profiles and Exif orientation
are not applied. Bytes after the declared RIFF extent are ignored. The
compressed stream must produce the complete image; unused trailing
compressed bits are ignored.

## Bounds

- At most 64 MiB of supplied bytes, 16384 pixels per axis and 16 Mi pixels.
- At most 4096 RIFF chunks across the outer container and first frame,
  and 256 spatial prefix-code groups per lossless image.
- Four distinct transforms, one of each kind, with no transform recursion.
- Auxiliary images have neither transforms nor recursive entropy images.
- A lossless stream's shared 256 Mi work budget charges each decoded
  prefix symbol, copied pixel and inverse-transform pixel, and sixteen
  units per alphabet entry when reading a prefix code. A symbol takes at
  most fifteen input bits.
- A VP8 packet permits at most 256 Mi Boolean symbols across its header,
  macroblock modes and coefficient partitions. Prediction, transformation,
  filtering and conversion run fixed work per admitted macroblock/pixel.
  A separate compressed alpha stream has its own lossless work budget;
  there are at most two compressed streams in the returned frame.
- Prefix codes use sorted symbol lists, never exponential lookup tables.
  Code lengths must describe a full tree or the specified singleton.
- Color caches have at most 2048 entries; distances must reference already
  decoded pixels and lengths must fit the remaining output.

The caller's reservation policy admits every allocation, including alpha,
first-frame placement, VP8 reconstruction and VP8L auxiliary images.
A refused allocation returns `Error::Allocation`. Input and work bounds
retain their existing errors. Dimensions bound every pixel allocation,
including auxiliary images. At most two full image buffers coexist during
palette expansion, RGBA conversion or animation placement. Each predictor, color or entropy map has at most
`ceil(width / 4) * ceil(height / 4)` pixels (including rounding at thin
image edges). Prefix tables add less than 2 MiB at the group limit. WebP
working allocations stay below 145 MiB, excluding the caller's input.

Video applies the same input, dimension and symbol limits per packet.
At most three filtered reference pictures coexist with the current
reconstruction, each with one luma plane padded to 16-pixel multiples
and two half-size chroma planes. Each picture takes less than 25 MiB
under the dimension limits. Per-macroblock storage is released before
allocating the displayed RGBA output. Retaining a display keeps one
additional picture at most, without copying or allocating new storage.
Decoder allocations stay below 170 MiB without a retained display
or 195 MiB with one, excluding the caller's packet and returned frames.

The format references are Google's WebP RIFF container and lossless
bitstream specifications and RFC 6386 for VP8. Algorithm arithmetic uses explicit wrapping
bytes and checked slice access. Tests compare committed synthetic images
against independent libwebp RGBA, YUV and alpha output and exercise truncated containers,
entropy truncation, mutation, dimensions and allocation/work admission.

Allocation helpers use the sibling `td-alloc` implementation under its
reservation and error contract (`td-alloc/DESIGN.md`).
