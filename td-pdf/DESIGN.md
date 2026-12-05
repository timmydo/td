# td-pdf

td's PDF reader: a bounded, `no_std` library over td-std, td-alloc and
td-inflate that takes a whole document as bytes and gives its objects,
its decoded streams and its pages. It opens no file, starts no thread,
reads no clock and fetches nothing.

§1 to §6 are the contract the crate holds today, and §9 how its tests
hold it there. §7 records the decisions the user made for what is
built on it. §8 is the roadmap: the interpreter, the viewer td-pdf-view
and how td-mail and td-web reach it. It is not normative; each
increment that builds part of it states its own contract here, or in
its own crate's design, when it lands, and settles the open questions
§8.8 lists.

## 1. Scope

Read for display: ISO 32000-2 (PDF 2.0), and every earlier version
through it, since 2.0 keeps their syntax. A document is read, never
written: no editing, saving, incremental update, form filling or
signing.

What a document carries beyond its pages' appearance is data the
library reports, never something it does:

- **No script runs.** No JavaScript, in any action, name tree or field,
  and no XFA, is read: the crate reads no action at all.
- **No reference leaves the document.** An external stream (a stream
  dictionary's `/F`) is refused. File specifications and actions are not
  read; when the interpreter reads links (§8.1), a URI action is
  reported to the caller as bytes, which the library never follows, and
  every action that would reach outside the document is ignored.
- **No embedded file is extracted**, and no multimedia, 3D or rich
  media is read.
- **No signature is validated.** A signed document is read as any
  other.

A document is hostile input: every count, offset, length, depth and
reference in it is checked before it is trusted, and a cycle anywhere a
reference can form one (page tree, `/Prev`, `/Length`, object streams)
ends at a bound rather than recursing.

## 2. Bounds the caller owns

The caller brings:

- the document's bytes, at most `MAX_INPUT`, held by the caller for the
  document's lifetime;
- a `td_alloc::Budget` for the document: its cross-reference index, its
  page list and every object resolved, which stay resolved until the
  document is dropped, since pages share them (fonts, resources, forms).
  Objects resolved before a refusal stay resolved. A resolution its
  caller's bound stops (work, budget, cancel) keeps nothing it parsed:
  the store is rewound to where that resolution began and every entry
  that pointed past it reads as unresolved again, so a caller that
  cancels and asks again does not grow the document's budget. The
  store's vectors keep their capacity, and with it their charge, at the
  peak they reached; so do the parse's scratch stack and frames. The
  document's budget therefore grows as pages are read, to at most the
  document's object graph and that peak, which its caller sizes;
- a budget for what one call decodes, the caller's own (a page's child,
  say): `Document::stream`'s bytes are charged there and return when the
  caller lets them go;
- a limit on each stream decoded: one given at open for the
  cross-reference and object streams the reader decodes for itself,
  and one with each stream the caller asks for. A stream's peak is more
  than its limit, since these are held at once: the stage before as its
  input (up to twice the limit, a vector's spare room counted); a Flate
  stage's own vector, grown by doubling and uncounted until it returns
  (twice the limit, three times while it moves); and after it a
  predictor's prior row (up to the limit) and its output, whose growth
  keeps the old storage charged while the new is taken (up to three
  times). A caller reckons a stream at eight times its limit, and its
  budget's spare room at that;
- a work allowance, `u64` units charged per byte lexed (white space and
  comments included), per byte a filter emits or returns undecoded and
  per dictionary entry looked through, so a small document that expands
  or loops is stopped by its cost, not its size;
- a cancel flag (`&AtomicBool`), read at every work charge (each token,
  every 64 KiB of filter output, each filter's input as a whole, each
  predictor row) and before every scan; the whole-file scans of repair
  and the search for a stream's end read it again every 1 MiB. Within
  one token, one run of white space, one filter's input before it
  emits, or one predictor row it is not read again: each of those reads
  no further than the work left pays for, which is what bounds it. No
  scan reads further than that. One inflation is the exception:
  td-inflate decodes a stream whole, so it reads neither cancel nor the
  budget's bytes while it runs, and is held instead to the stream's
  limit and the work left (§5). A caller sizes both for the memory it
  will spare one stream.

The library's own fixed bounds, each a `MAX_*` constant in the crate. A
bound that stops an operation is named in its refusal (`Error::Bound`);
the cross-reference chain and reference depth are met inside reading
and recovered from there, by repair and by reading the reference as
null (only the resolution that began a chain too deep reads as null;
the objects along it stay unresolved); a stream past `MAX_STREAM` is
the filter's limit; a page tree is read to `MAX_TREE_DEPTH`; and an
object number past `MAX_OBJECTS` is not indexed: an entry naming one
is dropped, and `N G R` with one is two integers and a keyword.
`Bound::Objects` is the store itself passing what a `u32` counts:
`Bound::Nesting`, `Bound::Filters`, `Bound::Pages` and `Bound::Input`
are the others a caller sees:

| Bound | Value | Why |
|---|---|---|
| `MAX_INPUT` | 256 MiB | the library's ceiling; its callers' own are lower (the portal's handoff 64 MiB, td-web's documents 16 MiB) |
| `MAX_OBJECTS` | 8 388 607 | ISO 32000 Annex C's indirect-object limit |
| `MAX_NESTING` | 64 | arrays and dictionaries within one object |
| `MAX_XREF_SECTIONS` | 256 | `/Prev` and `/XRefStm` chain |
| `MAX_FILTERS` | 8 | filters on one stream |
| `MAX_STREAM` | 256 MiB | one stream's decoded bytes |
| `MAX_PAGES` | 1 048 576 | pages in the tree |
| `MAX_TREE_DEPTH` | 64 | page-tree levels |
| `MAX_RESOLVE_DEPTH` | 8 | references followed within one another: a chain, an indirect `/Length`, an object stream's container |

A refusal returns every charge it took but the store's spare capacity
(above), which stays charged to the document, and the objects one call
resolved before its refusal, which stay resolved. An object whose read
fails for the document's fault (a parse that does not, a nesting past
its bound) is null, and what its failed read parsed is dropped with it.
Only a refused reservation
or budget charge is `Error::Resources`; work is `Error::Work`; cancel is
`Error::Cancelled`; each other refusal names what the document did.

