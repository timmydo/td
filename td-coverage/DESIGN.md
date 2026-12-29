# td-coverage

td-coverage is a bounded `no_std` library over td-std, td-alloc,
td-font and td-math. The rasterizer and stroker turn outlines, paths
and pens into area coverage in a mask or a caller's `Spans`. The
outline face caches masks in a glyph atlas. The caller supplies font
bytes and paints the pixels. td-ui re-exports `coverage`, `stroke`,
`atlas` and `face` and tests the public paths against its golden masks,
fills, glyphs and stroke oracles. td-ui/DESIGN.md, “Outline faces and
the glyph atlas”, specifies fitting, fallback, shelf packing and resets.

## 1. The crate and its mounts

`atlas.rs`, `face.rs` and `coverage.rs` are also mounted by path by the compositor and the recipe
evaluator, which link std, as they mount td-font's `sfnt.rs`. Each names
only what its crate root gives it at fixed names, which each mounter
gives it too: `allocation` (td-alloc), `sfnt` and `style` from td-font, sibling modules and
`math`, the float arithmetic core lacks (`floor32`, `ceil32`,
`round32`, `sqrt32`, `floor`, `ceil`, `round`, `sqrt`, `hypot`).
The heap types come from td-std's `vec`, `sync` and `collections`. Here `math` is `math.rs`, over td-math (correctly rounded roots,
exact rounding); the mounters mount `std_math.rs`, the same functions by
std's methods. `tests/confinement.rs` holds the three mounts to those names
and `std_math.rs` to exactly the functions they take, and
`math.rs` to all of them. `stroke.rs` is td-coverage's alone and takes
its roots and `rem_euclid` from `math.rs` too.

`math.rs` gives each function as std's methods do. `floor32`, `ceil32`,
`round32`, `floor`, `ceil` and `round` are exact, and `sqrt` and `sqrt32`
correctly rounded, so they agree with std's to the bit. td-math's `hypot` is
scaled by the larger magnitude and classifies overflow at the binary64
rounding boundary. Infinities and NaN come out as std's. It rounds four
times (a divide, a square and add, a root, a multiply) where libm's
rounds once, so it lies within two units in the last place of std's
rather than on it: td-coverage's own fills and strokes (td-ui's, the
PDF painter's) may differ from a std build's at an exact threshold of
a curve's step count or a dash period,
while the compositor and the evaluator keep std's through
`std_math.rs`. Glyph masks take none of `hypot`, so the status bar's
pixels match. `rem_euclid` is std's, by `%`. `math.rs`'s tests hold the
exact functions to std's bits and `hypot` to two units, across zeros,
subnormals, the normal ends, infinities and NaN.

The crate builds for `x86_64-unknown-none` with the upstream target's
`core` and `alloc` alone, and `examples/no_std.rs`, built in every test
run with a panic handler of its own, holds its closure to that: std
linked anywhere in it would clash with the handler (E0152).

## 2. Coverage

`coverage` is also pure, and it turns an outline into an alpha mask. For
each pixel it accumulates the exact signed area of the outline's edges per
row, and flattens curves to within 1/32 of a pixel (a quadratic's chords
after n steps stray a quarter of its second difference over n squared,
and 128 steps hold the bound for any curve inside a mask). The fill is
nonzero: inside any winding a pixel is covered whole. An edge pixel two
overlapping contours share sums their areas and reads darker than their
union, as FreeType's smooth rasterizer does, and as there an outline the
font flags as overlapping is covered on a grid four times finer each
way, where each grid pixel clamps before the mask pixel averages them;
masks past 128 pixels on an axis stay unrefined. The Mono Regular and
Bold faces flag no glyph. The resulting mask is at most 512 pixels on an
axis and carries its bearing from the pen and the baseline. A refusal,
scratch the allocator refuses among them, leaves the caller's mask
untouched. A face asks for no mask past that axis: an outline that would
pass it at the face's scale is covered at the largest scale at which it
fits, scaled about the pen, so its ink stays inside what the outline
spans at full scale, inside its advance where the outline is and inside
`prose`'s reach (td-ui/DESIGN.md, "Sizes"). Both the rasterizer and the outline are
reused, so a steady state allocates nothing.
The coverage call takes the caller's reservation policy for the mask
and all rasterizer scratch, including stroke dots. Spare capacity costs
no attempt. The face and prose convenience paths use unlimited attempts.

