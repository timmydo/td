# td-svg

## 1. Boundary

td-svg reads one SVG document into a `Drawing`: geometry in user units,
paints, clips and layers, ready to rasterize. It is a `no_std` library
(`td-std/DESIGN.md`) with path dependencies on td-alloc, td-css,
td-html and td-math, and no external dependency. It does not rasterize, decode
raster images, shape type, run scripts, animate, or fetch anything.
Rasterizing is td-coverage's, which td-ui re-exports
(`coverage::Rasterizer::fill`, td-coverage/DESIGN.md §2),
and td-svg-paint maps a drawing's ops onto it (td-page/DESIGN.md
§5). A test pins its dependency list and lock, so it can never reach
td-fetch-client, td-url, td-net or a crate that does.

td-math supplies square roots, trigonometry and rounding for paths,
bounds, transforms and viewport geometry. Arc conversion evaluates the
point and tangent together at each cubic endpoint.

Its references are [SVG 2][svg2] for the document structure, shapes, path
data (§9), painting (§13), paint servers (§14), viewports (§8) and
clipping ([CSS Masking 1][masking] §6), and [CSS Transforms 1][transforms]
for the `transform` attribute's syntax. It is an explicitly bounded subset
(§4), not a claim to implement SVG.

[svg2]: https://www.w3.org/TR/SVG2/
[masking]: https://www.w3.org/TR/css-masking-1/
[transforms]: https://www.w3.org/TR/css-transforms-1/

## 2. Entry

```text
td_svg::parse(markup: &str, memory: &Budget, options: Options)
    -> Result<Drawing, Error>
td_svg::parse_spent(markup: &str, memory: &Budget, options: Options)
    -> (Result<Drawing, Error>, u64)
```

`parse_spent` is `parse` with the work it spent (§7), read or refused,
so a caller holding several documents to one budget charges a refusal
what it cost, not all it lent.

The markup goes through td-html's tree builder under td-svg's limits
(§7). td-html's foreign-content rules do three things:
- they give `svg` and its descendants the SVG namespace;
- they give element and attribute names SVG's case (`linearGradient`,
  `viewBox`);
- they put `xlink:href` in the XLink attribute namespace.

td-html adjusts no other prefix, so `xml:href` and `xmlns:href` are
plain attributes by those names and are never an `href`. td-html never
expands an entity it does not know, so a DTD's entities cannot multiply
the input. The first SVG-namespace `svg` element in tree order is the
root; a document with none is `Error::NotSvg`. Parsing wraps td-html's
refusals in `Markup`.

`Options` has six fields:
- `labels` optionally supplies the 8 by 16 bitmap rows of printable
  ASCII in order, from space to tilde, most significant bit on the
  left. The default supplies none.
- `color`: the `color` property's value at the root, which
  `currentColor` resolves to. It is black for an `<img>` picture, and
  the element's own computed `color` for an inline `<svg>`
  (td-web/DESIGN.md §10, "Inline drawings"). Read as an image, the
  root's own `color` attribute, `style` and sheet rules cascade over it
  as over any inherited value. Inline (`image` false) the root's `color`
  is this and nothing of the root's re-resolves it, its referenced
  definitions' styles inheriting it alike: the page's cascade resolved
  it, so `svg { color: blue }` on the page beats `<svg color="red">`
  as a browser's does. td-page's cascade reads no presentation
  attribute, so the root's `color` attribute is not applied where no
  page rule sets `color` either, which a browser would apply, nor is a
  rule of the drawing's own `<style>`, which a browser applies to the
  page. So too the root's `display` and `visibility`: inline, the page
  laid it and paints it only when visible, so the root is drawn whatever
  its own `style`, `display` attribute or sheet says, where a page's
  `svg { display: block !important }` beats its `style="display:none"`.
  Its `opacity`, which td-page does not paint, is still its own.
- `environment`: the td-css `Environment` that `<style media>` is
  evaluated against (§5).
- `max_work`: the work bound (§7), `MAX_WORK` by default.
- `image`: the document is read as an image, an `<img>`'s or a CSS
  image's, not inline; it changes only `fit` (§3), whether the root's
  `color`, `display` and `visibility` are its own (`color` above), and
  whether its `width` and `height` size its viewport in a box
  (`object` below). False by default.
