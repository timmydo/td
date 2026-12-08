# td-pdf-view

td's PDF viewer: td-pdf's pages (td-pdf/DESIGN.md) painted through
td-ui's coverage rasterizer and shown in a td-ui window. This document
states what is built: the painter, a library that paints one tile of
one page into pixels the caller holds; the view, a library that lays a
document's pages out and says which tiles a viewport shows; and the
program, `td-pdf-view FILE`, run on a host. A page cache of display
lists, the routes from td-mail and td-web, the program on td, find
and links are the roadmap's (td-pdf/DESIGN.md §8.4, §8.5 and §8.7)
until they land and state themselves here.

## 1. Scope

The library (the painter and the view) is `no_std` outside its tests
and opens no file, starts no thread, reads no clock and reads nothing
of the environment: its caller brings
an open `td_pdf::Document`, a page of it, the faces that stand in for
fonts the document does not embed, and its bounds (§3). The program
opens the one document it is named, or reads standard input, and
nothing else of its own: the pinned faces, its theme and the compositor
are td-ui's to find (`face_file`, `theme_file`, `wayland::endpoint`).
It runs no program and follows no link. `tests/confinement.rs` holds
the sources to that, the library naming no `std` and of td-ui only its
rasterizer, stroker and font reader, and the manifest to td-alloc,
td-pdf and td-ui, with td-test-compositor under test alone.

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
td-ui's `Rasterizer` (`fill` by the path's rule; `stroke` by td-ui's pen,
whose width, joins, caps, miter limit and dashes are the PDF line's in
user space). A line width of zero is a pen one pixel wide under the
map's mean stretch; a dash with a negative length, or one not finite
in f32 as td-ui takes it, is a solid line. Each covered cell is painted
source-over in premultiplied eight-bit arithmetic at its coverage times
the clip's, a channel never past its alpha.

**Clips.** A clip is a mask of a byte a pixel over the tile: the path's
coverage within the clip it is pushed inside, back to the innermost
open group (below), so the top mask is always the whole intersection
there. Masks popped are kept for the next push, so a page's clips cost
the masks of its deepest nesting. A clip path td-ui refuses (below) is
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

**Glyphs.** A glyph's outline is read through td-font (td-ui re-exports
it as `sfnt`) into an `Outline` over `BudgetVec`s charged to the tile's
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
  td-ui charges it (its segments, flattened lines, rows and cells), at
  most td-ui's `DEFAULT_FILL_WORK` for one, and besides that each cell
  td-ui reports, whatever the clip: one painted in a colour or written
  into a mask, two sampled from an image, four worked out in a
  shading. Pushing a clip pays a unit a pixel of the tile for clearing
  its mask, and opening a group two, for clearing its layer and for
  compositing it, so closing it cannot fail. td-ui and the cells are
  each allowed all the tile has left, so one primitive spends at most
  twice that; their sum past it, or the cells' allowance running out,
  stops the tile, `Error::Pdf(td_pdf::Error::Work)`. A glyph read pays
  64 units before its outline (the program's directory read again and
  the glyph found), drawn or not, then a unit a point and a segment. A
  primitive past td-ui's own allowance with the tile's left is skipped;
- `cancel`: read before every primitive, as td-pdf's `Effort` reads it,
  stopping the tile with `Error::Pdf(td_pdf::Error::Cancelled)`;
- the tile itself: neither side zero nor past `MAX_TILE_AXIS` (2048),
  `out` four bytes a pixel of it, and a scale finite, positive and at
  most `MAX_SCALE` (16 pixels a point), else `Error::Tile` before
  anything is read.

A fill, stroke or clip td-ui refuses for its edges past `MAX_EDGES`
(2¹⁷), its own work, or a point past its range is skipped, counted in
`Drawn::skipped`, never the page; td-ui may have reported part of a
refused fill or stroke, which stays painted. Scratch the allocator
refuses is `Error::Resources`. `Drawn::missing` is td-pdf's own
account of what the page met and did not draw.