One accumulator serves glyphs and fills. A glyph is covered in one band
of its whole grid, at most 514 by 512 cells, each edge added as it is
made: banding it in 16 rows gave the same bytes but cost a fifth more
at text sizes. A fill accumulates in bands of `BAND_ROWS` (16) rows, so
its accumulator is 16 rows of the region's width plus two spare columns,
whatever the height. It keeps its edges, at most `MAX_FILL_EDGES`
(2²⁰, 32 bytes each with their band indices, so 32 MiB), buckets them by
the band their first row is in, and runs the bands from the top, each
adding the edges carried from the band above and those starting in it.
A fill that made more is refused, `FillError::Edges`. A caller sets a
lower limit with `Rasterizer::with_edge_limit` (a limit above
`MAX_FILL_EDGES` is taken as it), and `scratch_bound(width)` is the most
the rasterizer's scratch then holds over regions at most that wide, at
its limit, each part at exactly the room its growth reaches: the edges
and a stroke's held dots, pushed one by one, at their bounds' next
powers of two; the two band indices at the limit each, both reserved
exactly (a band's growing set reserved once for every live edge, not
doubled as it grows); the band of cells, the rows touched, the row, a
stroke's column sums, and the bands' starts and a stroke's rises beside
a clip's right side over the tallest region.
One part grows at a time, holding its old room while it moves, so the
bound adds the most of those once: at 2¹⁶ edges, the half the edges'
last doubling leaves, 768 KiB. A
stroke's held dots are the rasterizer's, lent to each stroke, and
room for more than a quarter of 16384 is let go after it, so
`held_bytes` sees them. A painter charges that bound before it draws.
A test holds every part at its most to the byte: a stroke of
a quarter of a limit that is no power of two in held dots over the
tallest and widest region, within a clip short of its right side, then a fill of the limit's edges starting
band after band, all live to the bottom. The default stays
`MAX_FILL_EDGES`, so a rasterizer made with `new` refuses as before. A
fill that needed
room for more than 16384 lets that room go when it ends, so a
rasterizer holds at most about 1.1 MiB between fills of the widest
region: its 512 KiB accumulator, room for 16384 edges and their band
indices (512 KiB) and for 4096 held dots (64 KiB). The costliest
of the 2630 corpus fills below made 14,272 edges at 4096 pixels and
19,904 at 8192, about 1/73 and 1/53 of the bound.
An edge's x at a band's top row is computed from its endpoint as the
row above computed it, so an edge adds the same areas whichever band it
starts in. A finished cover leaves every cell it wrote zero, so the next
reuses the scratch at any width without clearing it; only an unfinished
one's (a refusal part way) are cleared again. td-ui's `tests/coverage_pins.rs`
pins a glyph's coverage byte for byte: hashes of 4096 seeded outlines'
masks and of td-font's `tests/fonts` glyphs at every size from 6 to
256 pixels per em, which a change to any glyph's coverage, placement or
refusal fails.

`fill` is the same accumulator over a path for td-page's SVG painter;
td-svg makes the drawing and draws nothing (td-svg/DESIGN.md §1). It
takes `Segment`s in their own units, an `Affine` to device pixels, a
`Rule`, the `Region` of device pixels it may report, a `Work` and a
`Spans` sink:

- Precision. Points are mapped and curves flattened in f64, and each
  line is clipped to the region in f64 before it becomes an f32 edge
  relative to the region's origin, so coordinates at 10⁹, far past the
  region, cost no accuracy. A mapped point more than 2¹⁰⁰ (about
  1.3·10³⁰) from the region's origin on either axis, or not finite,
  refuses the fill, `FillError::Size`: the clip multiplies two
  coordinate differences, which within the bound stay below 2²⁰², where
  points past about 10¹⁵⁴ would overflow f64. td-svg's points, at most
  5·10⁸ under transforms whose entries are at most 10⁹, map within about
  10¹⁸. Within the bound the clip is finite, not exact: far past 10¹⁵
  pixels a point's place is lost to f64's spacing, a few hundred pixels
  at 10¹⁸. Parts of a line above, below or right of the region are
  dropped; parts left of it are moved onto its left edge, where they still wind
  the cells right of them. A cubic whose control points miss the
  region's rows or lie right of it adds nothing; one left of it adds its
  chord, which closes a loop outside the region and so winds the same.
  One whose control points span more than four region diagonals is
  halved, at most 40 times, so each piece flattened is near the region's
  size. A quadratic is raised to the cubic it is.