## 3. Syntax and objects

The lexer reads ISO 32000-2 §7.2 and §7.3 over a byte slice: white
space and comments, numbers, literal and hexadecimal strings, names with
`#xx` escapes, arrays, dictionaries, `R` references and the `stream`
and `obj` keywords. Integers are `i64`, saturating at its range, and
reals `f64`; a number past either is the nearest it holds, as readers
do. A string's escapes, including octal and line continuations, are
decoded once, into the store.

Objects live in one store per document, not one allocation each. The
store is td-alloc vectors under the document's budget: nodes, bytes
(decoded strings and names) and the scratch a parse needs. A
container's children are contiguous nodes: while it is parsed they sit
on a scratch stack and move to the store when it closes, so a nested
container is a node index among them and parsing never recurses. A
value is a `Copy` handle (`Value`), read through the document
(`doc.object(value)`, `doc.get(dict, b"Kids", effort)`), so a caller
may hold many while the store grows. An indirect object is parsed into
the store when first resolved, and its cross-reference entry (§4) keeps
the node, so it is found there after; one met again while it is being
read, a reference to itself, is null. Every null resolves to the one
null (`Value::NULL`), and a dictionary entry whose value is null, or
resolves to null, reads as absent through every lookup (ISO 32000-2
§7.3.7); `Dict::entries`, which walks a dictionary as written, still
yields it. A dictionary keeps only entries keyed by a
name, so a stray value drops alone rather than shifting the entries
after it. A reference is resolved by its object number alone: its
generation is not compared with the entry's, as readers allow, so a
reference to a freed and reused number reads the object there now
(ISO 32000-2 §7.3.10 calls such a reference null; documents rarely
keep one, and a stale one more often means a writer's slip).

## 4. File structure

1. **Header.** `%PDF-` within the first 1024 bytes; what precedes it is
   skipped, and every offset is taken relative to it.
2. **Cross-reference.** `startxref` is sought in the last 4 KiB. Its
   section is a table or a cross-reference stream (`/W`, `/Index`,
   `/Size`), and each `/Prev`, and a hybrid file's `/XRefStm`, is
   followed; an entry a newer section gave is kept over an older one,
   and a hybrid file's stream entries over its own table's, which mark
   the stream's objects free; duplicates within one section settle in a
   fixed order. While sections are read nothing resolves through the
   index, which is not yet whole: a reference in a cross-reference
   stream's dictionary, whose values ISO 32000-2 §7.5.8.2 requires
   direct, reads as null. Object streams (`/Type /ObjStm`) are parsed
   whole when one of their objects is first resolved: each of their
   objects enters the store and the decoded stream is let go. A member
   its header places outside the data (past `/First` and the data's
   end) reads as null at once, and repair does not index it.
3. **Repair.** A missing or unreadable `startxref`, a section that does
   not parse, a cycle in the chain, an entry whose offset does not begin
   `N G obj` for its own number, a trailer's root that does not read as
   a catalog, or a catalog whose `/Pages` does not read as a
   dictionary, rebuilds the index once by a scan of the whole file for
   `N G obj`, the last definition of each number winning; reads each
   object found once, so that the members an
   object stream's header names join the index behind the direct
   objects, the later stream's winning a number two name; and takes the
   trailer from the last `trailer` dictionary, else the last
   cross-reference stream, with a `/Root`; with neither, the catalog is
   the last object of `/Type /Catalog`, a direct one, else the last
   among the object streams' members, "last" always by place in the
   file. Only `trailer` as a whole keyword is a trailer's: not a name's
   `/trailer`, not inside a word. An object that is where its entry says but does not parse is
   null, and no repair: a scan would find it no better. A document that
   cannot be repaired is refused (`Error::Structure`); a repair stopped
   by its caller's bound leaves the index as it was, so a later call
   with more can make it; one that finishes stays, even when the read
   that asked for it is then stopped. A catalog lookup that meets a
   repair reads the root the repair found, and a page-tree walk that
   meets one starts again over the rebuilt index from that catalog. A
   first subsection numbered from 1 whose first entry is object 0's
   free head is read from 0, as its writer meant.
4. **Streams.** A stream's data starts after its keyword's end of line.
   A `/Length` that is indirect is resolved within `MAX_RESOLVE_DEPTH`;
   one that does not land on `endstream` (allowing white space before
   it) is replaced by the distance to the next `endstream`, less the end
   of line before it; that search reads no further than the work left
   pays for.
5. **Encryption.** A trailer naming an `/Encrypt` dictionary, readable
   or not, is refused (`Error::Encrypted`) before the catalog is sought,
   since an encrypted document's object streams, where its catalog often
   is, cannot be read; it is a document's own refusal the viewer shows
   in place of its pages. Any trailer read naming one is enough: a
   section's, an older section's, a hybrid file's stream, or one a
   repair finds, at open or after it; once one has, the document reads
   nothing more, and no lenient reading passes the refusal. The
   standard security handler is on the roadmap (§8.6).

## 5. Filters

A stream's `/Filter` and `/DecodeParms` name a chain of at most
`MAX_FILTERS`, applied in order, each held to `MAX_STREAM` and the
caller's limit and charged as work; a stream returned as it is in the
document, with no filter or only an image filter, is held to the same
limit and charged the same:

- `FlateDecode`: td-inflate's raw reader over the data past the zlib
  header, so a stream with a bad Adler-32 or trailing bytes still
  decodes, as every reader allows; a truncated stream is refused.
  td-inflate grows its own vector through the budget's reservation
  admission, and its bytes are charged to the budget when it returns:
  until then they are held to the stream's limit and to the work left,
  so a small stream that expands stops at what its caller pays for.
  Every other filter writes into budgeted storage as it goes.
- `LZWDecode`: own decoder, codes MSB-first, `/EarlyChange` 1 by
  default.
- `ASCIIHexDecode`, `ASCII85Decode`, `RunLengthDecode`: own decoders;
  hex takes either case and white space, and a final odd digit is
  followed by 0.
- Predictors, after Flate or LZW: TIFF predictor 2 and PNG predictors
  10 to 15, with `/Colors`, `/BitsPerComponent` and `/Columns`; PNG's
  per-row filter byte governs whatever predictor from 10 up is named;
  any other predictor value leaves the data as it is. A row's working
  copy is no longer than the data, whatever the parameters claim.
- `DCTDecode`, `JPXDecode`, `CCITTFaxDecode` and `JBIG2Decode` end the
  chain undecoded: the stream layer returns the bytes before them and
  names the image filter, which only an image reader reads (§8.1);
  filters named after it are that reader's. A stream the reader decodes
  for itself (a cross-reference or object stream) that ends at one is
  no data of its own, and reads as unreadable.
- `Crypt` refuses that stream (`FilterError::Crypt`); a document that
  is encrypted is refused whole by its trailer (§4).

The inline-image abbreviations (`Fl`, `LZW`, `AHx`, `A85`, `RL`, `DCT`,
`CCF`) are read on any stream, as readers do. An unknown filter refuses
that stream.

## 6. Pages

`/Pages` is walked once, when the document opens, into a page list
under the document's budget: each page's object, its inherited
`/Resources`, `/MediaBox`, `/CropBox` and `/Rotate`, and its own
`/UserUnit` (ISO 32000-2 §7.7.3.3: the size of a user-space unit in
1/72 inch, 1 unless a positive finite number says otherwise), so a
viewer sizes a page truly at 100%. A node with no `/Type` is a pages
node if it has `/Kids` and a page if not; one of another type, a node
seen twice (by any of the object numbers a chain of references to it
passes through), or a depth past `MAX_TREE_DEPTH` is skipped. A repair
met during the walk restarts it from the repaired catalog; a repaired
index with no catalog refuses the document (`Error::Structure`). A box with a
side that is not finite and positive is no box. The crop box, clipped
to the media box, is the page's size.

## 7. Decisions the user made

What is built on this crate follows choices the user made when it was
designed, kept here because they bind the roadmap:

- **A viewer of its own, confined.** td-pdf-view is its own jailed
  application, the fourth static one on td's runtime (APPLICATIONS.md,
  "Per-application allowlists", which calls a fourth a decision), not a
  document type inside td-web or td-mail: confinement like td-web's,
  over rendering untrusted documents inside the programs that hold mail
  and browsing.
