# td-font

td's reader of font programs: a bounded, `no_std` library over td-std and td-alloc
that takes a font's bytes and gives its metrics, its character maps and
its glyphs' outlines, TrueType's and CFF's. It opens no file and reads
no environment, clock or descriptor: a consumer hands over the bytes.
It is shared, so one reader serves every consumer: td-ui's faces, the
compositor's chrome text, the recipe evaluator's screen oracles, and
td-pdf (td-pdf/DESIGN.md §8.2).

## PSF2 bitmap faces

`psf2::Layout` reads a version-zero, 32-byte header with the Unicode
table flag set. Cells have 1 to 64 rows and columns, with at most
1,048,576 glyphs. Each glyph uses exactly height times ceil(width/8)
bytes. The layout splits the input into borrowed bitmap and table bytes.
Rows expose the stored bytes of one glyph. Pixel lookup excludes padding bits
past the logical width. The compositor and the recipe evaluator mount this
module directly. td-ui uses the same module through its td-font dependency.

`psf2::Face` validates the Unicode table and borrows its bitmap and table
bytes. Each glyph has exactly one 0xff-terminated entry. Every run must
be UTF-8, including multi-scalar sequences after 0xfe. Only standalone
scalar mappings are exposed, in file order. The compositor indexes the
first glyph for each scalar. The fallback is the first U+FFFD glyph, or
the first space if U+FFFD is absent. A face lacking both is rejected.

A caller that needs repeated lookup lends or transfers `index_words()`
u32 words to `Face::index_in`. The directory contains one offset per
256-scalar page through the highest mapped scalar. Only occupied pages
need a 256-word leaf. Repeated aliases cost no extra space. A lookup
returns the first glyph for a scalar, including glyph zero. `Index::resolve` tries the scalar, its display
stand-in and the parsed face's fallback in that order. The
compositor uses this same index and admits its storage and bitmap copy
through td-alloc.

For an 8x16 face, `cell::CellFont` borrows its scalar index and the
matching bitmap section. It checks the cell dimensions and complete
bitmap length once, then lends a 16-byte glyph for each requested scalar.

## 1. The sfnt reader

`sfnt` is a bounded reader, and it is pure. It accepts a TrueType
table directory and refuses collections and CFF outlines by name. It
checks each table's range and refuses duplicate tables. From the tables
it reads:

- `head`: the magic, 16 to 16384 units per em, and the loca format;
- `maxp`: the glyph count;
- `hhea`: the ascender, descender, line gap and long-metric count;
- `hmtx`: advances; glyphs past the long metrics share the last one;
- `loca`: each glyph's range, with the start no later than the end and
  the range inside `glyf`;
- `cmap`: format 12 is preferred over format 4, and Windows full
  repertoire over Unicode platform over Windows BMP. A malformed
  subtable is passed over; the font is refused, with its error, only
  when no Unicode subtable is usable.

A non-empty glyph has at least its ten-byte header. Simple glyphs decode
every flag and coordinate form. Composite glyphs decode offsets, the
scale forms (uniform, x and y, and two-by-two), scaled and unscaled
offsets, and point matching. Composites are held to a depth of 8 and 256
components per glyph at every depth together, so a fan-out cannot
multiply through the depth bound. The whole outline is held to 8192
points and 1024 contours. Every refusal names its item, and a refused
glyph leaves an empty outline behind. The outline carries the font's
overlap flags (`OVERLAP_SIMPLE` on a simple glyph's first flag,
`OVERLAP_COMPOUND` on a component).