- `object`: the box the image is drawn into, in CSS px (CSS Images 3's
  concrete object size): its viewport, which a root with no viewBox is
  stretched to and its media queries are evaluated against (§3): td-web
  gives a picture's laid box as it paints it again there
  (td-web/DESIGN.md §10, "SVG pictures"). Inline, the box is the root's
  viewport whatever its `width` and `height`, which a browser takes
  only as the page's layout hints: a `100%` child is of the box. (A
  browser evaluates an inline `<svg>`'s `<style media>` against the
  window; td-svg against this box, as for an image.) None draws it at its natural
  size; a side not finite or negative is the default object size's, 300
  by 150, and one past the values' invariant is clamped to it.
  `Drawing::read_box` says whether a reading read its box beyond what
  `fit` does at any box: with no viewBox, an inline root, the box its
  viewport, or an image's whose width or height is not absolute, the
  size it is fitted as if it had taken from the box; or a `<style
  media>` evaluated against the box. A caller may draw one read at a
  box that did not at another box as read (td-picture's width-alone
  drawings). The promise holds between two readings at boxes: one read
  with no box read none, and may read otherwise at one.

Everything reading holds is charged to `memory`. On return only the
`Drawing` remains charged, and dropping it returns its charge. A budget
that runs out of bytes or reservation attempts gives `Error::Memory`.
On either refusal parsing releases all charges it acquired and returns
only the error. Only a complete drawing can be returned.

### Local object bounds

`object_bounds` takes a document, node ID, memory budget and optional
computed custom properties from the page. It reads one object directly
from a live td-html document. It returns a local `Rect` in user units
or none for an unsupported node, plus the work spent even on refusal.
It charges attribute reads as in §7 and each visited child, text byte
and parsed declaration, plus substitution work as in §7, with a
separate 131,072-unit ceiling per read. A host can first check
`label_uses_variables` with its own equal ceiling to avoid consulting
the page for literal sizes.

The subset covers rect, circle, ellipse and line with absolute lengths,
and a single horizontal run for text. It excludes transforms, stroke,
clipping and filters. Each Unicode scalar occupies half an em. The
baseline is 13/16 em from the top. ASCII whitespace collapses across
text nodes and nested tspan boundaries. Other subtrees are omitted.
The origin uses single absolute x, y, dx and dy. Text-anchor (start,
middle or end) and font-size come from the text element's attributes
and inline declarations. A size can use var() and its fallbacks. The
measurer and painter take these variables from the outer SVG box on
the page. The local color palette does not affect lengths. A unitless
nonzero size is accepted only in an attribute. The base and default
size is 16 user units.
This does not handle inherited styles, per-span positions, bidi or
shaping. Empty runs have the zero box. `label_font_size` reads just
the font size of a text element at the same work bound, independent
of the label's content.

## 3. The model

`Drawing` is a flat display list. Its types are the contract that
rasterizing (commit b) and painting (commit c) are written against.

**Values.** Every f32 a drawing holds is finite and within ±`MAX_VALUE`
(10⁹). The invariant is kept as follows:
- Coordinates and lengths are clamped to half of that where they are
  read: each parsed number, each percentage once resolved, and each path
  point and pen position. A size between two coordinates therefore stays
  within `MAX_VALUE`.
- An arc whose corrected radii pass the clamp is out of range and drawn
  as a line.
- A composed transform with an entry past `MAX_VALUE`, or one that is
  not finite or collapses the plane, is degenerate. Its subtree draws
  nothing.
- The same rules hold for a gradient transform (the gradient is then no
  paint server) and a clip transform (the clip then clips everything).
- Bounds mapped into another space are clamped again. A union of bounds
  is kept as its edges and made a `Rect` once, rounded outward and
  clamped, so it holds every part and its size stays within `MAX_VALUE`.
- Opacities and stop offsets are within 0 to 1.

A test checks every value of 300 fuzzed drawings.

**The viewport.** `viewport()` gives:
- the root's `width` and `height`, as absolute lengths in CSS px (none
  for a percentage, auto or an invalid value);
- its `viewBox`, none unless its width and height are positive;
- its `preserveAspectRatio`.

A root viewBox of zero width or height draws nothing. `fit(width,
height)` gives the map from the root's user space to a box of that size
at the origin. It fits the viewBox under SVG 2 §8.2's algorithm, and
gives none for a box of no size or a map past the invariant. The root is
not clipped: the consumer clips to its box.

