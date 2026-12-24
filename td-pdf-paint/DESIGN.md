# td-pdf-paint

td's PDF painter: td-pdf's pages (td-pdf/DESIGN.md) painted into tiles
of pixels through td-coverage's rasterizer and stroker, and the view
that lays a document's pages out and says which tiles a viewport shows.
It is the library td-pdf-view's window is built on (td-pdf-view/
DESIGN.md), apart from it so that it links no window: `no_std` outside
its tests over td-alloc, td-coverage, td-font, td-math and td-pdf, none
of which links std. `examples/no_std.rs`, built in every test run with
a panic handler of its own, holds that: std linked anywhere in the
closure would clash with the handler (E0152). Built by hand at its
landing, not by a gate, it builds for `x86_64-unknown-none` against the
upstream target's `core` and `alloc` alone; there td-math takes its
software roots, which the host's pixel tests do not run.

## 1. Scope

The painter and the view open no file, start no thread, read no clock
and read nothing of the environment: the caller brings an open
`td_pdf::Document`, a page of it, the faces that stand in for fonts the
document does not embed, and its bounds (§3). Its float arithmetic is
td-math's. `tests/confinement.rs` holds the sources to naming no `std`
and the manifest to its five siblings, with td-ui in no part of its
lock. A page's display list (§4) is the caller's to keep.

## 2. The painter

`draw_tile(doc, request, effort, out)` paints `request.tile` of
`request.page` at `request.scale` pixels per point into `out`: premultiplied
blue, green, red and alpha bytes, rows from the top and no padding, which
is td-ui's `picture::Fitted` layout, so a window draws the tile as a
picture. The tile starts as the page's paper, opaque white, and the page
is played over it through `Document::draw_page`.

**The page's pixels.** `extent(page, scale)` is the page's size in pixels
as it is shown: its crop box at `/UserUnit` points to the unit, turned by
`/Rotate` (a quarter turn swaps its sides). `page_matrix(page, scale)`
maps default user space onto those pixels, y down from the top left of
the page as shown, the crop box's corner at the origin; a tile is the
part from its `left` and `top`, `width` by `height`.

**Coverage.** Each fill, stroke and clip is a path td-pdf hands over in
user space with its transform, mapped onto the tile and covered by
td-coverage's `Rasterizer` (`fill` by the path's rule; `stroke` by td-coverage's pen,
whose width, joins, caps, miter limit and dashes are the PDF line's in
user space). A line width of zero is a pen one pixel wide under the
map's mean stretch; a dash with a negative length, or one not finite
in f32 as td-coverage takes it, is a solid line. Each covered cell is painted
source-over in premultiplied eight-bit arithmetic at its coverage times
the clip's, a channel never past its alpha.

**Clips.** A clip is a mask of a byte a pixel over the tile: the path's
coverage within the clip it is pushed inside, back to the innermost
open group (below), so the top mask is always the whole intersection
there. Masks popped are kept for the next push, so a page's clips cost
the masks of its deepest nesting. A clip path td-coverage refuses (below) is
pushed as the clip it is within and counted skipped.

**Groups.** A transparency group is a layer of the tile's pixels,
transparent when it opens. What the group draws goes there within the
clips pushed inside it alone; the clips it was opened within are
applied once, when `end_group` composites the layer over the layer or
tile below at the group's alpha times their coverage, so a clip's
antialiased edge covers the group's result once and not each primitive
in it. Layers are kept for reuse as masks are; td-pdf opens at most
`MAX_GROUPS` at once. The group's box is not read: the form's box clip,
which td-pdf pushes inside the group, bounds it. A tile stopped (cancel)
drops a group open unpainted.