- **Encryption later.** The standard security handler is its own
  increment; until it lands an encrypted document is refused by name
  (§4).
- **Unembedded fonts.** The standard 14 and other unembedded fonts are
  drawn with the faces td-ui already pins, placed by the document's
  `/Widths`, rather than pinning Adobe's metrics or metric-compatible
  faces: no new pinned data, at the cost of lines drifting where a
  standard-14 font comes with no widths.
- **Foreign distributions first.** `./install-apps` on a foreign
  distribution (Guix, Debian, anything with a Wayland session) gives
  td-mail and td-web the viewer, needing nothing of the host desktop's
  file associations; that route comes before the one on td (§8.5).
- **This document's shape.** After design reviews that kept finding
  questions about increments not yet built, the user chose to hold this
  document to what is built and keep the rest as a roadmap whose open
  questions each increment settles (§8.8).

## 8. Roadmap (not normative)

### 8.1 The interpreter

Its bounds, beside §2's, as planned:

| Bound | Value | Why |
|---|---|---|
| `MAX_GSTATE` | 256 | `q` nesting on one page |
| `MAX_FORM_DEPTH` | 12 | form XObjects, Type 3 glyphs and tiling patterns within one another |
| `MAX_OPERANDS` | 64 | one operator's operands |
| `MAX_GROUPS` | 4 | transparency groups open at once |
| `MAX_COLOR_DEPTH` | 4 | colour spaces within one another (Indexed, Separation, DeviceN, Pattern) |
| `MAX_FUNCTION_DEPTH` | 8 | functions within one another (type 3 stitching) |
| `MAX_CALC_STACK` | 100 | a type 4 calculator's operand stack, as ISO 32000-2 Annex C gives |
| `MAX_CALC_STEPS` | 4096 | operators one type 4 evaluation runs |
| `MAX_TILES` | 65 536 | tiling-pattern cells painted for one fill, each also charged as work |
| `MAX_OUTLINE` | 65 536 | outline items, page labels or named destinations read |