With no viewBox, inline, the map is the identity: the content is drawn
at its own size in the box's corner. Read as an image (`Options::image`)
it is fitted as if the root had a viewBox `0 0 width height`, so that
one drawn at another size is scaled whole, not cropped or cornered:
- Drawn into a box (`Options::object`), the box is the image's
  viewport, as every engine has it (Blink's free `ComputeReplacedSize`
  in `length_utils.cc` reads `LayoutSVGRoot::GetContainerSize()`,
  Gecko's `SVGOuterSVGFrame::ComputeSize` the containing block's for
  the root of an image, WebKit the container size). The synthesized
  viewBox's width and height are each the root's absolute length, else
  its percentage's share of the box's side, else, missing, the box's
  side; and it is fitted with `preserveAspectRatio="none"`, the root's
  own ignored, so a root of 50% width is stretched across the whole
  box. This is what the engines do (Blink's
  `SVGSVGElement::CurrentViewBoxRect` and `CurrentPreserveAspectRatio`,
  Gecko's `ComputeSynthesizedViewBoxDimension` and
  `GetPreserveAspectRatioWithOverride`, WebKit's
  `synthesizedViewBoxForSVGImage`), not something SVG 2 or SVG
  Integration states.
- With no box, at its natural size, each missing or percentage side is
  `DEFAULT_OBJECT_SIZE`'s (300 by 150) and its own
  `preserveAspectRatio` applies; a picture painted so is unchanged by
  the box's rules.

A root with a viewBox keeps its own `preserveAspectRatio` either way. A
zero width or height draws nothing, as a zero viewBox does. Tests pin
both modes, each of the engines' cases, the default, and a zero side;
inline `<svg>` stays the identity.

The root's percentages resolve against the same size: its viewBox's,
else the synthesized one's, so a root of one given side and no viewBox
reads them as its synthesized viewBox has them (a test pins each axis).
Drawn into a box, its `<style media>` is evaluated against the box,
whatever the root says, as the engines size its view to it (Blink's
`svg_image.cc` resizes the view to the container, Gecko updates its
viewport bounds); with none, against its width and height, else its
viewBox's, else 300 by 150.

**The intrinsic size.** `intrinsic()` gives width, height and ratio for
layout. The ratio comes from the width and height when both are
positive, else from the viewBox. A ratio with no size is a valid answer,
and layout's default object size then applies. `attribute_length` reads
one `width` or `height` attribute as the root's is read for that size,
in CSS px, font-relative units at the initial font size, none for a
percentage, a negative or anything else: td-layout lays an inline
drawing's attributes by it, before the drawing is read.

**Ops.** `ops()` lists ops in paint order. `ops().len()` is at most
`MAX_OPS`. There are three kinds:
- `Shape` carries:
  - a path, a `Span` of `segments`;
  - its transform to the root's user space;
  - its bounds in its own user space;
  - an optional `Fill`: paint, rule and opacity;
  - an optional `Stroke`: paint, width, join, cap, miter limit, a `Span`
    of `dashes`, dash offset and opacity;
  - its opacity,
  - `clip`, a `Span` of `clip_uses`,
  - `target`, the inline pointer target described below.
- `Push { opacity, bounds }` starts a layer, which the following ops draw
  into. `bounds` holds everything drawn in it, strokes included, in the
  root's user space: each shape's bounds, grown by half its stroke width
  times its miter limit (or √2 for a square cap), then mapped and
  clamped.
- `Pop` composites that layer at its opacity.

Pushes and pops nest and balance, at most `MAX_LAYERS` deep.

**Segments.** `segments` are `Move`, `Line`, `Quad`, `Cubic` and
`Close`, in user units. Arcs and the basic shapes are already cubics.
A closed subpath of no length (`M5 5 Z`) is kept, for a round or square
cap to draw as a dot.

**Paint.** `Paint` is a `Color` (straight-alpha `Rgba`) or
`Gradient(index)`.

**Gradients.** `gradient(i)` gives:
- the geometry: linear (x1, y1, x2, y2) or radial (cx, cy, r, fx, fy,
  fr, with fr at most r);
- its units, its gradient transform and its spread;
- a `Span` of `stops`.

Each stop has an offset from 0 to 1, non-decreasing, and its color, with
`stop-opacity` already in its alpha. Every gradient has at least two
stops and some extent: a gradient of one stop, a linear one with x1 = x2
and y1 = y2, and a radial one with r = 0 are already the color of their
last stop. An object-bounding-box gradient maps the unit square to the
shape's `bounds`. A user-space gradient's percentages are already
resolved against the viewport of the shape it paints.

**Clips.** A shape is clipped by the intersection of every `ClipUse` in
its span, outermost first, at most `MAX_CLIP_NEST` of them. A shape
that needs more is not drawn, rather than drawn less clipped than it
is. A `ClipUse { clip, transform, bounds }` clips by `clip(clip)`, and
the clip's shapes are mapped to the root in this order, outermost
first:
1. `transform`: the user space of the element that names the clip;
2. the clip's own `transform` attribute, which maps the clip's
   coordinate system into that user space;
3. for `Units::ObjectBoundingBox`, the map of the unit square to
   `bounds`, that element's bounding box in that space: the clip's
   coordinate system (for `Units::UserSpaceOnUse`, `bounds` means
   nothing);