- Clip rectangle. `fill_within` takes a `ClipRect` too, in device
  pixels at any fraction, and cuts each line to it in f64 as to the
  region, within the region: parts above or below it are dropped and
  parts left of it moved onto its left side, each keeping its rise.
  Parts right of it would wind the right side's cell by the share of it
  inside and every cell past it wholly, so they are kept as each row's
  rise beside that side (a float a row, a stroke's fine rows' 64 KiB at
  8192 pixels), not as edges: they count against neither the edge
  bound nor a row's span, though each is still charged as a line. Past
  the side a row then winds nothing, so after a row's last edge a solid
  run ends at the side and the side's cell is read alone; a run of at
  most 8 cells is reported in the row's span with that cell, one report
  where a narrow clip's row would make three. A cell the clip cuts, its
  share inside s, reads
  the fold of its mean winding over that part, times s:
  `fold(sum / s) · s`, as its sum would read a winding of 2 over half
  the cell as all of it (an even-odd hole as solid). So a cut cell is
  exact wherever its part inside winds alike, as a whole cell is where
  it does (see "Rules"), the shape's own edges on the rectangle's or
  within a pixel of them included; a share under 1/1024 reads none, and
  a cell wholly inside reads as with no clip to rounding (its edges
  were cut in f64 where the clip's sides cross them, so their f32 ends
  can differ in the last bit). Only the columns a side cuts take the
  share's fold, so a fill's row with no clip costs what it did. A cubic
  wholly right of it adds its chord there. Where the right side is at or
  past the region's, lines past the region are dropped as before, so a
  rectangle holding the region changes nothing, for a fill and for a
  stroke, which is then covered as with none, byte for byte and unit for
  unit; one of no area within it fills nothing; one not finite refuses,
  `FillError::Size`. `stroke_within` clips the outline's lines so on
  the fine cells, the rectangle scaled to them, each fine cell folded on
  its share alike; where pieces' edges cross in a fine cell it reads as
  an uncut one does (see "Rules"). Over 200 random clips a 3-wide
  mitered square read at most 1.9 levels off the area within each and
  two lines crossing 1.1, where folding the sum read 64 and 99. A
  stroke's clipped pixel row is charged 8 units more than its cells, for
  its cut cells' folds: a clip 2.25 pixels wide made each row cost about
  127 ns, 4.9 ns a unit before. `fill` and `stroke` are the same with
  none, and a glyph's cover takes none.
- Flattening. A cubic's chords stray at most 1/32 of a pixel: after n
  equal steps a chord strays 3/4 of the larger second difference over
  n², so n = √(24 m), at most 4096 for a piece.
- Rules. A cell's winding sum s covers `min(|s|, 1)` under `NonZero`;
  under `EvenOdd`, `|s|` modulo 2 folded about 1. Coverage is a byte,
  rounded, as a glyph's is. The sum is of signed areas within the cell,
  so, as in FreeType, a cell is exact only where its windings do not
  differ inside it: an even-odd wall thinner than a cell reads its
  winding's fold rather than its area, and a +1 and a −1 lobe in one
  cell cancel. A stroke's pieces overlap (see "Strokes"), so a stroke is
  covered on cells half a pixel each way (`MAX_FINE`, 2), each folded
  nonzero on its own and a pixel the mean of its four: where two pieces'
  edges cross one fine cell, it reads at most their overlap's area
  within it more than the exact area, so a pixel at most the overlap
  within such fine cells, where on whole cells it was all the overlap in
  the pixel. Where a turn's inner sides meet the pieces do not overlap
  there at all. On a ring of radius 10 and width 4, the inner edge reads
  +0.0054 on the mean and 0.022 at most off a 256-sample oracle (+0.079
  and 0.203 on whole cells); a hole of radius 2 in a ring of width 4 is
  1.6% short of its area (26%); holes of radius 1 in rings of width 4 to
  32 are 2 to 5% short (9 to 16% at 29a22cf06), of radius 2 under 2.1%
  and of 3 and 4 under 1.3%. A line traced out and back reads as once,
  128 (255 on whole cells), where its sides fall on fine rows' edges;
  where they fall inside a fine row both pieces cover that row's part of
  its cells, and a pixel row a side crosses reads up to a quarter of a
  pixel more (at 8.25, 128 and 255 where once reads 64 and 191). Four
  cells a pixel each way read +0.0065 and 0.042 on the ring, when two
  read +0.010 and 0.099, but cost 5.8 times the corpus's stroke time on
  whole cells; two cost 3.1 times at 4096 pixels and 3.4 at 8192. Stroke
  tests that turn compare within half a square pixel a shape, or one
  level a cell.