Its surface: `Font` (`parse` over a caller's bytes, `units_per_em`,
`ascender`, `descender`, `line_gap`, `y_min` and `y_max` (the `head`
bounds of every glyph), `glyph_count`, `glyph` for a scalar, `advance`,
`cell_advance` (the advance of `0`, falling back to `M`) and `outline`);
`Outline` (`new`, `with_storage`, `clear`, `is_empty`,
`points`, `contours`, `push_contour`, and `overlap` with `set_overlap`
for the font's overlap flags), the caller's storage, reused across
glyphs so a steady state allocates nothing; `Point` in font units with
its on-curve bit; `Error` (`Truncated`, `Missing`, `Unsupported`,
`Malformed`, `Limit`, `Refused`, each naming its item); `Grow`, the
storage an outline grows into; and the bounds `MAX_FONT_BYTES` (32
MiB), `MAX_TABLES`, `MAX_CMAP_RECORDS` (64, the records searched for a
Unicode map, past which the font has none), `MAX_POINTS`,
`MAX_CONTOURS`, `MAX_COMPONENTS` and `MAX_DEPTH`.

### Programs a document embeds

A PDF embeds TrueType programs that are subsets: reached by glyph id,
often with no Unicode map and no horizontal metrics, since the document
gives each glyph's width. `Font::parse_program` reads such a program.
It requires what `parse` does but a Unicode cmap, `hhea` and `hmtx`:
- with no `hhea` and `hmtx` (both or neither: one alone is ignored,
  unchecked), its line metrics are zero and `advance` is none; with
  both, they are checked as for a face;
- with no Unicode cmap, `glyph` is none; a malformed Unicode subtable
  does not refuse it.

`parse` is unchanged: a face still needs all three, and refuses a font
without them by the same error, in the same order (`hhea` found and
checked before `hmtx` is looked for), as it always did. Its choice of
Unicode map reads formats 4 and 12 alone, passing a subtable of format
0 or 6 over unread, as before.

What a program is read through:
- `code_map(platform, encoding)`: the subtable a document names, of
  format 0 (a byte per code), 4 (segments), 6 (one contiguous range) or
  12 (groups), resolved once into a `CodeMap`, a `Copy` handle whose
  `glyph(code)` a caller uses for every code it maps; `has_cmap` and
  `code_glyph` are the one-lookup forms. A symbol font's (3,0) map
  typically sits at `0xF000` plus a byte code, a Macintosh (1,0) map at
  the code itself; the PDF reader chooses among (3,1), (3,0) and (1,0)
  by which the program has. The directory is read no further than the
  table holds, whatever its count says; a subtable whose fixed part runs
  past the table is no subtable; a format 6 code is checked against the
  range before any arithmetic on it. As for `glyph`, the missing glyph
  and an index past the face are none.
- `glyph_name(glyph)` and `glyph_by_name(name)`: the `post` table's
  names, format 1 (the 258 standard Macintosh names in their order,
  written in this crate from the TrueType specification) and format 2
  (an index per glyph into those, and from 258 on into the table's own
  length-prefixed names). Other formats (2.5, 3, 4), and a table shorter
  than its 32-byte header, name nothing here. A table whose index runs
  past its end, or an index past its own names (a string running past
  the table ends them), names nothing rather than another glyph's name.
  `glyph_by_name` agrees with `glyph_name`: a standard name the table
  carries among its own strings, or one of its own twice, is found by
  every index naming it, and the first glyph so named is given. It reads
  the table's own strings once, marking those equal to the name in a
  fixed bitmap over the 65278 an index can reach, then walks the
  glyphs once; a caller that asks for many names keeps what it found.
  `names_glyphs()` says from the header alone whether the table names
  glyphs at all (format 1 or 2), so a caller asks it before paying for
  lookups, whatever glyph 0's own name is.

An `Outline` is generic over its three stores, its points, its contour
ends and its decoding flags, each a `Grow`: `Vec` by default (`new`),
which grows unrefused, or storage the caller supplies (`with_storage`,
which clears it), for a caller that charges its outlines to a budget
of its own, as the PDF painter is to (td-pdf-paint/DESIGN.md). A store
that refuses to grow is `Error::Refused`, naming it (`points`,
`contours` or `flags`): `Font::outline` leaves the outline empty, as
any refused glyph's is, and `push_contour` leaves the contours before
it as they were, its points taken back (`Grow::truncate`) whichever
store refused. `clear` empties all three stores. The default stores' `Vec` growth
is the allocation debt
`builder/allocation-debt/td-font.tsv` records for `td-font/src/sfnt.rs`; `Grow`
keeps `sfnt.rs` naming nothing but `td_std`, so every mounter (§2)
compiles it as before.

### CFF programs

`cff::Cff::parse` reads a bare CFF program, as a PDF embeds one
(`FontFile3` `/Type1C` or `/CIDFontType0C`, Adobe TN 5176): its header
(major version 1), its Name, Top DICT, String and Global Subr INDEXes,
and its first font's Top DICT, which gives its CharStrings, charset,
`FontMatrix` and either a Private DICT and its local subroutines, or,
CID-keyed (`ROS`), an FDArray of Font DICTs and an FDSelect of format 0
or 3. Every INDEX's offsets are read within the bytes, its first 1 and
its last past it; an item whose offsets run backwards reads as none.
Each Top, Font and Private DICT is held to `MAX_DICT_BYTES` (1024;
real ones hold a few hundred), and FDSelect's ranges are found by
halves, so a parse and a glyph's matrix and subroutines are read in
at most `READ_WORK` steps beside its charstring, which a caller that
parses a program a glyph charges a glyph. A
DICT's operands are held to the 48 a stack takes, and its reals are
read by nibbles without float library calls, leading zeros holding no
digits and a minus only first. A CharstringType other than 2 is
unsupported. Its surface: `glyph_count`; `is_cid`; `font_matrix`, the
Top DICT's (a thousand units to the em by default); `glyph_matrix`, a
glyph's own: a CID-keyed font's Font DICT `FontMatrix` then the Top
DICT's, each where given, else the default; `charset_entry`, a glyph's
SID (a name-keyed font) or CID (a CID-keyed one), by a charset of
format 0, 1 or 2, or ISOAdobe's identity to SID 228 where the charset
is predefined as it, none for the Expert sets, whose tables this crate
does not carry, and in a CID-keyed font that names no charset (TN 5176
defines none for one) each glyph its own CID, as tolerant readers
have it; and `glyph_for_cid`, which tries the CID as its own
glyph, then walks the charset once, an entry or range a step. Each is
a walk per call, so a caller that asks for many keeps what it found
rather than asking again for each glyph it shows. `glyph_matrix` of a
glyph past the font is `Missing`.

A name-keyed font's glyphs are named through its charset:
`sid_name` gives a SID's name, one of the 391 standard strings (TN 5176
Appendix A, written in this crate from it, a test pinning each run's
ends, interior names where the order is least obvious, and that none
repeats) or from SID 391 on the String INDEX's; `glyph_name` a glyph's;
and `glyph_by_name` the first glyph a name names, by one walk of the
charset comparing each glyph's name, so an own copy of a standard name
(as a subsetter may write) is found too, and the walk is one however
many own strings spell the name. A CID-keyed font names nothing, and
under a predefined Expert or ExpertSubset charset no glyph but
`.notdef` is named either way, which `names_glyphs` says. Where a
charset gives one entry to two glyphs, `glyph_for_cid`'s first try (the
entry as its own glyph) may
give the later. Its built-in encoding (`built_in_encoding`) is
`Standard` or `Expert`, which a caller maps code to name to glyph by
its own tables, `Custom`, or `Unreadable`, a custom one whose format
is not TN 5176's or whose table or supplements run past the bytes (or
whose operand does not read), which maps no code while the font's
glyphs stay readable, since a PDF's own encoding and names may map
every code without it: `encoded_glyph` reads a custom table, format 0
(a code a glyph from glyph 1) or 1 (ranges of codes), the first entry
for a code winning, then its supplements, each a code and a SID; a
code past the glyphs is none. A CID-keyed font's Encoding is never
used, so one that does not read refuses nothing there.
the CFF in an OpenType program (`OTTO`), its table directory read as
`sfnt` reads one: TrueType's versions `Unsupported("open type
outlines")` for `Font::parse_program` to read, a collection
`Unsupported`, another version `Malformed`, at most `MAX_TABLES`
records, each held to the bytes, and one `CFF ` table, a second
`Malformed("duplicate table")`.

