# td-picture

The bounded picture path td's page readers share: td-web's navigated
and inline pictures (td-web/DESIGN.md §10), and the pictures a message
carries for its `cid:` URLs in td-mail (td-mail/README.md, "HTML
mail"), at td-mail's limits: a 2 MiB body, 24 MiB of decoding. The decoder holds
no state, starts no thread and fetches nothing: a caller brings a body
and its own `Limits`, and gets a td-pixels picture or a refusal.

Outgoing web uploads and mail attachments use `media_for_extension`
for AVIF, GIF, JPEG (jpg or jpeg), PNG, SVG and WebP. It compares
the extension without its dot, ignoring ASCII case. Each caller decides
what counts as an extension and how to label other files. An incoming
picture's format is independent of its file name.

## The path

1. **Format.** From the body's type (`Format::from_mime`) or its bytes
   (`Format::sniff`): PNG, JPEG, GIF, WebP or AVIF, each through td's
   own decoder crate. A reader of typed bodies takes
   `declared_format(type, body)`, the rule td-web's fetched pictures
   and td-mail's message parts share: a raster by its signature
   whatever its type but XML's, SVG only as declared.
2. **Plan.** The header read before any pixel (`plan`): refused for a
   body past `Limits::body`, a header that does not read, or a size
   td-pixels cannot hold at any scale (`td_pixels`'s axis and pixel
   bounds); a JPEG, or a PNG that is not interlaced, too large at its
   own size, for those bounds or for the caller's `Limits::work`, is
   planned at the largest of td-jpeg's scales (a half, a quarter, an
   eighth on each axis) within both: a JPEG decoded so by td-jpeg, a PNG
   by td-png's reduced decode (`decode_reduced`), each output pixel its
   box's alpha-weighted mean, its inflated rows never held.
   `Plan::dimensions` exposes the original width and height so a caller
   can limit the source dimensions before decoding.
3. **Work.** The plan's reckoned working peak (`work`): each decoder's
   largest phase, from its stated layout, the pixels it keeps and the
   tables it keeps whatever the size. td-web/DESIGN.md §10, "Memory",
   records the reckoning's measurement against every decoder (0.08 to
   0.99 of it).
4. **Pixels.** Decoded, kept at its capacity under the charge taken for
   it (`decode_with_budget`, `decode_inline`).

## Inline layout

`inline` shares each decoded or painted picture and its budget charge
with the layouts that display it. A process-wide counter gives each picture
a serial so callers can identify the source of a fitted copy. A layout’s node-indexed set records
the selected density and the budget for fitted copies. A lookup checks
the whole node id so a reused slot cannot inherit an older picture. td-page
re-exports these types for browser and mail callers.

`Inline::natural_size` keeps only the dimensions, kind and density.
After releasing the pixels a caller can pass these to `Set::with_sizes`,
updating the density with `NaturalSize::at` for each new environment.
The same node and generation can keep its intrinsic size without a
picture to draw. A resident picture takes precedence.