**Images.** An image covers the unit square under its transform, so its
edges are antialiased as a fill's are; each covered pixel takes the image
pixel nearest its centre, mapped back through the transform's inverse
(the image's top row along y = 1). Sampling is nearest-neighbour at every
scale, so an image shown much smaller than its pixels aliases. An image
whose transform has no inverse, or whose pixels are not width by height,
is skipped.

**Shadings.** An axial or radial shading covers its area (the clip, or a
path filled or stroked with it) and each covered pixel takes the colour
at its centre mapped back into shading space: along the axis, or on the
largest circle through it whose radius is not negative (ISO 32000-2
§8.7.4.5.3 and §8.7.4.5.4), between the two of td-pdf's evenly sampled
stops it falls between, and nothing before the start or past the end
that does not extend, nor where the axis or the position along it is
not finite. The circle is solved without subtracting near numbers, and
whether its cone's sides are parallel (the equation linear) is judged
relative to the shading's own size, so a shading reads alike at any
scale.

**Glyphs.** A glyph's outline is read through td-font's `sfnt` into an
`Outline` over `BudgetVec`s charged to the tile's
budget (td-font/DESIGN.md §1's `Grow`), so a refused charge is
`Error::Resources`. An embedded TrueType program (`GlyphSource::TrueType`)
is read with `Font::parse_program` and its glyph by id; a substitute
(`GlyphSource::Face`) by its character in the face standing for Sans,
Serif or Mono. Each contour becomes lines and quadratics, its implied
on-curve points made as TrueType has them, mapped from font units
through the glyph's em matrix into user space; it is then filled nonzero,
stroked and joined to the text clip as its render mode says. Clipping
text keeps its glyphs' outlines in the tile's pixels until
`push_text_clip` pushes them as one nonzero clip; where it read none
because its glyphs were skipped, not drawn, it pushes the clip it is
within, as a refused clip path does, rather than clip all away. A Type
3 glyph is played by td-pdf and only its text reaches the painter. A
program or glyph that does not read, or a character with no face or no
glyph in it, is skipped.

An embedded CFF program (`GlyphSource::Cff`) is read with td-font's
`Cff::parse` for each glyph, as a TrueType one is, and its glyph's
charstring run straight into the tile's path through a `cff::Sink`:
each move, line, cubic curve and close mapped from glyph space by the
glyph's `FontMatrix` (its Font DICT's then its Top DICT's, td-font's
`glyph_matrix`) and then the em matrix, so it holds no outline storage
of its own. A push the tile's budget refuses is `Error::Resources`; a
glyph refused partway is skipped, what it had handed over cleared. It
pays the 64 units a glyph read does and td-font's `READ_WORK` for
parsing the program and reading the glyph's DICTs, then a unit an
operator and
operand its charstring ran (td-font's `outline_counted`, subroutines
included, up to td-font's `MAX_OPERATIONS`) and a unit a segment it
pushed, read or not, and a unit more a segment of a glyph that reads.

**Faces.** `Faces::new(sans, serif, mono)` reads each face's bytes,
which the caller keeps, with td-font's `Font::parse`; on td they are
td-ui's pinned Noto Sans, Noto Serif and JetBrains Mono regular styles
(td-pdf/DESIGN.md §7). A face not given or not read stands in by Sans, and
with no Sans its glyphs are skipped. `Device::advance` is the face's
advance in ems, or half an em where there is none.

## 3. Bounds the caller owns

`Request` carries them:

- `budget`: everything the tile holds besides `out`, which the caller
  owns: td-pdf's interpreter storage and each content stream, decoded
  within `stream_limit` (td-pdf/DESIGN.md §2 and §6.1); the rasterizer's
  scratch, charged whole at its bound for the tile's width under
  `MAX_EDGES` (`Rasterizer::scratch_bound`) before anything is drawn; a
  mask of `width * height` bytes for each level of clip nesting reached;
  a layer of `width * height * 4` bytes for each group open at once; and
  a glyph's outline, its path and the text clip's outlines;
- `work`: the painter's units. Each fill, stroke or clip spends what
  td-coverage charges it (its segments, flattened lines, rows and cells), at
  most td-coverage's `DEFAULT_FILL_WORK` for one, and besides that each cell
  td-coverage reports, whatever the clip: one painted in a colour or written
  into a mask, two sampled from an image, four worked out in a
  shading. Pushing a clip pays a unit a pixel of the tile for clearing
  its mask, and opening a group two, for clearing its layer and for
  compositing it, so closing it cannot fail. td-coverage and the cells are
  each allowed all the tile has left, so one primitive spends at most
  twice that; their sum past it, or the cells' allowance running out,
  stops the tile, `Error::Pdf(td_pdf::Error::Work)`. A glyph read pays
  64 units before its outline (the program's directory read again and
  the glyph found), drawn or not, then a unit a point and a segment. A
  primitive past td-coverage's own allowance with the tile's left is skipped;
- `cancel`: read before every primitive, as td-pdf's `Effort` reads it,
  stopping the tile with `Error::Pdf(td_pdf::Error::Cancelled)`;
- the tile itself: neither side zero nor past `MAX_TILE_AXIS` (2048),
  `out` four bytes a pixel of it, and a scale finite, positive and at
  most `MAX_SCALE` (16 pixels a point), else `Error::Tile` before
  anything is read.

A fill, stroke or clip td-coverage refuses for its edges past `MAX_EDGES`
(2¹⁷), its own work, or a point past its range is skipped, counted in
`Drawn::skipped`, never the page; td-coverage may have reported part of a
refused fill or stroke, which stays painted. Scratch the allocator
refuses is `Error::Resources`. `Drawn::missing` is td-pdf's own
account of what the page met and did not draw.

What the painter does not charge: td-font's table directory, which
`Font::parse_program` reads again for each embedded glyph into a vector
of its own (td-font's recorded allocation debt), and the stack.

## 4. Display lists

`List::record` plays a page once into a `List`, the page's content as
its device met it: each call td-pdf makes, in order, its paths, dash
arrays, image pixels, glyphs' text and shading stops copied, every
byte charged to the list's budget, and td-pdf's `Missing` for the
page. `List::play` replays those calls into a caller's device,
including glyph advances and replacement-text continuations. The
viewer uses this to read text without decoding a painted page again.
The device can stop replay at any call. `draw_list` paints a tile from it as `draw_tile` paints it from
the document: the same pixels and the same `Drawn`, since td-pdf's
calls do not depend on the tile or the scale, and the painter's are
the same calls with the same values. A tile painted from a list reads
nothing of the document, so panning over a page and zooming it decode
its content, fonts and images once.

A glyph's embedded program is copied the first time one of its
glyphs is met and named by place after: td-pdf keeps each program it
reads in its page's font table until the page ends (td-pdf/DESIGN.md
§6.4), so one address and length name one program's bytes for the
whole play, and a list holds each program once however many glyphs it
draws. An advance a substitute face gives is the faces' own, as the
painter's is.

Recording charges td-pdf's interpreter and content streams to the
caller's scratch budget and td-pdf's `Effort`, as a tile does. A list
its budget refuses is none, not an error: what it had taken is let go
and the caller paints from the document. td-pdf's refusal, work or
cancel is the recording's error. Painting from a list charges the
painter's scratch to the request's budget and spends its work, as §3
has it; `stream_limit` is unused. A list's stores keep the room they
grew into, td-alloc's growth taking at most what the budget has left, so
a kept list may be charged up to about twice what it holds; there is
no shrinking it after the play.

## 5. The view

`view::Layout` holds each page's size in points as shown (`extent` at
scale one; a size not finite and positive is a point square, and a
side past `MAX_SIDE`, 10⁷ points, is held to it, so the document's
length in pixels stays well within what an `f64` and an `i64` hold)
and where it starts down the document; a page refused its storage
leaves the layout as it was. `view::View` is a viewport over it at a
zoom in the surface's pixels per point:

- Pages stack top to bottom with a gap of `GAP` (12) pixels times the
  surface's scale above, between and below them, each centred across a
  document as wide as the widest page and its two gaps, or the
  viewport if that is wider. A page's place and size are whole pixels.
- The zoom starts fitting the widest page across the viewport, and
  keeps fitting it as the viewport is resized (a viewport at the top
  of the document staying there), until it is stepped in
  or out by `ZOOM_STEP` (1.25); it stays within `MIN_ZOOM` (0.1) times
  the surface's scale and `MAX_SCALE`. A zoom keeps the point under the
  viewport's centre (`zoom_to`'s anchor) over the same point of the
  same page. A change of the surface's scale scales the zoom, held to
  its bounds at the new scale, and the scroll by as much.