`outline(glyph, sink)` runs the glyph's Type 2 charstring (TN 5177)
into the caller's `Sink`: a move, lines and cubic curves, and a close
for each contour, in font units, y up, every point handed over as it
is reached, so reading a glyph holds no storage beyond fixed stacks.
It is not an `Outline`: TrueType's points are quadratic, and every
consumer of `Point` reads them so. It takes every path operator, the
four flex forms (drawn as their two curves), hints (stems counted,
hint and counter masks skipped by their bytes), `dotsection` as the
no-op TN 5177 makes it, and a width on the first operator that clears
the stack; local and global subroutines by their bias, to
`MAX_SUBR_DEPTH` (10) calls deep. It refuses by name the arithmetic
and storage operators; `seac`, an accented glyph built of two
(`Unsupported`), which Type1C fonts converted from Type 1 may use and
a later increment may build; and a sink that refuses
(`Refused("outline")`). It reads operand counts as TN 5177 states
them, stricter than readers that take a moving operator's last two:
an odd stem list, a move or `endchar` with operands to spare, and a
charstring that does not reach `endchar` (an empty one among them, as
some subsetters leave for glyphs they drop) are `Malformed`, so a
sloppily subset glyph is refused, not guessed at. Calls nest, so a
glyph's bytes do not bound its run: it is held to `MAX_OPERATIONS`
(2¹⁶) operators and operands, `MAX_SEGMENTS` (8192) segments,
`MAX_STEMS` (96) stems and `MAX_STACK` (48) operands. A glyph refused
leaves what it had handed over to the caller to discard.
`outline_counted` is `outline` adding to a caller's count the operators
and operands its run took, subroutines' included, whether it read or
not: the work a caller charges for it. `cff.rs` is
no mounter's: only `lib.rs` names it.