4. each clip shape's own transform, which includes a `use`'s.

`clipPathUnits` sets the coordinate system of the clip's contents (CSS
Masking 1 §6.1), and an element's `transform` maps the system it
establishes into the space it is in, so the bounding box is within the
clip's `transform`. Blink, Gecko, WebKit and resvg apply them so;
librsvg applies the `transform` within the box.

Each clip shape is filled by its `clip-rule`. Their union is a coverage
mask that the shape's coverage is multiplied by; a clip with no shapes
clips everything.

A nested `svg` or a used `symbol` clips its content to its viewport
unless its `overflow` is `visible` or `auto` (the UA sheet's `hidden` is
the default). The viewport clip is a `ClipUse` of one shared unit-square
clip, with the viewport rectangle as its `bounds`. A viewport clip
axis-aligned to one already in the chain is merged into it: the two
rectangles intersect into one, so nested viewports, as sprite sheets
nest them, take one place of `MAX_CLIP_NEST`. Viewports that do not
meet clip everything, and what they hold is not drawn.

**Spans are masks.** Equal clip spans are equal masks: shapes drawn
through the same clips one after another share one span, and a
rasterizer builds one mask per span, not per shape.

**What raster work the model bounds:**
- the segments drawn, a span drawn twice counted twice, are at most
  `MAX_SEGMENTS`;
- the clip segments rasterized, over every clip span written the
  segments of every clip in it, are at most `MAX_CLIP_WORK`;
- the ops are at most `MAX_OPS`;
- layers nest at most `MAX_LAYERS` deep and carry their content's bounds;
- every coordinate is within the invariant above.

Pixel area is the consumer's: it chooses the scale.

## 4. The walk and the subset

The walk starts at the root `svg`, under the identity transform and the
initial style. With no viewBox and no width and height, percentages are
of the box (`Options::object`, 300 by 150 with none). Each element's
style is computed (§5) before its children, and `display: none` skips
the element and everything below it.

What an element's markup says is read once, on its first visit, and kept
per node:
- its winning declarations;
- its transform;
- its length attributes, as given: a viewport's and a `use`'s x, y,
  width and height, the basic shapes', and a gradient's;
- what its kind reads besides: a viewport's `viewBox` and
  `preserveAspectRatio`, a `use`'s target, the child a `switch` draws, a
  gradient's units, spread, transform, `href` and whether it has stops,
  a `clipPath`'s units, a stop's offset;
- its geometry: for every viewport if it read no percentage, else for
  the size of each axis of the viewport it read (width, height, or both
  for the diagonal) last drawn in.

A later visit, as through a `use`, costs only resolving those against
its parent and viewport, a constant per length, and the ops it emits.
Gradients and clips are kept per node, and per size of each axis of the
viewport that reading one took a percentage of, so one relative only to
the height is one for every width; an index finds them (§7).

- `g` and `a` are groups.
- `switch` draws its first child that td-svg draws and that names no
  `requiredExtensions`, `requiredFeatures` or `systemLanguage`. It
  evaluates none of them.
- A nested `svg` maps its `viewBox` to its x, y, width and height, and
  clips to that viewport.
- `use` draws the element its `href` names, `href` before `xlink:href`.
  - Its `x` and `y` are a translation after its own transform, and the
    target is styled as the `use`'s child.
  - A used `symbol` or `svg` maps its viewBox to the `use`'s positive
    width and height, falling back to its own, then to 100%.
  - A width or height of zero disables rendering; a negative one is in
    error and falls back.
  - A `use` whose target is or holds one of its shadow-including
    ancestors is in error and skipped: itself or an ancestor, or a `use`
    it is drawn within. A branch past `MAX_USE_DEPTH` is not drawn.
- A nested `svg` or `symbol` of zero width or height, or a zero
  `viewBox` size, is not rendered. A negative size is in error and
  ignored.
- `path`, `rect`, `circle`, `ellipse`, `line`, `polyline` and `polygon`
  are shapes.
  - Lengths take CSS's absolute units; `em` and `rem` are 16 px and `ex`
    is 8 px.
  - A percentage is of the nearest viewport's width, its height, or its
    diagonal over √2.
  - A rect of no width or height is not rendered, nor is a circle or
    ellipse with a radius of zero or less.
  - A shape with `visibility: hidden`, or with neither fill nor stroke,
    draws nothing. Its geometry is not even read, unless a group's
    object bounding box needs it.