- Reports. Each row of the region an edge crosses is reported top to
  bottom as one `span` from its first to its last cell written, and,
  when the winding past that is not zero, one `solid` run to the
  region's right edge. Cells not reported are uncovered. A region is at
  most `MAX_BAND_WIDTH` (8192, the picture axis) on each axis, and a map
  that is not finite is refused, both `FillError::Size`.
- Cost. A fill charges its `Work` a unit per segment, per cubic piece
  and per line flattened, the rows and columns each clipped line crosses
  plus two, and the cells each reported row writes plus one. Spent, the
  fill is `FillError::Work` and its picture is refused whole, after part
  of it may have been reported. `DEFAULT_FILL_WORK`, one budget for a
  fill or a stroke, is 2²⁸, sixteen times a 4096-pixel square's cells.
  The costliest of 2630 fills over 650 icon-theme and diagram drawings
  spent 11.7 million fitted to 4096 pixels and 46.5 million at 8192,
  1/23 and 1/5.8 of it; the costliest stroke 1/7.3 and 1/1.8
  ("Strokes"). Its bound is time: a unit takes about a nanosecond in the
  corpus, and at most 4.9 ns in the hostile ops measured spending it
  all, so one op is refused within about 1.3 s. Those were a fill of 2²⁸
  segments zigzagging above the region (4.9 ns a unit, 1.32 s) or of
  cubics there (4.5 ns, 1.21 s), and the strokes under "Strokes" (at
  most 4.3 ns, 1.16 s). Ops whose edges reach the region at once (cubics
  looping left of it, a zigzag within a row, fine round dashes across
  it) were refused at `MAX_FILL_EDGES` within 50 ms; one whose edges
  reach it only after work spent off it is refused when they do, that
  work spent first. It is an op's budget, not a picture's: a painter
  drawing a picture's many fills and strokes keeps a budget across them,
  and an op's fixed cost (its region's row and accumulator) is not
  charged.
- A glyph's cost. Its mask axis and outline bounds hold a glyph to 8192
  points whose edges may each cross the whole mask, some 60 ms, so a
  glyph of an untrusted font is covered by `rasterize_within`, and looked
  up by `Face::glyph_within`, in a `Work`: 8 units a point, 8 for each
  row and column an edge crosses and two more, one a cell of its grid,
  and a lookup that misses the atlas 2048 (`MISS_WORK`, more than a parse
  takes, its cmap being bounded) and, for an outline refused,
  8192 more. Past it the glyph is refused with `OVERWORK`,
  `Error::Limit("coverage work")`, the `Work` is spent whole, so the
  glyphs after it are refused
  at once, and the face tries no fallback for it and records nothing: a
  later lookup given work covers it. A glyph costing just what is left is
  covered. `rasterize`, `glyph` and `glyph_with` are the same with no
  bound, for the pinned faces. `tests/work.rs` holds each cost and refusal.
  Only the library's page constructor supplies the CFF 1 callback.
  It charges td-font's `READ_WORK` before a parse, then counts Type 2
  operations and subdivision pieces even on refusal. A miss that
  exhausts the raster's work leaves no partial glyph in the atlas.
  The evaluator and compositor keep their existing TrueType-only
  constructors and never mount the interpreter.

## 3. Strokes