### Device measurements

`sfnt::Cell::sized` validates a fractional device em and returns the
regular face’s bounded grid. It rounds the advance, ascent, descent and
line gap individually, as the raster does when sizing its face.

`metrics` scales font units to 1/64 device pixels with integer arithmetic.
Half subpixels round toward positive infinity. Horizontal advances saturate
at `u32::MAX`. A caller sums advances in subpixels and rounds the pen once
for its device position, as td-ui does for wrapping and drawing.

A `Vertical` copies a parsed face's ascender, descender and units per em.
`LineBox::from_faces` takes the greatest scaled ascent and descent across
those faces before rounding the baseline and total height to pixels. An
empty iterator has no line box, so the caller can supply a bitmap cell.

`InkBounds` takes the font-wide vertical bounds from a parsed face's
`head` table. `LineBox::ink_reach` combines those bounds at the requested
size with the caller's bitmap cell at the same baseline. It rounds each
outline extent outward and allows one extra pixel for raster coverage.

`family::FamilyLines` collects the regular Sans and Serif vertical metrics
and the ink bounds of every style in both families and the optional
monospace fallback. It borrows bytes only during construction. Layout
can reuse these metrics at each device size and supply its bitmap cell.

`metrics::BitmapCell` scales the bitmap width, line height and baseline
together at the nearest whole zoom for the requested device em, with
one as the minimum zoom.

### Shared prose faces

`prose::FontData` retains validated Sans and Serif styles and optional
monospace styles in shared byte slices. Every supplied style parses and
each regular face admits the supported range of sizes. A raster can
share its file handles, and a layout can borrow the same families.
`FontData::set_mono` validates the incoming styles before replacing the
monospace family. On failure the previous bytes remain available.

The budgeted `prose::Metrics` cache retains at most 8192 selected glyph
advances. A refused reservation continues with exact uncached lookup.
Callers supply a shared budget or a provider called on first use. An
entry names its family by `TextFamily::code` in a byte, so an entry,
a page font's among them, stays within 16 bytes. The four page
indices whose codes exceed a byte use uncached lookup.

A caller may supply an immutable 16×16 bitmap fallback with
`FontData::with_wide`. Each 36-byte record holds a big-endian u32
scalar followed by 16 MSB-first two-byte rows. Search the ordered
records by halves only after the outline families and page faces miss.
`Source::Wide` advances two bitmap cells at the size's whole scale.
With this table enabled, ZWNJ, ZWJ, directional marks, Unicode
embedding, override and isolate controls, and variation selectors in
U+FE00–FE0F and U+E0100–E01EF have no ink or advance in prose
(`Source::Invisible`). Fixed cells never consult this table.

### Page fonts

A document may bring fonts of its own: td-web's pages do, from their
`@font-face` rules (td-web/DESIGN.md, "Web fonts"). Their bytes are an
`sfnt::FaceBytes`: `Shared`, the `Arc<[u8]>` a pinned face is read
into, or `Charged`, storage a caller holds and charges to its own budget
(any `sfnt::Held`, a byte slice owner such as td-alloc's
`BudgetVec<u8>`), shared behind one `Arc`, so the bytes stay charged
until the last face or measure holding them drops. The `Arc` a charged
owner is put behind is the allocation debt `builder/allocation-debt/td-font.tsv`
records for `td-font/src/sfnt.rs`, its contents charged to the caller.
The type lives in `sfnt.rs` because td-coverage's `face`, which every mounter
compiles beside it, holds it (td-ui/DESIGN.md, "Page faces").

`prose::PageFaces` holds up to `MAX_PAGE_FACES` (the full u8 range) of them, each one
style of TrueType or CFF 1 outlines. `add` checks the sfnt page metrics,
the CFF directory and the glyph count. A place outside the range is
`Limit("page faces")`. For a downloaded face, call `PageFaces::validate`
before publishing it, while the next source is still available.
CFF has no loca. A long or short offset flag has no effect on CFF.
Check each Type 2 program when its glyph is drawn and charge the
raster for the read, operations and curve pieces. One malformed
glyph leaves the others usable. The standard
pinned-face and embedded-program entry points stay TrueType only.