- The viewport is held within the document. The page found under a
  height (the current page, the first shown) is found by a binary
  search over the pages' places, so a document of `MAX_PAGES` pages
  costs no walk of them.
- `tiles` gives each tile of each page shown that meets the viewport,
  top to bottom and left to right: `TILE` (512) pixels a side, a page's
  last column and row narrower, each named by its page, its column and
  row and the zoom's bits, so a tile of another zoom is another tile.

## 6. Tests

`tests/confinement.rs` pins the manifest to its five siblings, the lock
to its nine packages, and the sources to no `std`, `unsafe`, `#[path`,
`include`, `cfg_attr` or `extern`; and it pins `examples/no_std.rs`,
the no-std build above, so it cannot be dropped unnoticed.

`tests/paint.rs` writes its documents byte by byte and holds each
primitive to its pixels: a rectangle's place from the top left, a
partial edge's coverage, the four turns of `/Rotate`, a tile equal to its
part of the whole page under a turn and a scale, a crop box off the
origin at two points a unit under each turn, a stroke, a hairline
and a dash, nested and even-odd clips unwound by `Q`, a clip td-coverage
refuses keeping the clip it is within, a group composited
at its alpha and a group within a clip whose edge it meets once, a
translucent fill, an image's four quadrants and one under a flat
transform skipped, an axial shading within a clip, a radial one's
rings, a shading pattern
filling and stroking; an embedded TrueType square filled, stroked, and
clipping what follows as clipping text, quadratic contours all off the
curve and with an apex off it, a CFF square filled through its cubic
outline, the same pixels under a FontMatrix of half the default at
twice the size, a program that does not read skipped,
glyphs drawn and advanced by a substitute face standing in for Sans and
for Serif, and a face that does not read; a tile outside the bounds
refused, and a buffer not its size; on a page of every primitive,
budgets stepped up from 256
bytes short of it refused as `Resources`, through the rasterizer's
scratch and then every 64 bytes through the page's own charges, and
allowances of work stepped up from none as `Work`; every cell of a
shading, a clip's mask and a group's layer paid for; cancel; and three
hundred mutations painted or refused without a panic. `src/shade.rs`
holds the axial and radial colour functions to values worked by hand,
alike at a scale of 10⁻⁷, one and 10⁶, a cone whose sides are parallel
among them, the point where tangent circles touch taking the end, and
an axis or a circle past binary64 painting nothing. Clipping text
whose glyphs were skipped clips nothing away, and every glyph read is
paid for, drawn or not.

Every tile those tests paint through `paint_tile` is painted a second
time from its page's display list, recorded and then replayed with the
document let go, and held to the same pixels and the same `Drawn`; so
are the substitute faces' glyphs, advances and all. A program padded to
64 KiB and shown by 64 glyphs is held once; a list its budget refuses
is none, its budget whole again; a cancelled recording stops.

`tests/view.rs` holds the view to its layout: pages stacked with their
gaps and a narrower one centred, the width fitted at scale one and two
and kept once stepped, scrolling held within the document and past a
value not finite, a zoom keeping the point under its anchor and held to
its bounds, the tiles shown covering the viewport across a gap between
pages and no more, another zoom's tiles named apart, and a page found
among ten thousand; a turn from the page at the top undone by a turn
back among pages far shorter than the viewport; the width fitted at
the top staying there; a zoom held to its bound across a change of
scale, pages past any drawn held to `MAX_SIDE` and their tiles within
the viewport, and a layout whole however its storage was refused.