A page's `/Contents`, one stream or an array whose
streams are joined at token boundaries, is lexed into a bounded operand
stack and played per ISO 32000-2 §8 and §9 into the caller's `Device`:
a trait whose calls are fill and stroke of a path under a transform,
push and pop of a clip scope, an image under a transform, a glyph, and
group begin and end. Graphics state (`q`/`Q`, `cm`, line width, cap,
join, miter limit, dash, `gs` with its `/LW`, `/LC`, `/LJ`, `/ML`, `/D`,
`/CA`, `/ca`, `/Font`) lives in the interpreter; the device is given
each primitive whole, with its colour already converted to RGBA. A clip
(`W`, `W*`) is the device's: each is pushed as its path, rule and
transform, and the device intersects the scopes it holds, popped as the
`q` that holds them is restored, so this crate computes no path
intersection and a device can keep a scope's mask across the primitives
inside it. An operator with operands of the wrong kind or count is
skipped, as readers do; an unknown operator is skipped; a `Q` with no
`q` is ignored, and the stack is unwound at the end of each content
stream and form.

An inline image (`BI` dictionary `ID` data `EI`) has no length but
PDF 2.0's optional `/L`, which is taken when it lands on `EI`. Without
it, its data runs to the first `EI` with white space before it and
white space or the end after it, the bytes after which lex as operators
rather than more data, as readers find it; the search is charged as
work and reads no further than the work left. Its dictionary's
abbreviations (`/W`, `/H`, `/BPC`, `/CS`, `/F`, `/DP`, `/IM`, `/D`, `/I`,
and the colour spaces `/G`, `/RGB`, `/CMYK`, `/I`) are read as ISO
32000-2 §8.9.7 gives.

A page that cannot be drawn whole is drawn as far as it can be: an
image whose filter is not read, a font with no usable program, or a
skipped operator leaves a gap, and the page reports which of those it
met (`Missing`) so the viewer can say what it did not show. Only a
resource or work refusal, cancel, or a document error stops a page.

**Colour.** DeviceGray, DeviceRGB and DeviceCMYK, the last by the naive
complement; CalGray and CalRGB as their device spaces; ICCBased as its
`/Alternate`, else the device space of its `/N`; Lab by CIE's formula
to sRGB; Indexed; Separation and DeviceN through their alternate space
and tint transform, within `MAX_COLOR_DEPTH`. Functions of types 0, 2,
3 and 4 are evaluated within `MAX_FUNCTION_DEPTH`, type 4's calculator
within `MAX_CALC_STACK` and `MAX_CALC_STEPS`. No ICC profile is read.
Lab's cube root and type 2's exponent are `powf`; type 4's `exp` (which
is x to the y), `ln`, `log`, `atan`, `sin`, `cos` and `truncate` need
`powf`, `ln`, `log10`, `atan2`, `sin_cos` and `trunc`, which `core`
lacks and which this crate may not take from std through td-alloc
(td-std/DESIGN.md). td-math, the crate td-svg and td-layout take theirs
from, has `sin_cos` and a private `trunc`; it exports `trunc` and gains
the rest in the increment that first needs them.

**Images.** Image XObjects and inline images, 1 to 16 bits per
component with `/Decode`, image masks, colour-key `/Mask`, stencil
`/Mask` and `/SMask`. JPEG goes through td-jpeg, which reads baseline
and progressive JPEGs of one and three components and always converts
three from YCbCr. Whether a PDF JPEG of three components is YCbCr is
its `/ColorTransform` where the stream's parameters give one, else its
Adobe APP14 marker's transform where it has one, else yes (ISO 32000-2
§7.4.8); one that is not is RGB, so td-jpeg gains an output of its
components untransformed, and reads APP14's transform, before such
images are drawn; until then they are `Missing` rather than drawn in
wrong colours. Its peak working memory is reckoned from its header
before decoding, as td-picture's plan does, and charged to the page's
budget; a JPEG past the page's room is `Missing`. Every refusal of
td-jpeg's but allocation (its 64 MiB input bound, axis, pixel and scan
bounds, corrupt data, and the forms it does not read: 12-bit,
arithmetic, lossless, hierarchical, multi-scan sequential, four
components) leaves the image `Missing`, as do JPX, CCITT and JBIG2
until a decoder for each is admitted.