- With a label face, text draws one horizontal run as in §2. The
  caller supplies bitmap cells. Each maximal band of identical rows
  contributes one rectangle for each contiguous run of ink. The whole
  path takes the element's paint, opacity, clip and transform like a
  basic shape. It can be drawn through use, but cannot define a clip.
  Other scalars take the question mark cell. Runs past
  `MAX_LABEL_CELLS` draw nothing. At four runs per row a shape can
  thus reach at most 65,536
  rectangle edges before stroking.
- `defs`, `symbol`, `clipPath`, `linearGradient` and `radialGradient`
  draw only when referenced.
- Everything else draws nothing, nor do its descendants:
  - `text` without a label face, standalone `tspan` and `textPath`;
  - `image` and `foreignObject`;
  - `script`, and `style` as content;
  - `filter`, `mask`, `pattern` and `marker`;
  - the animation elements;
  - `title`, `desc` and `metadata`;
  - unknown elements.

Path data follows SVG 2's grammar, its error handling included: what
parsed before the first error is drawn, and the command it occurs in is
dropped.
- The data must begin with a moveto. Implicit repeats continue the
  command, and a moveto's repeats are linetos.
- A comma separates arguments, never commands: one before a command is
  an error.
- A point takes digits after it, so `1.` is an error.
- `S` and `T` reflect only the previous command's control point.
- After `Z`, the next command starts at the subpath's start.
- An arc follows SVG 2's appendix B.2.4: radii corrected, at most four
  cubics, a zero radius a line, and radii out of range a line.

Transform function names are case-sensitive. A malformed `transform` is
the identity, a trailing comma or an empty argument after a comma among
the errors. A malformed `viewBox` or `preserveAspectRatio` is absent.

Group opacity is exact. A group whose opacity is below 1 pushes a layer
while fewer than `MAX_LAYERS` are open. Deeper, its opacity multiplies
its shapes' instead, which is exact only where they do not overlap. A
layer that would hold nothing is not emitted. A shape with both a fill
and a stroke and an opacity below 1 is its own layer, since its stroke
overlaps its fill. With one paint, the opacity is simply the shape's. An
opacity of zero emits nothing.

A group's (or `use`'s) object-bounding-box clip is of its bounding box,
in its user space. That box is the union of all its descendants'
geometry, including geometry that paints nothing, carries its own clip
or is under an opacity of zero. `display: none` subtrees and those under
a degenerate transform are left out.

## 5. Styles

**Pointer targets.** The pass that indexes IDs also numbers the SVG
elements of inline markup from one, in allocation order, the root
included. Text and comments take no number. `Drawing::target_count`
is the number of those elements. Each shape names its element by that
number, or its outermost `use` when drawing a reference. A shape with
`pointer-events: none` has no target. An image numbers no elements and
has no targets. This information never changes the ink.

**Properties.** These are read: fill, fill-opacity, fill-rule, stroke,
stroke-width, stroke-opacity, stroke-linejoin, stroke-linecap,
stroke-miterlimit, stroke-dasharray, stroke-dashoffset, color,
visibility, pointer-events, clip-rule, opacity, display, overflow, stop-color,
stop-opacity and clip-path. Their initial values and inheritance are SVG
2's; opacity, display, overflow, the stop properties and clip-path are
not inherited. `pointer-events` supports `auto`, `visiblePainted` and
`none` on the shapes drawn. `overflow` is read only by an `svg` or
`symbol`. CSS
`transform` in a `style` is not read; the `transform` attribute is.

A percentage `stroke-width`, `stroke-dashoffset` or `stroke-dasharray`
is inherited as the percentage, and resolved against the viewport of the
shape it strokes.

**Cascade.** Declarations apply in cascade order, each later one
winning:
1. presentation attributes;
2. `<style>` rules' normal declarations, ordered by specificity, then
   source order;
3. the `style` attribute's normal declarations;
4. `<style>` rules' `!important` declarations, in the same order;
5. the `style` attribute's `!important` declarations.

A rule matched by several selectors applies once, at its last place.
`inherit`, `initial` and `unset` are honoured. An invalid value, such as
`display: bogus`, is ignored and leaves the property as it was. `color:
currentColor` is the parent's color.

For an inline drawing, `parse_spent_with_properties` can take the
computed custom properties of the root's page box. An image ignores
that map. In either case, custom declarations in a plain `:root` rule
of the drawing's own sheets supply its local palette. They follow
importance and source order, with cycles and fallbacks resolved by
td-css. Even with no palette or page map, references can use their
fallbacks. The palette stays in this drawing. No other selector or
individual element sets variables inside a drawing.

`color`, `fill`, `stroke` and `stop-color` may use `var()` alone
or within a color function such as `color-mix()`. A substituted
value must be a color, including `currentColor`, or for a paint
`none`. A reference cannot supply a paint server.