`Font::page_metrics` leaves the CFF bytes opaque to the mounted reader.
Only a page can supply them for drawing via `PageFaces::cff_outline`.
Apply each glyph's matrix and units per em. Coordinates beyond
65536 font units and non-finite results are refused. Split each cubic
at its midpoint up to ten times until half a pixel bounds the scaled
third difference on each axis. The quadratic interpolating the ends
and midpoint then differs per coordinate by less than 1/40 pixel
before coverage flattening. Each piece spends work and the resulting
points share the ordinary point and contour limits. `extend_contour`
keeps the previous end on storage refusal.

`PageFaces` stores the shared bytes for lookup by place.
`maps` says whether one has a scalar; `same` compares the bytes'
identity; `with` makes a new set of these and one more, at the first
empty place, refused as `add` refuses it and these unchanged, so a set
a measure holds is never changed under it. A glyph names one by its
place, `TextFamily::Page(n)`. Unlike a family's, a page font is not
sized at every size before it is taken.
`FontData` carries the page fonts a `Metrics` measures, none as built:
`Metrics::set_page` takes a page's in place of those given before,
unless they are the very same, forgetting what it measured.
`Metrics` measures a `Page(n)` glyph from that font where it maps the
scalar, `Source::Page`, its advance its units at the glyph's size;
where it does not, or no font is at the place, as Sans in the glyph's
style, through Sans's chain. The cache holds a page font's measure as
its own kind beside `Measured`. The line box stays the families'
(`line_at`); `reach_at` takes in each page font's `InkBounds` beside
the families', so a consumer culling by line boxes keeps a tall page
font's ink.

`sfnt::Cell::page` is a page font's grid at a size, as a raster covers
it from the pen: a font with neither `0` nor `M` (an icon font) takes
half an em as its width, and one whose line box is empty an em as its
height, where `Cell::sized` would refuse it; past `MAX_CELL_AXIS` it is
refused all the same.

### Style selection

`style::Style` resolves a requested style against the faces supplied by
a family. Bold italic tries bold italic, italic, then bold. A single
style tries only itself. Regular is the fallback for every request.
`Style::find_glyph` tries the scalar in the resolved style, then regular.
If both fail, it tries the supplied stand-in in the same order. The
caller decides whether a candidate has usable metrics or coverage.
`style::stand_in` supplies the single-cell substitutions for status marks
and spinner frames used by the outline and bitmap faces.
td-ui re-exports the type as `atlas::Style`. The compositor and the
recipe evaluator mount the same allocation-free `style.rs`.

### Measuring a family

`family::Family` borrows regular, bold, italic and bold italic TrueType
bytes. The reader keeps the bounded table directory in fixed storage,
so measurement needs no heap scratch. `advance` reports the actual style, advance and units per em
of a mapped scalar. `covers_cell` also tries the single-cell stand-in.
A missing mapping or unreadable face lets lookup continue. Monospace
uses `cell_advance` from regular for all styles. `Advance::at` scales
either width to subpixels.

`Measured::lookup` takes an optional proportional family and an optional
monospace family with its regular cell advance. `Monospace::new` admits a
family only when its regular face supplies that advance. An original glyph in the proportional family wins,
then monospace may use the scalar or its stand-in. The last choice is
the bitmap cell. The result keeps the selected outline or cell advance.
`Measured::at` scales it or returns the supplied bitmap width in subpixels.

## 2. How it is consumed

- **td-ui** depends on td-font and re-exports the module as
  `td_ui::sfnt`, so its consumers, its own
  `face_file` and td-coverage's `coverage` and `face` name it as before
  (td-ui/DESIGN.md, "Reader and coverage").
- **The compositor** mounts `src/sfnt.rs` by path, beside td-coverage's
  `coverage`, `atlas` and `face` and td-ui's `face_file`, in its host
  build and in its direct-rustc target build (td-compositor/DESIGN.md,
  "Chrome text"); the target build already links td-std's library.
- **td-recipe-eval** mounts it by path too, for its screen oracles; the
  control-plane workspace takes no roster crate, and names `alloc` as
  `td_std` for its mounted files, as it does for td-encoding's (and
  the engine for td-inflate's).
- **td-pdf** depends on it by path for an embedded TrueType program's
  maps, names and advances (td-pdf/DESIGN.md §6.4), and will for more
  of what a PDF's font programs need (below).