**Transparency.** Constant alpha (`/CA`, `/ca`) and isolated groups by
opacity, at most `MAX_GROUPS` open at once, each a layer of the pixels
its bounding box covers within the tile being drawn, charged to that
tile's budget; a group past the bound is drawn
into its parent at its own opacity. Soft masks, blend modes other than
Normal and knockout groups are drawn as Normal with no mask and
reported `Missing`.

**Shading and patterns.** Tiling patterns, and axial and radial
shadings (types 2 and 3) as patterns and through `sh`. A tiling fill
paints at most `MAX_TILES` cells, each charged as work, so a step tiny
beside its area is refused at its cost, not after it. Function-based,
free-form, lattice and mesh shadings (types 1, 4 to 7) are `Missing`.

**Annotations.** A page's annotations draw their normal appearance
stream (`/AP /N`, by `/AS` where it is a dictionary) unless their `/F`
flags are Hidden or NoView, or Invisible for a type this crate does not
know (ISO 32000-2 §12.5.3); the Print flag is about paper and does not
govern the screen. A link annotation is reported to the caller with its
rectangle and its target: a page of this document, by `/Dest` or a
go-to action, or a URI action's bytes (§1).

### 8.2 Text and fonts

The interpreter keeps text state (`BT`/`ET`, `Tc`, `Tw`, `Tz`, `TL`,
`Tf`, `Tr`, `Ts`, the text and line matrices) and lays each shown
string's character codes as glyphs by the font's widths. The device is
given each glyph as a font, a glyph, its full transform (text matrix,
`Tz`, `Ts` and CTM: rotated, skewed or scaled alike), the text render
mode (`Tr`: fill, stroke with the line state, both, invisible, and each
with clip, whose glyphs join one clip scope at `ET`), and the
character's Unicode text where the font says it (below), so one pass
both draws and extracts; invisible text, as an OCR layer over a scanned
page is, is extracted and not drawn. The device draws a glyph's outline
as a path under that transform (`Rasterizer::fill` and `stroke`), not
through td-ui's scaled glyph masks, which take one scale and no larger
than 512 pixels.

**Font programs.** Mapping a code to a glyph needs the program's own
tables (a TrueType cmap and `post` names, a CFF charset and encoding),
and placing an unembedded font without `/Widths` needs a face's
advances, both inside the interpreter; drawing needs the outlines, in
the viewer. This crate cannot depend on td-ui, which is std-linked, so
both sides read programs through one `no_std` crate of their own,
td-font: sfnt tables and CFF read over `&[u8]` without allocating,
giving cmaps, names, advances and outlines into a caller's sink. Whether
td-ui's `sfnt` later moves onto it is td-font's own design's question:
td-ui depends on td-alloc alone, and its `sfnt.rs` is also mounted by
file into the control-plane evaluator, which can take no roster crate
(the compositor's direct-rustc build already compiles roster crates to
libraries, and could). td-font lands before the interpreter needs it.

**Fonts.**

- Simple fonts (`Type1`, `MMType1`, `TrueType`) map codes to glyphs
  through `/Encoding` (a base encoding of Standard, WinAnsi, MacRoman or
  MacExpert, and `/Differences`) and the font program's own encoding,
  charset or cmap, and place them by `/Widths`. Symbol and ZapfDingbats
  have built-in encodings of their own (ISO 32000-2 Annex D.5 and D.6),
  which their codes are read by when no `/Encoding` overrides them, so
  their characters are Greek, mathematical and dingbat ones, not Latin.
  A TrueType program's own cmap is read as readers do: (3,1) by Unicode,
  else (3,0) at `0xF000` plus the code, else (1,0) by the code, else the
  `post` table's glyph names.
- Composite fonts (`Type0`) read `Identity-H` and `Identity-V`, and an
  embedded CMap stream; other predefined CMaps need Adobe's CMap data,
  which td does not pin, and are `Missing`. Their CID fonts place
  glyphs by `/W` and `/DW`, and a `CIDFontType2`'s `/CIDToGIDMap`.
- `Type3` glyphs are content streams the interpreter plays itself,
  within `MAX_FORM_DEPTH`.
- Embedded programs are handed to the device as bytes with their kind
  (`FontFile2` TrueType, `FontFile3` `/Subtype` `Type1C`,
  `CIDFontType0C` or `OpenType`, the last carrying either `glyf` or a
  `CFF ` table; `FontFile` Type 1) with the glyph's id, both read
  through td-font, the interpreter for the mapping and the viewer for
  the outline (§8.4).

**Fonts a document does not embed.** The standard 14 and any other
unembedded font are drawn with the faces td-ui already pins: JetBrains
Mono for a fixed-pitch font or a Courier, Noto Serif for a serif font
or a Times, Noto Sans otherwise; Symbol and ZapfDingbats with what those
faces cover. Glyphs
are placed by the document's `/Widths`, unscaled, so a line keeps the
length its author set; a standard-14 font with no `/Widths` is placed by
the face's own advances, and its lines may be longer or shorter than
intended. This was the user's decision over pinning Adobe's metrics or
metric-compatible faces: no new pinned data, at the cost of that drift.