What the painter does not charge: td-font's table directory, which
`Font::parse_program` reads again for each embedded glyph into a vector
of its own (td-font's recorded allocation debt), and the stack.

## 4. The view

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

## 5. The program

`td-pdf-view FILE`, or `-` for standard input, reads the document whole
into storage charged to the document's budget, refusing it past
td-pdf's `MAX_INPUT`, its room doubled as it fills but never past that;
hands it to the render thread and waits for it to open: a document
that does not open is refused on standard error, naming the file,
before any window. Then it connects to the compositor the environment
names and runs td-ui's widget window, with its pinned monospace face
for the window's own text.

**The render thread** owns the document's bytes and the `Document`
over them until the program ends. It opens the document and lays out
its pages within `OPEN_WORK` (2³² units of td-pdf's) and tells the
window. Once the window first asks for a tile, it reads td-ui's pinned
Noto Sans, Noto Serif and JetBrains Mono regular faces for unembedded
fonts, saying on standard error, once each, which it cannot find (and
for Serif and Mono, that Sans stands in), so a window that never opens
reads none. It paints one tile at a time; when the window lets it go,
it stops, its tile cancelled, and is joined. The window and it meet in
one mailbox under the window's budget (`BudgetShared`): a tile asked, a
tile done, and a cancel flag the tile's `Request` and `Effort` read.
Nothing queues: the window asks for a tile only once the one before is
done. A tile cancelled before the thread takes it up is refused before
anything is charged for it.

**The window** asks for the first tile shown that it does not hold, top
to bottom and left to right, after every move and every tile done, and
sets the cancel flag when the tile it asked is no longer shown, so a
scroll or zoom stops the work it made moot. A tile cancelled is
dropped and asked again if it is shown again; a tile refused otherwise
is said on standard error, naming its page, and kept as refused so it
is not asked for again at that zoom. Painted tiles are kept up to
`MAX_CACHED` (64), charged to the cache's budget as they are painted.
A tile is asked for only once there is room for it among the tiles not
shown now, the one shown least recently let go to make it: a tile in
view is never let go for another, and a viewport showing more tiles
than the cache holds has as many painted as it holds and asks for no
more, rather than painting and letting go in turn. A frame
is the window's chrome, each page shown as white paper, and each tile
held drawn over its page as a picture; a page whose tiles are still
being painted shows its paper. The title is the document's name and
`page N of M`, N the page under the viewport's middle, or `no pages`.

Keys, as td-ui's keymap spells them: the arrows and `h`, `j`, `k`, `l`
scroll a line (48 pixels at scale one); `PageDown` and space, and
`PageUp` and `Backspace`, a viewport less a line; `Home` and `g` go to
the top, `End` and `G` to the end; `n` and `p` (`C-PageDown`,
`C-PageUp`) to the top of the page after or before the one at the
viewport's top, so a turn back undoes a turn on; `+` and `=` (`C-+`,
`C-=`) zoom in, `-` (`C--`) out, `0`, `w` and `C-0` fit the width; `q`,
`Escape`, `C-q` and `C-w` quit. The wheel scrolls by lines, and a drag
the left button began pans. F1 shows these in td-ui's key list,
spelled as `td_ui::keys::check` requires, which a test holds.

**Memory**, each a budget of its own:

- the document's, 768 MiB: its bytes, at most 256 MiB, and its object
  store (td-pdf/DESIGN.md §2);
- each tile's, a fresh 192 MiB: td-pdf's interpreter and content
  streams decoded within a 16 MiB limit, reckoned at eight times it
  (td-pdf/DESIGN.md §2), and the painter's (§3);
- the cache's, 65 MiB: each tile's pixels, at most a mebibyte, charged
  as it is painted and returned when the window lets it go;
- the window's, 64 MiB: the layout (24 bytes a page), the title and
  the mailbox;
- uncharged: td-ui's window buffers, its pinned faces and their
  atlases, the three substitute faces' bytes as td-ui reads them, and
  the threads' stacks.

Work: 2³⁴ units of td-pdf's and 2³⁴ of the painter's for each tile.

Not yet: tiles of the zoom before are not scaled while a new zoom's
paint, so paper shows meanwhile; each tile plays its page's content
again, fonts and images included (the display-list cache is the
roadmap's); and what a page met and did not draw, and the primitives
the painter skipped, are not shown to the person.

## 6. Tests

`tests/paint.rs` writes its documents byte by byte and holds each
primitive to its pixels: a rectangle's place from the top left, a
partial edge's coverage, the four turns of `/Rotate`, a tile equal to its
part of the whole page under a turn and a scale, a crop box off the
origin at two points a unit under each turn, a stroke, a hairline
and a dash, nested and even-odd clips unwound by `Q`, a clip td-ui
refuses keeping the clip it is within, a group composited
at its alpha and a group within a clip whose edge it meets once, a
translucent fill, an image's four quadrants and one under a flat
transform skipped, an axial shading within a clip, a radial one's
rings, a shading pattern
filling and stroking; an embedded TrueType square filled, stroked, and
clipping what follows as clipping text, quadratic contours all off the
curve and with an apex off it, a program that does not read skipped,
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
the viewport, and a layout whole however its storage was refused. The
render thread's own tests ask it for a tile
and hold the picture to the page, cancel one and ask it again, and
refuse a document that does not open; the program's read holds a
document to its limit and its room to it, and its key list is spelled
as td-ui checks. `tests/control_process.rs` runs
the program under the real headless td-compositor
(`native-compositor-tests`): its toplevel maps, and its captured pixels
show the page's two colours where the view lays the page at the
window's size, and the window's chrome beside it.