**Sheets.** Each text child of each SVG `<style>` is one sheet, parsed
by td-css's syntax, when two conditions hold:
- its `type` is absent or `text/css`, read without regard to ASCII case
  or surrounding spaces;
- its `media` is absent or matches.

`media` is evaluated by td-css (`media_matches_with_budget`) against
`Options::environment`. That defaults to a light screen whose size is
the `object` box when given, the box the drawing is laid in, and else
the root's intrinsic size: its width and height, else its viewBox's,
else 300 by 150; either clamped to td-css's `MAX_ABSOLUTE_VALUE`. A media list
td-css refuses for one of its bounds matches nothing; one it had not the
memory for refuses the document for memory.

**Rules.** Each rule's declarations are read once. Only qualified rules
apply: an at-rule, `@import` and `@media` among them, is dropped.
Selector lists are split at commas. Each part is a compound: a type or
`*`, at most one `#id`, and at most four `.class`es. A part with any
other selector (combinators, attributes, pseudo-classes) matches
nothing, and the list's other parts still apply. Selectors are indexed
by id, first class, type or none, and an element tries only those under
its own keys, each at most once. Colors are td-css's
(`td_css::values::color_value`).

**Paint.** A paint is `none`, a color, `currentColor`, or `url(#id)` with
an optional fallback color. The paint server is taken as follows:
- A reference to an element that is no gradient takes the fallback,
  else none. So does a URL that is not `#id`.
- A gradient's `href` chain is followed to at most `MAX_GRADIENT_CHAIN`
  links, a loop's links among them, and the gradient paints with what it
  collected, as browsers do. A chain cut there before any stops is in
  error: the fallback, else none. One that ends without stops paints
  none.
- An object-bounding-box gradient on a box of no width or height is in
  error: the fallback, else none.
- A gradient with no stops paints none.

**Dashes.** A stroke dash array of an odd count is repeated to an even
one. A negative value, or more than `MAX_DASHES` values, invalidates the
declaration, which is ignored: an earlier or inherited value stands. An
all-zero array is solid. `Stroke::dashes` therefore holds at most
2 × `MAX_DASHES`.

## 6. References and inertness

A reference is `#id` within this document, or nothing. The id matched
is the first element in tree order whose `id` is exactly that text, not
trimmed. An `href` loses the C0 controls and spaces about it, as a URL
parser removes them. td-svg resolves no other URL and reports none to
its caller, so it has nothing to fetch:
- `href` or `xlink:href` naming another document, a data URL or a
  fragment of either draws nothing;
- a gradient `href` to another document ends its chain;
- `url(…)` to anything but `#id` is no paint or no clip, even when this
  document has an element with the fragment's id;
- `@import` and `@font-face` are dropped with the other at-rules, and a
  `<style>` of another type is no sheet;
- `<image>`, `<script>`, `<foreignObject>` and everything inside them
  draw nothing;
- event attributes (`onload`, `onclick`, …) and animation elements are
  never read.

A test pins each of these: a drawing with one added equals the one
without.

**Gradient chains.** A gradient's `href` chain lends the attributes and
stops a gradient lacks: each attribute from the first element in the
chain that has it, and the stops from the first with `stop` children.
A geometry attribute is lent only by a gradient of the same kind.

**Where definitions inherit from.** Stops, and a clip's children,
inherit from where the definition is: its ancestors' cascade, not the
referencing element's. `display` does not apply to a `clipPath` or its
ancestors, though a child that inherits it inherits its value.

**Clip children.** A clip's children are shapes, and `use` elements
naming a shape directly. Its other children, groups among them, are
ignored. A clip-path naming no `clipPath` leaves the element unclipped.

## 7. Bounds

Every bound is `Error::Limit` with its own `Limit`, refused whole. The
bound itself is accepted and one past it refused, and a test pins both
sides. Where the spec makes one reference invalid rather than the
document, only that reference fails: a cyclic or too-deep `use`, a
gradient chain, and a dash array.

| Bound                | Value   | What                                            |
| -------------------- | ------- | ----------------------------------------------- |
| `MAX_INPUT`          | 1 MiB   | bytes of markup                                 |
| `MAX_NODES`          | 32 768  | td-html nodes, the document and body included   |
| `MAX_DEPTH`          | 64      | element depth drawn, a `use` target one deeper  |
| `MAX_ELEMENTS`       | 65 536  | elements visited, again for each `use`          |
| `MAX_OPS`            | 16 384  | ops: shapes, pushes and pops                    |
| `MAX_SEGMENTS`       | 262 144 | segments drawn (per use), and segments held     |
| `MAX_CLIP_WORK`      | 262 144 | over clip spans, segments of the clips in each  |
| `MAX_GRADIENTS`      | 256     | gradients painted with                          |
| `MAX_STOPS`          | 32      | stops in one gradient                           |
| `MAX_CLIPS`          | 256     | `clipPath`s used, with the viewport clip        |
| `MAX_SELECTORS`      | 4096    | selector parts in every `<style>` together      |
| `MAX_WORK`           | 2²⁴     | the default `Options::max_work` (below)         |