**Unicode.** A font's `/ToUnicode` CMap first; else the glyph name its
encoding gives, by `uniXXXX` and `uXXXX[XX]` forms and a table of the
glyph names the built-in encodings use, the Latin ones and Symbol's and
ZapfDingbats' (Annex D.2 to D.6), each with the character ISO 32000-2
shows for it, written in this crate's source from the standard; else
nothing, which draws but cannot be found or copied. That Unicode is also
how an unembedded Symbol or ZapfDingbats glyph is found in the
substitute face, whose cmap is by Unicode. A marked-content `/ActualText`
(`BDC` ... `EMC`) replaces the text of the glyphs inside it.

**Words and lines.** Documents often draw no space glyph: a word's end
is a `TJ` offset or a move. Text for find and copy gains a space where
the next glyph starts more than a fraction of the font size past where
the last ended, and a line break where it starts on another baseline,
as readers reckon it; the fraction is fixed when find lands (§8.7).

### 8.3 Outline and navigation

The document outline (`/Outlines`), page labels (`/PageLabels`) and
named destinations (`/Dests`, the `/Names` tree's `/Dests`) are read on
request, each under the document's budget, `MAX_OUTLINE` entries and
`MAX_TREE_DEPTH` levels, with a cycle in their sibling or kid links
ending the walk, for the viewer's contents pane and its links.

### 8.4 The viewer: td-pdf-view

td-pdf-view is a td-ui program, its own crate with its own design
document when it lands. Its contract with this crate:

- It implements `Device` over td-ui's coverage rasterizer
  (`td_ui::coverage::Rasterizer`, `td_ui::stroke`), not td-page's
  vector painter, whose display list is built only from SVG text and
  holds no images or glyphs. It composites what the rasterizer covers
  itself, through `td_ui::coverage::Spans`, keeps the clip scopes §8.1
  pushes as masks, and samples images under an arbitrary transform with
  a sampler of its own.
- Glyph outlines come from the program bytes §8.2 hands over, read
  through td-font (§8.2): TrueType as embedded subsets are (glyphs by id
  with no Unicode cmap, the (3,0) and (1,0) cmaps of formats 0, 4 and 6,
  `post` glyph names, no `hhea` or `hmtx`, whose widths the document
  gives), and CFF alone or in an OpenType program. Type 1 comes later.
- A window reads one document (whether one process serves one window or
  several is §8.5's choice on td). Its render thread owns the document's
  bytes, read into storage charged to the document's budget, and the
  `Document` that borrows them, for the document's lifetime; the window
  asks it for tiles at a scale and zoom, the outline, a find, and gets
  them back, so the `&mut Document` is never shared and the window
  never waits on a render. Each request carries a child budget, a work
  allowance and a cancel flag the window sets when the view moves on.
- A page is interpreted once into a display list the render thread keeps
  for the pages near the view, under a cache budget of its own; tiles
  are painted from it, so panning does not decode a page's content,
  fonts and images again per tile. Decoded images and font programs are
  kept with the list and charged to the same cache, which lets the
  oldest pages go when it is full.
- It reads the document from a path or from standard input (`-`) and
  opens no other document: a link to a page moves the view; a URI is passed
  to the program's opener only when the person activates it (on td,
  a td-open packaged with it, as mail's and news's are, counted in its
  task bound and allowlist). Like every td-ui program it also reads its
  pinned faces and its theme file.
- Its memory is the document's bytes; its object store (§2); eight
  times one stream's limit (§2); the image decoder's reckoned peak
  (§8.1); the page cache; the tiles held, and their group layers (§8.1);
  the rasterizer's scratch; td-ui's window buffers (three, of the
  window's size), its pinned faces and their atlases. The budgets it
  chooses fit within its jail's cap on td (§8.5).

### 8.5 Reaching the viewer

td-mail and td-web open a PDF in td-pdf-view in both configurations
(APPLICATIONS.md §X, "The two-configuration rule"), by one rule: a
document is a PDF when its declared type says so (a mail part's or a
reply's `application/pdf`, its type and subtype compared without case
and its parameters ignored, or `application/octet-stream` with a name
ending `.pdf`) and its first 1024 bytes hold `%PDF-`. A signature alone
is never enough, so an HTML digest or a text attachment that mentions
`%PDF-` is never sent there. td-mail's saved-attachment response gains
the part's declared type, which it does not carry today. td-web never
opens one on its own: a PDF reply shows its "not shown" page
(td-web/DESIGN.md §5) with an action to open it, and only that action,
the person's, does.

**On a host.** The configuration the user asked to work first:
`./install-apps` on a foreign distribution (Guix, Debian, anything with
a Wayland session) gives td-mail and td-web the viewer, needing nothing
of the host desktop's file associations.

- td-pdf-view is a companion `td-net launch` names to td-mail and
  td-web (APPLICATIONS.md §X.7), installed once in `~/.local/lib/td`;
  `~/.local/bin/td-pdf-view` is a link to that file for direct use. Today
  `install-apps` refuses a program that is both a companion and in
  `~/.local/bin`, and §X.7 says a companion is linked nowhere: the
  landing that installs it amends both.
- A launch of td-mail or td-web passes the
  companion's path in `TD_PDF_VIEWER`, removed from the environment
  when it is absent, so a variable left in the caller's shell never
  names another build's; how a launch by path, and td-mail run
  without the launch, keep that true is open (§8.8).
- The launch gives an application a private runtime directory that is
  swept when it ends. The viewer is given the session's own
  `XDG_RUNTIME_DIR` back, so its opener reaches the session's and a
  viewer outliving the program that started it keeps working. The launch
  is meant to pass the session's directory to td-mail and td-web as it does to
  td-agent (`TD_AGENT_SESSION_RUNTIME`, trusted only from the launcher
  td-agent verifies), under the same rule and scrubbed when absent;
  the spawning program hands it to the viewer, and nothing else. A
  launch by path does not pass td-agent's check today (§8.8).
- The spawning program removes `WAYLAND_SOCKET` from the viewer's
  environment, as td-ui's opener does for what it runs: that descriptor
  is its own connection, and the launch sets no `WAYLAND_DISPLAY` beside
  it; where the compositor gave only that descriptor, the viewer has no
  display to name (§8.8).
- Given `TD_PDF_VIEWER`, td-mail opens a PDF attachment it saved with
  it, and every other attachment with `$OPENER` or `xdg-open` as now.
  td-web runs it with `-` and writes the kept body to its standard input
  from a thread of its own, which holds a shared handle of the body and
  its charge until it has written it or the viewer has gone, and reaps
  the viewer; the window never waits on it, and the body is to stay kept for
  Ctrl+S, which today consumes it (§8.8). Without the variable, both
  behave as they do today. The
  viewer runs unjailed as the caller, as every §X.7 program does.

**On td.** td-pdf-view is a static application on td's runtime, the
fourth after mail, news and web (APPLICATIONS.md, "Per-application
allowlists", which calls a fourth a decision: the user made it, for
confinement like td-web's over rendering inside td-web or td-mail), with
no network, no fetch service and no file of the human's but the document
it is handed.
How a document reaches it is not settled, and is decided in the design of
its own increment (§8.7), amending what it must. What binds that design:

- **Starting.** The portal finds a handler already on the session bus
  and cannot start a service-account application, which only root's
  `td-authd application-start` can (APPLICATIONS.md §E). Either the
  viewer is a service with a bus intake, as td-web's `org.td.web.*` is,
  taking a document per window, or the portal gains a request that
  `td-authd` starts it with one: a new admission either way.
- **Handoff.** `OpenFile` takes a regular file its caller opened by path
  and copies it, with positioned reads, into a handoff directory: a pipe
  is refused, and accepting one would let a client stall the portal by
  holding it open. It carries a descriptor and no type, so the caller
  names the handler (as `td-open --with` and the portal's `td.handler`
  do), and the portal still checks the signature. Firefox's `~/Opened`
  is the one writable handoff view (UNSAFE.md §16, td-authd's portal
  files); a viewer's own amends those.
- **td-web.** td-web calls no portal and forbids `unsafe`, so it cannot
  pass a descriptor itself. Its route is through a file in its own
  private `/tmp`, as td-news writes its digest, opened through a td-open
  packaged with it, which sends a file it opened by path; no grant of
  the human's files is needed. That amends td-web/DESIGN.md ("calls no
  portal") and its recipe.
- **Amendments.** WORKLOADS.md's ledger (an account of the carried
  block); UNSAFE.md §9's set of static-application allowlists and
  APPLICATIONS.md's "Per-application allowlists"; APPLICATIONS.md §E's
  `OpenURI` and `OpenFile` handler set; and the boot check of the
  application filter (`--probe-application-filter`).
- **Resources.** Its jail's `memory-high` and `memory-max` cover §8.4's
  memory at the portal's 64 MiB handoff limit.

### 8.6 The standard security handler

The handler is its own increment (§7), from revisions 5 and 6. What it
needs is known:

- **Per-object keys and origins.** Handlers through revision 4 derive
  each object's key from its number and generation (ISO 32000-2
  §7.6.2); in every revision, 5 and 6 too, strings are decrypted where
  they are parsed, except in the
  `/Encrypt` dictionary, the trailer's `/ID`, cross-reference streams
  and the members of an object stream (whose container is decrypted
  whole). So the index keeps each entry's generation, and the store's
  parse takes the object's identity and origin when the handler
  exists; neither is there today.
- **Primitives.** Revision 6 (PDF 2.0, AES-256) needs SHA-256, -384
  and -512, which td-primitives has; AES-128 CBC, which its key
  derivation (Algorithm 2.B) runs every round; and AES-256 CBC and
  ECB (the data and the `/Perms` check; ECB on one block is the
  standalone AES td-primitives keeps out on purpose). Revision 5, the
  deprecated single-pass SHA-256 form of AES-256, needs the same AES.
  Revisions 2 to 4 need MD5 and RC4 for their keys whatever their
  stream cipher (`/U` and `/O` are computed with them even for AESV2),
  and AES-128 CBC for AESV2's data. Where each lives is open (§8.8):
  td-primitives admits a primitive with its consumer named and an
  outside known-answer source, records an exception for output released
  unauthenticated, and forbids branches and addresses that depend on a
  secret, which RC4's table and Algorithm 2.B's rounds both do. Without
  RC4, revisions 2 to 4 all stay refused. Revisions 5 and 6 come first.
- **Crypt filters.** `/StmF`, `/StrF` and `/EFF`, the `/Identity`
  filter that leaves streams or strings as they are, and
  `/EncryptMetadata false`, are read as ISO 32000-2 §7.6.6 gives.
- **Work.** Algorithm 2.B's rounds depend on the data (64 at least,
  each up to 64 KiB hashed and encrypted), so each is charged as work
  like any other byte.