`Rasterizer::stroke` fills the shape a pen sweeps along a path through
`fill`'s accumulator, scratch, edge bound and release, on cells twice
as fine each way (see "Rules"). It takes the path's `Segment`s, the
`Affine`, a `Stroke` (`width`, `join`, `cap`, `miter_limit`, `dashes`
and `dash_offset`, in the path's units), the `Region`, a `Work` and a
`Spans` sink; td-page maps td-svg's `Stroke` onto it field for field.
It lives in `stroke.rs`, td-coverage's alone: td-compositor and
td-recipe-eval mount `coverage` without it, and the crate-visible
`cover`, its fine cells and the `Flattener` it draws through go unused
there.

- Outline. The outline is made in the path's units and each of its lines
  mapped and clipped as a fill's are, so under a map stretching one way
  more the pen is an ellipse in device pixels. Each segment adds its two
  sides a half width out; each turn its join on the outer side; each end
  of an open subpath or of a dash its cap. On the inner side of a turn
  the two sides meet h tan(θ/2) from the vertex, θ the turn and h the
  half width, and the two rectangles' overlap there, a kite, reaches h
  sin θ back along each as well. Where the larger is within both
  segments (within the dash there), the inner side runs through where
  they meet and the kite is taken out; otherwise it is two edges through
  the vertex, a pivot, and the kite is kept. Edge for edge that is a
  rectangle per segment and a wedge per join and cap, all wound alike,
  less the kites taken out, each within both its rectangles; filled
  `NonZero`, so where pieces overlap they wind twice and cover once. A
  point of a piece winds once for each rectangle, join and cap holding
  it, less once for each kite: on an open piece the kites holding a
  point link the rectangles holding it as a path's do, one fewer than
  they, so it winds at least once. A closed piece's last turn meets only
  where some other turn's kite stands clear of its own (their discs
  about the vertices, of radius h / cos(θ/2), apart), else pivots, so no
  point is in every kite.
- Curves. A curve is flattened by Wang's bound on its device points, in
  pixels, rounded up to a power of two and at most 4096 steps a piece;
  each step turns to the next by the pen swept round about the vertex:
  the outer side's arc and, where neither step's rectangle holds it (one
  does once it is h sin θ long, θ the turn, or h past a quarter turn,
  where the wedge reaches h along it), the wedge between the two inner
  sides. Past a quarter turn that is conservative: on a curve the step
  before a short one holds what it does not, and at hairline cusps the
  wedge over-reads the swept pen by up to 17 levels where h sin θ would
  not (92 of 160 cusps measured; 11 of 6000 random strokes, by 4 to 8).
  No stroke was found that h sin θ leaves a hole in, so no test pins
  the choice; it is kept because the winding proof needs it. Its
  stroke is so the pen's normals swept along the flattened curve and
  turned round on both sides at each vertex, whose
  sides are within the flattening's thirty-second of a pixel of the true
  stroke's at any width: where the curve is tighter than the half width,
  so its normals cross past its centre of curvature, the wedges hold
  what the normals sweep there, and at a cusp the pen turns about the
  point. Its ends turn round to its true end tangents, so its joins and
  caps are the curve's; the last step's rectangle still ends across its
  chord, so its corner reaches past a butt or square end by up to the
  half width times the angle between that chord and the tangent, read
  once (the step holds the turn's wedge); so does the first step's, and
  past a bevel's edge (a half width of 10 px at a 166° turn read 197
  against 39 in one cell). Where a curve's end tangent is
  the next segment's start, or within the tolerance of it (h F (1 − cos
  θ) at most a thirty-second of a pixel, F the map's stretch below: the
  arc or a miter's tip between them at most so far out), the last step
  turns to the next segment's first in one, as a step within a curve
  does, so a smooth junction's inner sides meet as a step's do; a line
  turned back within it toward the last step turns from that step in
  one corner too. A closed piece's first turn, from its first direction
  to its first step's, waits for its end to be turned likewise, whatever
  the piece starts with; and where a closing join within the tolerance
  is let go, the piece still turns to its first direction before it
  ends, since its first rectangle starts along that, not along the
  tangent the let-go join came from, and an outline left open by the
  difference reads along the row to the region's edge. A closed piece
  that starts with a line and closes into it from a curve pivots there
  instead, its closing turn having nothing ahead: under a rotation such
  a junction reads up to 27 levels over in a cell (a rounded rectangle
  begun at a corner, r 8, width 15), within the fine-cell rule, where
  one begun mid-side is within 4 of the true stroke. Offsetting the
  curve itself is not attempted.