The set also holds a layout's background pictures by the URL a style
names them with (`Backdrop`: the declaring sheet's index and the URL as
written), ordered by an FNV-1a key over both. `Set::find_backdrop`
charges each lookup to a caller's URL work (`MAX_URL_WORK`): the URL's
bytes and `URL_READ` to hash it, a unit for each entry of that key
walked past, the matching one included, and the bytes again for each
text compared. `Inline::fit_tiled` fits a picture to a tile and lays
copies of it side by side at a `Grid`'s pitch into one copy, charged
to the term and the layout's work, so a finely repeated background is
drawn from a few copies; where tiles are spaced apart the copy is not
opaque. td-page places the tiles (td-web/DESIGN.md §10, "Background
pictures").

## SVG pictures are painted

`Format::Svg` is known only by its declared type, `image/svg+xml`:
`sniff` never answers it. MIME Sniffing's image patterns have no SVG,
and a browser shows an SVG image only when it is declared one, so
markup served as `text/xml`, as a raster's type or with none is never
read as a drawing. The raster path refuses it (`Error::Vector`). A
painted picture becomes what a layout lays by `td_page::inline::Inline::from_painted`:
an `Inline::painted` of its natural size, or an `Inline::ratio` of its
ratio alone; its pixels move into it, charged where they were
painted.

`paint_inline(body, term, limits, Paint { scale, least, object, color, inline, each, work, reading, cancel, total })`:
1. refuses a body past `Limits::body`, and one that is not UTF-8 (a
   leading byte-order mark is dropped); td-svg refuses one past
   `MAX_SVG_BODY` (its `MAX_INPUT`, 1 MiB) unread, and a caller that
   knows a part's size, as td-mail does, need not fetch it;
2. reads it with td-svg as an image (`Options::image`, td-svg/DESIGN.md
   §3), unless `inline`, into `object`, the box in CSS px a layout laid
   it in (none, or one not finite or negative, for its natural size):
   the box is its viewport, a root with no viewBox stretched to it as
   engines draw an SVG image, or, `inline`, at its own size in the
   box's corner as an `<svg>` in a page is, the box its viewport and
   not the root's own `width` and `height`, which only fed the layout,
   its media queries of it;
   `color`, red, green, blue and alpha, is the root's `color`
   (`Options::color`), which `currentColor` is: `BLACK` for a picture,
   with `inline` false, and its box's color for td-web's inline
   drawings, with `inline` true. `paint_inline_with_context` passes
   the drawing root's computed custom properties and the caller's
   optional static label face to td-svg on each reading, including a
   retry. Images ignore both. A side past
   td-svg's bound is held to it, so the box painted is the one read;
   its drawing charged to `term`; within `reading` of td-svg's work,
   at most its `MAX_WORK` (`Options::max_work`), `reading` charged what
   the reading spent, read or refused (`td_svg::parse_spent`): all it
   was given only for `Limit::Work`;
3. takes its natural size in CSS px by CSS Images 3 §4.3's default
   sizing with nothing specified: its absolute width and height; one of
   them and its viewBox's ratio; a ratio alone, the largest box of it
   within 300 by 150 (`td_svg::DEFAULT_OBJECT_SIZE`), marked
   `ratio_only`, so a caller lays it by the ratio, filling its width,
   not at that box; else each missing one 300 or 150. A zero side, of
   it or of the box, is kept: such a picture is one clear pixel,
   nothing painted and no work spent, laid at its natural size; but
   `inline` into a box, only the box's own zero side is, a root's
   `width="0"` laid by CSS at a box of some size being painted there.
   `inline` into a box with one zero side and the other positive, as a
   page lays a drawing given a width alone before its ratio comes, it
   is painted at the box that side's ratio gives
   (`td_layout::block::painted_box_by_ratio`: the ratio as `Inline` keeps it and
   td-layout's `by_ratio` derives the side, so the box is the one its
   layout lays it in once it comes, to the bit). Read once if its
   reading at the box asked read no box but through `fit`
   (`td_svg::Drawing::read_box`, a promise between readings at boxes:
   a viewBox's root with no `<style media>`), the drawing read is
   painted at that box. One that did, its viewport or media the box's,
   is read again at it, its body's bytes taken again from
   `Paint::bytes` and its work from what the first left of one
   `MAX_SVG_WORK` its readings share, neither taken unless that work
   can pay td-svg's first charge, the markup's length. With no ratio it
   is a clear pixel for the box asked; with no bytes or work to read it
   again, or its painting at that box refused at every attempt, it is
   measured: a clear pixel, its natural size and ratio, for the box
   asked, so a layout lays it at its own box and it is painted again
   for that. Stopped by `cancel` before its painting, it is `Cancelled`,
   never measured nor a clear pixel for a box of no area, though no
   attempt had the work to reach a painter that would see it; stopped
   during it, a refusal at its last attempt is the painter's own, as an
   image refused its room stays refused for its resources, but one at
   the box its ratio gave is `Cancelled`, not measured.
   The box it was read for is `Painted::object`, and its clear pixel is
   `Painted::blank`, the `Blank` a layout fits no copy
   of: `Measured`, inline, for a box of no area or one its painting was
   refused, to be painted at its box; `Empty`, an image of a zero
   natural side, clear at any box and never painted again;
4. paints it with `td_svg_paint::paint_onto` into
   the box, else a box of its natural size, times `scale` (one not
   positive and finite is 1), scaled down as one to td-pixels' axis and
   pixel bounds, its pixels each side the box's rounded up (down where
   up passes the bounds), the box stretched onto them per axis so every
   pixel of it is painted; a box's side within a millionth of a whole
   pixel is that pixel, so a box laid in whole device pixels is painted
   in exactly them; the drawing is fitted to the box in device pixels
   as an image, and for `inline` to the box in CSS px before that box
   is stretched onto the pixels, so a root with no viewBox is a user
   unit to a CSS px at any scale, an attempt's halved ones included;
   given `Paint::pixels`, the device pixels of the box a caller draws
   it in at `scale` (td-web's painting again), each attempt is painted
   in those over its halving, rounded up, the box stretched onto them,
   which the caller draws with no copy, not in what the box's CSS size
   rounds to: 20.25 CSS px laid from 0 is 20 pixels, not 21;
   its pixels, scratch and layers charged to `term`;
5. lets the drawing go and returns the pixels, the natural size, which
   a caller lays it at whatever its pixels, whether that is its ratio
   alone, the scale it was painted at, device pixels to a CSS px of the
   box, and whether an attempt above that scale was refused for its
   room (`Painted::short_of_room`), so a caller that lets room go may
   ask again higher.

**Degrading.** Its attempts are at the scale asked and at its halves,
at most three times, down to `Paint::least` of it, held within
`LEAST_SHARE` (an eighth) and 1: an eighth for a first painting, at the
window's scale of 2 a quarter of a device pixel a CSS px; for one
painted again at a larger box, td-web's share of it more than a pixel
past those it has, so no halving paints it in no more than it has (a
`least` of 1 is one attempt). Each spends
from `Paint::work`, all of them together at most `Paint::total`, each
at most `Paint::each` and, unless it is the last, half of what is left,
so the halvings after it have the rest. Each is first held to the
pixels of the box its share pays to clear (td-svg-paint's `PIXEL_WORK` a
pixel), shrinking its scale by sixteenths down to where the next
begins, so a page nearly spent paints a small picture at once rather
than wasting an attempt at full size. One painted for a box
(`Paint::object`) is not held so: its attempts are the box's halvings
alone, an attempt its share cannot clear passed on to the next, so it
comes in the box's pixels over the scale's power of two, each side
rounded up, which a layout draws at that multiple with no copy
(td-page/DESIGN.md §5); its last is at `last_halving(least)`, so a
caller reckons the work its least attempt takes. An attempt refused
for its work or room, or held past its range, is followed by the next;
past the last, or refused for anything else (edges, layers, cancel),
the picture is refused. Lending half has costs, accepted so each
halving is funded (td-web/DESIGN.md §10, "SVG pictures"): a picture is
painted at
its full scale only with twice its cost left; one that spends `each`
at its scale in many ops, and costs more at half of it than half of
what its total then has left, lands a halving lower; and a small
picture whose cost is in its shapes is refused with under twice its
cost left.

Every refusal returns every charge: td-svg's (`Error::Svg`), the
painter's (`Error::Paint`: work, edges, room, layers, cancel). Only a
want of room is `resources()`, a reading's among them. The caller owns
the bounds: the work it lends an attempt, a picture and all its
pictures, and the term it paints under (td-web/DESIGN.md §10, "SVG pictures").

**A closed document.** td-picture is given bytes, never a fetcher, and
td-svg resolves no reference but `#id` within the document (td-svg/
DESIGN.md §6). An SVG picture's `<image>`, `<use>` or `url()` naming
another document, an `@import` or a font draws nothing and asks for
nothing; a test paints each beside a document whose own element has the
named fragment's id and finds it drawn as without it.

svgz needs nothing here: a server that sends it declares
`Content-Encoding: gzip`, which the fetch decodes (net/src/fetchd.rs),
and a browser does not unzip a body that is not so declared.

PNG decoding uses the page's reservation policy for the container, inflater,
scanlines and returned pixel buffer. Allocation refusals at any of those
stages return `Error::Resources`. GIF uses the same policy and refusal
for its sole allocation, the output canvas. WebP passes the policy through
container, alpha, lossless and lossy decoding. JPEG uses it from header
planning through baseline or progressive decoding and RGB-to-RGBA conversion.

For AVIF, td-picture passes the page budget's reservation policy through
planning, container parsing, AV1 and final pixel allocation. For JPEG and
AVIF, inline planning admits bounded metadata reservations before taking
the byte charge for decoding. Navigation takes its working charge before
planning. The AVIF decoder obtains the cropped planes before allocating the
RGBA destination. It passes that destination to `write_rgba` and moves
the filled pixels directly into `Picture`. Both the decoder peak and the
retained vector capacity are covered by the caller's page charge.

AVIF container and codec allocation refusals return `Error::Resources`
from header reading and decoding. Stream and work bounds inside these
readers retain their `Read` or `Decode` cause. Page charge refusals
return `Error::Room`.

## Limits are the caller's, and bind

`Limits::body` is the largest body read as a picture; `Limits::work` the
most one decoding may hold. A JPEG, or a PNG that is not interlaced,
whose reckoned peak passes `work` at its own size is planned at the
largest of td-jpeg's scales whose peak does not, keeping its frame's
size as its natural size. A PNG's gathered stream is held at its own
length, at most its body's (td-png reserves it once), so a 1600x1700
PNG that hardly compresses (about 7.8 MiB) is decoded whole within
24 MiB. A reduced PNG's peak is that stream beside DEFLATE's 32 KiB
window, two whole rows, a row of sums and the reduced RGBA, its
inflated rows never held, so a 2560x1440 screenshot within 24 MiB is
decoded at half. A picture whose
reckoned peak passes `work` at every scale it may be decoded at is
refused at its plan (`Error::Work`, the least of its peaks), before any
pixel, so a caller
that charges what `work` returns, as `decode_inline` does, has admitted
everything the decoder will hold. A caller's `work` need not cover every
picture its `body` admits: the pictures past it are refused rather than
decoded beyond their charge. td-web's `PICTURE_WORK` does cover them all
(td-web's `picture::tests::td_webs_costliest_picture_is_admitted` plans
the costliest at its limits), so td-web refuses none this way.

## Boundaries

The production library builds `no_std`. It uses td-std for the JPEG
output vector and td-math for device-pixel rounding and square root.
The picture path uses td-alloc's budgets and `Resident` charge,
td-pixels' buffers, td-layout's painted dimensions, td-svg-paint's
painter, td-svg's reader and the five decoders. No `unsafe`.
New production growth goes through td-alloc (td-alloc/DESIGN.md); the
JPEG RGB-to-RGBA expansion is the one recorded debt row.