- **Passwords.** A document whose user password is empty opens as
  any other. One that needs a password is the viewer's to ask for, in
  its own window; the reader takes the password's bytes from its
  caller and keeps no copy past the key it derives.
- **Boundary.** td-primitives is std-linked, so decryption sits behind
  a trait the caller implements and this crate stays `no_std`.

### 8.7 Increments

Each a reviewed commit that passes on its own:

1. td-font (§8.2), with its own design; td-math's functions §8.1 needs;
   td-jpeg's untransformed output; each in its own crate's increment.
2. Interpreter, colour, images, TrueType text, standard-font
   substitution; the device trait and golden-image tests of a reference
   painter.
3. td-pdf-view, run on a host as `td-pdf-view FILE`.
4. CFF fonts.
5. The host route (§8.5): the companion install, `TD_PDF_VIEWER`, the
   session's runtime directory, and td-mail and td-web opening PDFs.
6. The route on td, from its own design (§8.5).
7. Find, selection and copy, with td-web's bounds on a find's scratch
   and a copy's size as the model.
8. Then, in order: the standard security handler from revisions 5 and
   6, Type 1 fonts, soft masks and blend modes, the remaining shadings,
   CMYK JPEG, and JPX, CCITT and JBIG2.

### 8.8 Open questions

Raised in review of this roadmap and left to the increment that builds
the part they concern:

- **Host launch trust.** td-agent trusts `TD_AGENT_SESSION_RUNTIME` only
  from a launcher beside it, which a launch by path is not; how td-mail
  and td-web, launched by name or by path, come by the session's runtime
  directory and a `TD_PDF_VIEWER` a shell cannot leave behind; and how
  the viewer reaches a compositor that gave the launch only
  `WAYLAND_SOCKET`, with no display name to fall back on.
- **td-web's kept body.** Ctrl+S consumes it today, on a host and on td
  alike; opening a PDF and saving it both need it held as a shared
  owner, and an order for the two.
- **td-web on td.** A copy in td-web's private `/tmp` is charged to its
  memory cap, already near full, and must be unlinked once the portal
  has copied it; a writer thread and td-open child count against
  `pids-max`.
- **Flate and the budget.** td-inflate's output is uncounted until it
  returns; whether td-inflate gains a bounded interface, or a caller's
  stream limit is held within its budget's room, so a small bomb cannot
  pass a page budget's bytes before it is refused.
- **Algorithm 2.B and td-primitives.** Revision 6's key derivation picks
  its hash and its end from secret bytes, against td-primitives' rule
  that no branch depends on a secret, and its AES rounds need the
  standalone AES that crate keeps out on purpose: an exception there, as
  `bcrypt_pbkdf` has, or another home; a change to td-primitives also
  amends `builder/src/crypto_policy.rs`.
- **td-font and td-ui.** td-ui depends on td-alloc alone, and its
  `sfnt.rs` is mounted by file into the control-plane evaluator, which
  cannot take a roster crate; td-font's own design decides how they
  share code, if at all.
- **Amendments on td.** Beyond §8.5's list: td-authd/DESIGN.md's portal
  handoff, UNSAFE.md's td-portal and td-authd sections if either gains
  authority, APPLICATIONS.md §A.0 and §W.6, and td-web/DESIGN.md §1, §3,
  §5 and §7.
- **The portal's check.** The signature is read from the first bytes the
  portal copies, not a separate read of the caller's descriptor, and
  before anything kept is evicted or 64 MiB of something else copied.
- **td-mail's opener.** It runs `$OPENER` with one argument and no
  word-splitting, keeps `WAYLAND_SOCKET`, and shares its download
  response with its command-line mode; naming a handler needs its opener
  to change.
- **Shared resources.** Fonts and image XObjects shared across pages are
  decoded again per page unless the viewer's cache keys them by object
  number.
- **Rasterizer bounds.** Tile sides within td-ui's 8192-pixel band, an
  edge limit counted in the viewer's memory, and a fill refused for its
  edges or work leaving that primitive `Missing` rather than the page.
- **Recursion.** Tiling patterns join forms and Type 3 glyphs under
  `MAX_FORM_DEPTH`; td-font bounds composite-glyph depth and CFF
  subroutine depth.

## 9. State

Built: §1 to §6, with `Document::open`, resolution, `Document::stream`
and the page list. The tests write their documents byte by byte
(`src/tests/`): tables, cross-reference and object streams, a hybrid
file, incremental updates, each repair, wrong and indirect lengths,
filter chains, encryption in each trailer it can be named in, page-tree
cycles and depth, every refused reservation, byte of budget and unit of
work stepped from nothing, a refusal on a live document keeping nothing,
cancel, and every prefix of each document and thousands of mutations of
it, none of which may panic. `tests/confinement.rs` holds the sources to
`no_std` and no `unsafe`, the manifest to its three siblings, and the
bounds to this document's table.