- Joins. At a vertex of the path SVG 2's join (painting §13.5.7): a
  miter "If 1 / sin(θ / 2) ≤ stroke-miterlimit", θ the angle between the
  two segments, else the bevel; a round join the arc between the two
  sides. A reversal is beveled under `Miter`; segments in line add
  nothing. Arcs, here and in caps, are chords straying at most a
  thirty-second of a pixel, under the map's greatest stretch (taken as
  its Frobenius norm, at most √2 times more), as is the tolerance a
  smooth junction is joined within.
- Caps. `Butt` adds nothing past the end, `Square` half a width,
  `Round` a half disc. "Any other type of zero-length subpath, such as
  'M 10,10 L 10,10' or 'M 30,30 Z' will also not be stroked if the
  stroke-linecap property has a value of butt" (§13.5.1, note); under
  round "the stroke for that subpath consists solely of a full circle
  centered at the subpath's point", and under square "a square with side
  length equal to the stroke width, centered at the subpath's point, and
  oriented such that two of its sides are parallel to the effective
  tangent at that subpath's point" (§13.5.4). That tangent is the
  direction at the end of the closest segment before it; with none, at
  the start of the closest one after it; the x axis for a path of no
  length (paths §9.4). A moveto alone draws nothing: "any subpath
  consisting of a moveto but no following line drawing command will not
  be stroked" (§13.5.1, note).