These bound one reference, or how a shape is drawn, and refuse nothing:

| Bound                | Value | What                                             |
| -------------------- | ----- | ------------------------------------------------ |
| `MAX_USE_DEPTH`      | 8     | `use` inside `use`; a branch deeper is not drawn |
| `MAX_GRADIENT_CHAIN` | 4     | a gradient's `href` chain; longer is broken      |
| `MAX_DASHES`         | 16    | values in one dash array; more is ignored        |
| `MAX_LABEL_CELLS`    | 256   | cells per text run, longer runs draw nothing     |
| `MAX_CLIP_NEST`      | 4     | clips a shape is drawn through; more not drawn   |
| `MAX_LAYERS`         | 2     | open layers; deeper opacity is folded (§4)       |

A bound of td-css's while it reads a sheet or a `style` is `Limit::Style`.
Other td-html bounds are `Error::Markup`.

**Work.** `Limit::Work` bounds the work reading takes, not its time:
each unit is meant to cost about a step of td-html's tokenizer, about
5 to 10 ns measured on the host, and the charges are calibrated to
that. A
shape whose units cost more, as td-html's reading of unknown character
references and runs of `<` does (about 19 and 33 ns a unit measured on
the host), is held by the bytes its caller lets it read. A unit is:
- one byte of markup, and one node of the document, for its few scans;
- one step of td-html's parse (`ParseLimits::work`): td-html is lent
  what is left, and charged the steps it took, parsed or refused, so
  tokens costlier than their bytes, such as many short attributes a tag
  compared with each other, are bounded too; td-html's refusal for the
  steps lent is `Limit::Work`;
- one attribute passed, and one byte of an attribute's value read;
- one byte of a sheet;
- one declaration or component read, and one value applied;
- one rule and each component of its prelude in the palette scan.
  Palette creation and substitution borrow the remaining work and
  spend td-css's metered units (td-css/DESIGN.md, “Custom properties
  and substitution”), even on refusal;
- one selector tried, one byte of a `class` searched for one, and one
  byte of a key per step of a binary search (an id or a selector key);
- one entry per step of a sort, ⌈log2⌉ steps: the ids, the selectors,
  and an element's matched rules, sorted twice;
- one element visit (8 units), and one op emitted (8 units);
- one child stepped over, text, comments and elements not drawn among
  them;
- one entry probed in the gradient and clip index;
- one pending clip use passed as a group settles its bounding box: a
  group passes only those written while it was open, so each is passed
  at most `MAX_CLIP_NEST` times;
- each text byte per pass, each visited child and 128 units for each
  label cell examined for ink, plus measurement as in §2;
- one segment made;
- one step up the tree.

Every attribute is read through one accessor (`attribute.rs`), which
charges the attributes it passes and the bytes it returns; nothing else
in td-svg reads td-html's attributes. A unit test pins that over every
source file: outside comments, no `attributes`, and no `attribute` as a
method or a path's last segment but the module's own. What is read is kept per node (§4), so a document's
bytes are charged once however often it is drawn, and a visit costs a
constant besides what it steps over and emits. The gradient and clip
index is open-addressed with every probe charged, so no lookup scans its
entries. A document's work is thus linear in its size plus its visits,
children stepped over and ops, and those have their own bounds or meet
`Limit::Work`. Every charge comes before the work it pays for, so at
any refusal the work spent is what was charged: `parse_spent` gives it,
`Drawing::work()` for a drawing, all of `max_work` for `Limit::Work`,
and none for `Limit::Input`, refused before any; td-html's steps are
charged before their work too (td-html/DESIGN.md), and td-html gives
those it took on a refusal (`td_html::document::parse_spent`). A test
pins the count: a document reads at `max_work` equal to its
`Drawing::work()`, and is refused at one less; another, that a
document refused otherwise, near its start, after drawing or by
td-html, is refused so at `max_work` equal to what `parse_spent` gives
and meets `Limit::Work` at one less; another, that td-html's steps are
charged; others pin, for every attribute read, that it costs its bytes
once, and pin the exact work of small documents besides td-html's
steps, since the charges are the contract. Real files spend about 3.6
units a byte, half of it td-html's steps (2100 distinct SVG files on
the host: 4.6 at the 95th percentile, 6.7 at most).