- **td-pdf-paint** depends on it by path for the outlines it fills
  (`Font`, `Outline` over its budgeted `Grow` stores;
  td-pdf-paint/DESIGN.md).

So that every mounter can compile it, `src/sfnt.rs` names nothing of
std, nothing of its mounter (`crate`, `super`), declares no module and
mounts no file, and takes its heap types as `td_std::vec::Vec` and
`td_std::sync::Arc` (`FaceBytes`), which every mounter has;
`src/lib.rs` holds the crate-level attributes a
mounted file cannot, and its test holds `sfnt.rs` to those rules.

## 3. Tests

The reader's behaviour is tested through td-ui's re-export, where its
fixtures already were: `td-ui/tests/sfnt.rs` encodes its own fonts (every
compact coordinate form, composites, the cmap formats and each refusal)
and rasterizes them through td-ui's `coverage`; `td-ui/tests/prose.rs`
holds the page fonts' measuring, reach and refusals through td-ui's
`Metrics` (td-ui/DESIGN.md, "Page faces"). td-font's own unit tests
pin the mount rule (§2) and its manifest, and the measures' cache:
collisions, growth and restarts across families and page places, the
same scalars in every family and page place each read back as its
own, and another family's entry where a key's probe starts not taken
for it. `tests/embedded.rs` builds
programs byte by byte, as small as the reader admits, for what a
document embeds: a program with no Unicode map or metrics, a face
refused as before beside the same bytes read as a program, the byte,
segment, trimmed and group maps by code and through a resolved
`CodeMap`, metrics both or neither and the face's error order, maps and
directories that do not hold together, `post` formats 1 and 2 both ways
(the standard names' order checked at its ends and through it, a
standard name among the table's own strings, an own name twice), and
`post` tables that do not hold together. `tests/storage.rs` decodes a
glyph into storage the test supplies alike, and refuses each store in
turn, the refusal named and the outline left empty.
`tests/cff.rs` builds CFF programs byte by byte, name-keyed and
CID-keyed: every line and curve operator to the points it reaches, flex
in its four forms, a width taken off the first operator that clears
and an odd stem list after it refused, hint and counter masks of one
and two bytes skipped (holding a byte that would end the glyph), a
mask first carrying a width, `dotsection` passed over, local and
global subroutines by their bias (107, and 1131 from 1240) and one
that ends the glyph, a call past the depth, calls fanned out past the
operations, a stack past 48, a Top DICT past its bound, a CID-keyed
font drawing each glyph under its Font DICT's subroutines by FDSelect
ranges (twenty, found by halves) and by a byte a glyph,
its Font DICT's matrix alone and after the Top DICT's, CIDs through
charsets of format 0, 1 and 2 (a range past the glyphs naming none past
them) and through none (each CID its glyph), a name-keyed font's own
charset, glyphs named by standard and own strings and by ISOAdobe's,
an own copy of a standard name, thirty thousand own strings spelling a
name in one walk each, Expert charsets naming nothing, encodings of
format 0 and of ranges each with a supplement, encodings of another
format, past the bytes or by an operand that does not read unreadable
with the glyphs kept, a CID-keyed font's ignored, an OpenType
program's `CFF ` table and each version, duplicate and record its
directory refuses, a `FontMatrix` of reals, reals that do not hold and
one of many leading zeros, CharStrings offsets backwards and ending
before their data, each refusal by name, a sink that refuses, and two
thousand mutated programs of each keying and of an OpenType program,
named and encoded, read or refused without a panic.

`tests/fonts/mod.rs` is the TrueType encoder the tests of td's text
consumers share: real sfnt bytes with compact coordinates, flag runs,
both `loca` formats and both character-map formats, so no fetched font
takes part in an oracle. It is no test target of td-font's own; td-ui's
tests, td-widgets’ prose and renderer tests, td-page’s and td-web’s page-font tests,
td-compositor's `text.rs` tests (its recipe stages it flat as
`tests/fonts.rs`) and td-recipe-eval's screen oracles mount it by path.
It lives here because each of them already reads td-font, directly or
through a crate it reads, so mounting it widens no crate's readers in
the builder's reader graph.

## 4. Roadmap (not normative)

What td-pdf needs, each its own increment with its contract stated
here when it lands (td-pdf/DESIGN.md §8.2):

- CFF: built (§1, "CFF programs"), bare and in OpenType, named and
  encoded, and td-pdf draws its programs (td-pdf/DESIGN.md §6.4); td-pdf
  has no table of the Expert encoding, so a font encoded by it maps
  no code until td-pdf carries one.