- Dashes. As SVG 2's dash positions (§13.5.7): an odd count "is repeated
  to yield an even number of values"; a negative offset is the sum less
  it, then the offset is taken modulo the sum; "The dashing pattern is
  reset and begins again at the start of each subpath"; and "If all of
  the values in the list are zero, then the stroke is rendered as a
  solid line without any dashing" (those three, §13.5.6). Each dash is
  capped at both ends and joined within; a dash of no length is a dot
  under round and square caps. An offset exactly at a dash's end starts
  each subpath with that dash at no length, the first entry "whose
  running sum reaches it", so a dot there; a dash beginning exactly at
  an open subpath's end is one too. A dash ending exactly at a vertex
  ends there, capped, without the join; one beginning there starts
  along the next segment. On a curve the pattern runs along the
  flattened curve, so its phase drifts from the curve's by up to about
  a tenth of a pixel over a tight one, and a dash's caps there are
  across the chord of the step it falls in, not the curve's normal. The
  positions and the ideal stroke shape have no case for a closed subpath
  (applied to one undashed they would cap it, which paths §9.3.4's join
  of "the end of the final segment of the subpath" with "the start of
  the initial segment" rules out), so td does as cairo does: a closed
  subpath in a dash at both its start and its end joins that last dash
  to the first across the start, uncapped. Skia's dasher, as its source
  is remembered, does the same, appending the first dash to the last
  without a moveto.
- Fine patterns (a deviation). A pattern whose sum, under the map's
  greatest stretch (its larger singular value, so a quarter pixel along
  the way it is longest), is under a quarter of a pixel is drawn as the
  solid stroke at the coverage its dashes average: their share of the
  sum, each lengthened by its two caps (a square's width, a round's π/4
  of it), at most 1. SVG draws each dash; at that scale their coverage
  is that average, and cutting them would cost a unit each and sum
  thousands of overlapping caps' edges in f32, which left residues past
  the pen (at width 30 under square caps, [10⁻⁴, 10⁻⁴] read above 2 in
  406 cells past it). A pattern under square caps whose every gap is
  under the width is solid too at any scale, its caps closing the gaps;
  td does not yet draw it so.
- Culling. What the stroke puts in place of a part outside the region
  stays outside it: within √2 half widths under the map's stretch, a
  square cap's corner, and a pixel. An arc piece whose triangle of ends
  and tangents misses the region is its chord; a curve piece whose
  control points, so grown, miss it is its chord, turned to and from as
  its steps would be. A curve piece with more steps than 4096, or far
  larger than the region, is halved, each half taking half its steps,
  so its points and turns are its whole's whatever the region: a
  stroke drawn whole and in tiles is the same within two levels. A
  dashed line has its dashes cut only along the part within the grown
  region (Liang and Barsky's clip); past the rest the pattern moves in a
  step, modulo its sum, the line drawn solid there and its dashes' ends
  moved to the region's side. A dashed curve outside it moves the
  pattern by its flattened length. Dashes far off the region so cost
  nothing, and a pen of 10⁹ about a hundred units.
- Bounds. A width, limit, offset or dash that is not finite, a negative
  width or dash, a limit below 1, or a point not finite refuses the
  stroke, `FillError::Size`, as do the fill's region, map and point
  bounds; a width of 0 draws nothing. A stroke is bounded by the
  rasterizer's edge limit (`MAX_FILL_EDGES` unless its caller set
  less) and its arcs by 48 halvings, past which a piece of
  under 2⁻⁵⁰ of a turn is its chord. It holds at most a quarter of
  the edge limit in square dots waiting for a direction, 16 bytes each
  (4 MiB at `MAX_FILL_EDGES`), and is refused `FillError::Edges` at one
  more: placed in the
  region, each is a square of six edges, so as many would pass the edge
  bound. Its accumulator is 8 fine rows of twice the region's width, a
  fill's 16 rows' cells; it adds a float a column for the pixels' sums
  (32 KiB at 8192) and a band bucket per 4 pixel rows.
- Cost. A stroke charges its `Work` 8 units per edge it makes, whether
  or not it reaches the region (making, keeping and sweeping one costs
  about as much as eight cells resolved), 3 per segment, a unit per
  turn, 10 per curve's set-up (its tangents, device points and steps), 2
  per curve piece, a unit per flattened step, 3 per arc piece, a unit
  per dashed line clipped and per step of the dash pattern, 3 for a
  pattern wrapped past a skipped length in its exact remainder, the
  steps of a culled dashed curve's length, a unit per square dot held
  until a segment gives it a direction, and a fill's charges for each
  line and for each fine row and pixel row reported. Lengths are summed
  as square roots of squares, not `hypot` (the path's points are f32s,
  so the squares stay finite), and a culled curve's length by forward
  differences: `hypot` cost a stroke of short segments several times
  more. A unit is a nanosecond or so: the 481 corpus strokes below spent
  1.0 ns a unit and 0.95 at 4096 pixels and 8192. The costliest hostile
  strokes per unit measured spending the whole budget
  (td-ui's `tests/stroke_oracle/time_probe.rs`) were four segments under a pen
  of 10¹⁵⁰ whose cubic is halved through the region (4.2 ns a unit, 1.13
  s), quadratics and cubics above the region in a gap of the pattern
  (3.3 and 2.9 ns), lines there (3.4, along its rows 3.7), subpaths of a
  moveto and a close (2.4), movetos alone (2.1), culled dashed cubics
  (2.0) and dashed cubics above it (1.8); hairline dots 0.26 pixels
  apart on lines 8192 long just past the margin (3.7 along the region's
  row, 3.5 down its column, 0.98 s; 5.0 to 5.5 ns and 1.46 s while the
  wrap was a unit); and zigzags above it (1.6 ns mitered, 1.7 round),
  round dashes 0.26 pixels apart within its margin (1.9) and a wide
  pen's dashes along its margin (1.3 butt, 2.0 round). The same
  hairline dots on lines 10⁹ long ran 4.3 ns (1.16 s), and from 10²² to
  10²⁹ long 4.1, for the remainder's cost. The worst measured are so
  the four segments and those dots, 4.2 to 4.3 ns a unit, about 1.2 s. Dashes along a wide
  pen's margin can still be refused for their work, `FillError::Work`.
  It shares `DEFAULT_FILL_WORK`: the costliest of the 481 strokes over
  the 650 corpus drawings spent 37 million at 4096 pixels (p99 5.0
  million), 1/7.3 of it, and 148 million at 8192 (p99 20 million),
  1/1.8. The most edges one made was 2558 and 5118.