Release timings measured on the host on the reviewers' adversarial
inputs, every one within 1 MiB; the second table's rows are scaled to
td-css's token bounds:

| Input                                                   | Before | After  |
| ------------------------------------------------------- | ------ | ------ |
| 256 selectors on a rule of 30k declarations × 100 paths | 30.1 s | 0.03 s |
| a 65k-segment `fill=none` path, 180×180 `use` tree      | 72.5 s | 0.01 s |
| `style='fill:red;'`×30k on a path used 100×100          | 98.1 s | 0.02 s |
| `fill='a a a …'` (120k tokens) on a path used 100×100   | 51.7 s | 0.02 s |
| `transform` ×60k on a group used 100×100                | 12.5 s | 0.01 s |
| a 900 KB `class`, 16 selectors, a path used 100×100     | 94.4 s | 0.01 s |
| a 16 KB number on a path used 128×128                   | 1.0 s  | 0.01 s |
| 4096 universal rules over 30000 elements (`Work`)       | —      | 0.09 s |

| Input                                                       | Before  | After           |
| ----------------------------------------------------------- | ------- | --------------- |
| a 780 KB `gradientTransform` over 120×120 viewports         | 4.7 s   | 0.01 s          |
| a 900 KB `preserveAspectRatio` under a 147×147 `use` tree   | 13.4 s  | 0.01 s (`Ops`)  |
| a 500 KB-digit `use` x, used 20000 times                    | 7.1 s   | 0.02 s          |
| a 900 KB `viewBox` under a 147×147 `use` tree               | 5.0 s   | 0.01 s (`Ops`)  |
| a 500 KB stop offset over 130×130 viewports                 | 4.6 s   | 0.01 s (`Ops`)  |
| a 400 KB rect width in alternating viewports, used 5000×    | 3.8 s   | 0.01 s          |
| 28k comments in a `g` used 4000 times                       | 0.37 s  | 0.07 s (`Work`) |
| a `switch` of 16k children, used 16000 times                | 0.52 s  | 0.02 s          |
| `*{}rect{}` ×2048 over 2000 rects                           | 0.33 s  | 0.03 s (`Work`) |
| 6000 object-bounding-box groups in one                      | `Work`  | 0.02 s          |

## 8. Known limits

- Text is limited to short bitmap labels (§§2, 4). Strokes follow
  the rectangles of ink, including shared edges.
- `mask`, `filter`, `pattern` and `marker` are not drawn. A `mask` or
  `filter` property is ignored, and its element still draws unmasked and
  unfiltered.
- A clip inside a clip (`clip-path` on a `clipPath` or on its children)
  is ignored. A shape that needs more than `MAX_CLIP_NEST` clips, after
  aligned viewports merge, is not drawn.
- Group opacity deeper than `MAX_LAYERS` is folded into its shapes.
- `switch` evaluates no condition: it skips a child that names one.
- Font-relative units take the initial font size.
- Selectors are the compound subset of §5.
- `vector-effect`, `paint-order`, `shape-rendering`, `mix-blend-mode`
  and the CSS `transform` property are not read.
- Reading recurses with the walk: at the depth bound it needs about
  200 KB of stack in release builds. A consumer must not read on a
  thread with a small stack.
- td-html builds the tree as HTML's foreign content does, not as an XML
  parser would. A document that is malformed XML may still draw, and a
  CDATA section in `<style>` is read as its text.
- HTML's tree builder loses what follows two kinds of markup, and a test
  pins each case:
  - **An HTML element outside an integration point ends the SVG
    entirely.** Following content is HTML and draws nothing. The
    elements are `b`, `big`, `blockquote`, `body`, `br`, `center`,
    `code`, `dd`, `div`, `dl`, `dt`, `em`, `embed`, `h1`–`h6`, `head`,
    `hr`, `i`, `img`, `li`, `listing`, `menu`, `meta`, `nobr`, `ol`,
    `p`, `pre`, `ruby`, `s`, `small`, `span`, `strong`, `strike`, `sub`,
    `sup`, `table`, `tt`, `u`, `ul` and `var`, and `font` with a
    `color`, `face` or `size` attribute. For example,
    `<metadata><meta/></metadata>` and `<g><p/></g>`.
  - **An HTML element left open inside an integration point keeps the
    content after it.** The integration points are `foreignObject`,
    `desc` and `title`, and `/>` does not close an HTML element. For
    example, `<foreignObject><div/></foreignObject>` and
    `<title><tspan/></title>` swallow what follows, which is then
    skipped with them. A closed HTML element, as in
    `<desc><b>x</b></desc>`, loses nothing.
