# td-pdf

td's PDF reader: a bounded, `no_std` library over td-std, td-alloc,
td-font, td-inflate, td-jpeg and td-math that takes a whole document
as bytes and gives its objects, its decoded streams and its pages. It
opens no file, starts no thread, reads no clock and fetches nothing.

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
  budget's spare room at that. An image's data alone may pass the limit
  (§6.3);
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
  will spare one stream. A JPEG is the other: td-jpeg decodes one whole
  under its own bounds, so its memory and work are charged before it
  starts (§6.3).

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
are the others a caller sees. The interpreter's bounds (`MAX_GSTATE`,
`MAX_FORM_DEPTH`, `MAX_OPERANDS`, §6.2's colour and function bounds,
§6.4's `MAX_FONTS`, §6.1's `MAX_GROUPS` and §6.6's `MAX_TILES`) end
part of a page, never the page: what they skip is reported as
`Missing` (§6.1):

| Bound | Value | Why |
|---|---|---|
| `MAX_INPUT` | 1 GiB | the library's ceiling; its callers' own are lower (td-pdf-view's an eighth of the memory, the portal's handoff 64 MiB, td-web's documents 16 MiB) |
| `MAX_OBJECTS` | 8 388 607 | ISO 32000 Annex C's indirect-object limit |
| `MAX_NESTING` | 64 | arrays and dictionaries within one object |
| `MAX_XREF_SECTIONS` | 256 | `/Prev` and `/XRefStm` chain |
| `MAX_FILTERS` | 8 | filters on one stream |
| `MAX_STREAM` | 256 MiB | one stream's decoded bytes |
| `MAX_PAGES` | 1 048 576 | pages in the tree |
| `MAX_TREE_DEPTH` | 64 | page-tree levels |
| `MAX_RESOLVE_DEPTH` | 8 | references followed within one another: a chain, an indirect `/Length`, an object stream's container |
| `MAX_GSTATE` | 256 | `q` nesting on one page |
| `MAX_FORM_DEPTH` | 12 | form XObjects, Type 3 glyphs and tiling patterns within one another |
| `MAX_OPERANDS` | 64 | one operator's top-level operands |
| `MAX_COLOR_DEPTH` | 4 | colour spaces within one another (Indexed, Separation, DeviceN, ICCBased's alternate) |
| `MAX_FUNCTION_DEPTH` | 8 | functions within one another (type 3 stitching, arrays of functions) |
| `MAX_CALC_STACK` | 100 | a type 4 calculator's operand stack, as ISO 32000-2 Annex C gives |
| `MAX_CALC_STEPS` | 4096 | operators one type 4 evaluation runs |
| `MAX_FONTS` | 256 | fonts one page holds read at once |
| `MAX_GROUPS` | 4 | transparency groups open at once |
| `MAX_TILES` | 65 536 | tiling-pattern cells painted for one fill, each also charged as work |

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
  names the image filter, which only an image reader reads (§6.3);
  filters named after it are that reader's, and an image reader reads
  none (§6.3). A stream the reader decodes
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

### 6.1 Drawing a page

`Document::draw_page(page, device, budget, limit, effort)` plays a
page's content into the caller's `Device` and returns what it met and
did not draw (`Missing`). It works in default user space, the current
transform starting at the identity: the device maps the page's crop
box, `/Rotate` and `/UserUnit` to its own pixels. `/Contents`, one
stream or an array of them, is decoded (each within `limit`, charged to
`budget`) and the parts joined with a newline between (which also ends
a comment a part ends in), each part charged as work, so an operator's
operands may begin in one part and end in the next; a part that is not
a stream, or ends at an image filter, is `Missing::RESOURCE`. The
interpreter's storage (operands, the path, the state stack, dash
arrays) is charged to `budget` too, and its tokens are charged as work
as the lexer charges any (§2).

The device is given each primitive whole: `fill` (a path, its rule,
the current transform and an RGBA colour), `stroke` (a path; its
`Line`, the width, cap, join, miter limit, dash and phase in the space
the transform maps from; the transform; the colour), `push_clip`,
`pop_clip`, `image` (§6.3), and `glyph`, `push_text_clip` and
`advance` (§6.4), `begin_group` and `end_group` (below), and `shade`
(§6.6). Paths are
`Segment`s: move, line, cubic curve and
close; `re` is a move, three lines and a close; a rectangle whose
corners are
not finite is no rectangle. A closed subpath closed again is unchanged,
and a segment after a close begins a new subpath at the closed one's
start (ISO 32000-2 §8.5.2.1). A path with nothing past its moves is
not painted. Colours are sRGB with straight alpha: DeviceGray,
DeviceRGB, and DeviceCMYK by the naive complement (each of red, green
and blue is one less the sum of its complement and black, at least
zero), components held to 0..1; the alpha is the state's `/ca` for
fills and `/CA` for strokes. A line width of zero is the thinnest line
the device draws. A fill or a clip closes each open subpath; a stroke
leaves one open. A dash set again at one depth replaces the one before
it in the interpreter's storage rather than adding to it.

Operators read: the graphics state (`q`, `Q`, `cm`, `w`, `J`, `j`,
`M`, `d`, `ri`, `i`, and `gs` with `/LW`, `/LC`, `/LJ`, `/ML`, `/D`,
`/CA`, `/ca`, and `/Font` as §6.4's `Tf`); path construction (`m`,
`l`, `c`, `v`, `y`, `h`, `re`);
painting (`S`, `s`, `f`, `F`, `f*`, `B`, `B*`, `b`, `b*`, `n`);
clipping (`W`, `W*`, applied once the painting operator that ends the
path has painted, as ISO 32000-2 §8.5.4 has it); device colour (`g`,
`G`, `rg`, `RG`, `k`, `K`, and `cs`, `CS`, `sc`, `scn`, `SC`, `SCN` in
the three device spaces, each starting black); form XObjects (`Do`);
marked content (`MP`, `DP`, `BMC`, `BDC`, `EMC`, §6.4's `/ActualText`;
`DP` and `BDC` a name and a name or dictionary); and compatibility
sections (`BX`, `EX`). Text is §6.4's. Images are §6.3's, an image
not drawn
`Missing::IMAGE`; a shading or pattern this reader does not paint
`Missing::SHADING` (§6.6); colour other than the
device spaces is §6.2's; a `gs` soft mask other than `/None`, a blend
mode other than Normal or Compatible (the first of an array,
resolved), or a knockout group, `Missing::TRANSPARENCY`;
an absent or wrong resource `Missing::RESOURCE`. Soft masks and
other blend modes are drawn as §8.7 brings them.

An operator with operands of the wrong kind or count is skipped
(`Missing::OPERATOR`), as is one unknown outside `BX` ... `EX`, and one
whose operands syntax broke (an unmatched `]` or `>>`, a brace, an
operator inside an array); `BI`, `BX` and `EX`, which take no operands
and govern how what follows is read, still run after operands lost so.
`l`, `c` or `y` with no current point starts the path at its first
point; `v` with none is ignored; a `Q` with no `q` saved in the stream or form it is in is ignored, so a form
restores no state its caller saved. A `q` past `MAX_GSTATE`, an
operator with more than `MAX_OPERANDS` top-level operands, and operands
nested past `MAX_NESTING` are skipped (`Missing::BOUND`). Clips are the device's:
each `W` or `W*` is pushed once its path is painted, a `Q` pops those
pushed since its `q`, and the stack is unwound at the end of each
content stream and form and at the end of the page, so every push has
its pop, whatever stopped the page: a clip's count goes down as each
pop is made, so a pop the device refuses is made again when the page
unwinds, and the error first met is the one returned.

A form XObject is drawn within a saved state of its own: its `/Matrix`
(the identity unless six finite numbers) concatenated, its `/BBox`
pushed as a clip (a form with none is `Missing::RESOURCE` and drawn
unclipped), its own `/Resources` or else those it was drawn with, and
its content played a level deeper; past `MAX_FORM_DEPTH` a form is not
drawn (`Missing::RESOURCE`), which ends one that draws itself. A
PostScript XObject is not drawn, as no reader draws one. A form's
unpainted path and pending clip end with it.

A form whose `/Group` is a transparency group (ISO 32000-2 §11.6.6)
is drawn as one layer: `Device::begin_group`, under the form's
transform, with its `/BBox` and the current fill alpha, before its box
clip is pushed; its contents at full opacity; `end_group` once its
clips are popped, as part of restoring the state that opened it, so a
pop the device refuses leaves the group open for the unwinding to end
after it and groups and clips always nest. At most `MAX_GROUPS` are
open at once; one past it plays into its parent at the current fill
alpha, its strokes too (`Missing::BOUND`). Isolated and not are drawn
alike, which Normal blending makes the same; a knockout group is drawn
as a plain one (`Missing::TRANSPARENCY`, once its stream decodes). A
page's own `/Group` is not read.

An inline image (`BI` dictionary `ID` data `EI`) is read past: its
data begins after the one white-space byte that ends `ID`. Where its
`/L` (or `/Length`) lands inside the stream, the data it passes over
is charged first, so work that runs out before it is `Error::Work`
rather than a search that could take an `EI` inside the data; then the
white space after it, a mebibyte at a time, reading cancel each time,
no further than the work left;
and if `EI` follows, the data ends there. Otherwise it runs to the
first `EI` with white space before it and white space or the end after
it, searched from the data's start and charged a mebibyte at a time
(reading cancel again), `EI` included, no further than the work left
(else `Error::Work`). Cancel is read before either.

Only a resource or work refusal, cancel, a document error or the
device's own error stops a page; every other fault is a gap the
returned `Missing` names.

### 6.2 Colour and functions

`cs` and `CS` take a device space or `/Pattern` by name, else a space
the resources' `/ColorSpace` names; its initial colour (ISO 32000-2
§8.6: zero, but black in DeviceCMYK, the first entry in Indexed, and
full tint in Separation and DeviceN; Lab's a* and b* held to their
range) is converted at once. `sc` and `scn` (`SC`, `SCN`) take exactly
the space's components and convert them to sRGB, each held to 0..1:

- DeviceGray, DeviceRGB, and DeviceCMYK by the naive complement (§6.1);
- CalGray and CalRGB as the device spaces they stand for; no CIE
  parameter of theirs is read;
- ICCBased by its `/Alternate` where that has its `/N` components,
  else the device space of `/N` (1, 3 or 4; any other is no space); no
  profile is read;
- Lab by CIE's formula to XYZ relative to its white point, scaled to
  D65's white, then the sRGB matrix and transfer curve, L* held to
  0..100 and a* and b* to `/Range` (-100..100 by default);
- Indexed by its table (a string or a stream) at the index rounded and
  held to `hival` (0..255), each byte onto its base's component range
  (Lab's L* 0..100 and its a* and b* range, an ICCBased space's
  `/Range`, else 0..1); the base is any space but Indexed and Pattern;
- Separation and DeviceN through their tint transform, whose outputs
  must be the alternate's components; the alternate is a device or
  CIE-based space, never a special one. A Separation of the colorant
  `/None`, or a DeviceN all of whose colorants are, marks nothing: its
  fills and strokes are not drawn, though a clip still clips; so does
  an Indexed space over one, or an ICCBased space whose alternate is.

Spaces nest within `MAX_COLOR_DEPTH`. A space that does not hold
together, a table too short for its index, a function that cannot be
evaluated, or a colour that is not finite (a Lab range past what
binary64 holds overflows) is `Missing::COLOUR`, painting in black; so
is a space this reader does not convert, whose components are then any
count of numbers. A component that is not finite is no colour, rather
than the range's end clamping would make of it. The device is never
given a colour that is not
finite.

Functions (ISO 32000-2 §7.10) are evaluated where colour needs them:
each input finite and held to its `/Domain`, each output to its
`/Range` where there is one (a pair for each output, no more and no
fewer), and a result that is not finite is no result, before the range
could clip it. Interpolation halves a span past what binary64 holds,
so a result within it is found. An optional
array that is there and not what it should be (`/Range`, `/C0`, `/C1`,
`/Bounds`, `/Encode`, `/Decode`) makes no function rather than taking
its default. Type 0 reads its samples (1 to 32 bits, most significant
first, every sample its `/Size` names present) and interpolates
multilinearly over at most 8 inputs, its 2^m corners charged as work;
type 2 is `C0 + x^N (C1 - C0)`; type 3 stitches at most 256 functions
by `/Bounds`, in order within the domain, and `/Encode`, the encoded
input finite; type 4 runs a calculator program (its braces matched,
nested within `MAX_NESTING`, its reals with an exponent read as
PostScript writes them) with every operator of §7.10.5, PostScript's
integer and real kinds kept apart (integer arithmetic that overflows
goes real; comparisons and `cvi` keep integers exact; a boolean is
unequal to a number; `bitshift` shifts zeros in; `round` takes a half
up without rounding twice; `atan` is at least 0 and below 360), within
`MAX_CALC_STACK` and `MAX_CALC_STEPS`, each step charged as work; an
operator's error (an underflow or overflow, a wrong operand, division
by zero, a root or logarithm out of its domain) is no result. An array
of one-output functions, at most 32, gives their outputs in order; a
part of more outputs makes no function. Functions nest within
`MAX_FUNCTION_DEPTH`. A function's stream is decoded within the page's
limit and budget each time it is evaluated; td-math gives `pow`, `ln`,
`log10`, `atan2`, `sin_cos`, `sqrt`, `floor`, `ceil`, `round` and
`trunc`.

### 6.3 Images

An image XObject (`Do`) or an inline image (`BI` ... `EI`) is read into
eight-bit RGBA with straight alpha and given to the device's `image`
whole, with the current transform, which maps the unit square onto the
page, the image's top row along y = 1 (ISO 32000-2 §8.9.4). Its
pixels' room is taken first, by a charge on the page's budget, whose
parents count too, let go without allocating: an image past it is a
gap, and its data is not decoded. Then its pixels are charged as work,
before anything is decoded or filled, so an image that turns out
broken costs what it claims; the pixels are allocated last. An image that
memory does not suffice for, wherever in its reading that shows and
whether the budget or the allocator refuses, gives back what it held and is
a gap, and the page goes on; only a spent allowance of reservations, the
page's or the document's, stops the page, `Error::Resources`.
The caller's stream limit does not hold an image XObject back: where the
rows its size declares (each with a predictor's tag, and 4 KiB of padding
after the last) are more, the data may decode to them, within
`MAX_STREAM`, if the budget has room for three such buffers beside the
pixels. Each filter then takes that room once and does not grow. The room
only decides whether to try: a chain may hold more, as a PNG predictor
with wide columns after another filter does, and is then a gap for want
of memory. Data that goes on past the rows is a gap.

- **Inline images.** The dictionary is read from the content into a
  table of at most 256 items, nested within 8, not the document's
  store, so a page of many does not grow the document. Keys and values
  in turn, `#` escapes decoded; a stray value that is no key is passed
  over whole, and a null value is absent. Its abbreviations (`/W`,
  `/H`, `/BPC`, `/CS`, `/IM`, `/D`, `/F`, `/DP`, `/L`, and `/G`,
  `/RGB`, `/CMYK`, `/I`) are read as §8.9.7 gives; the colour space
  abbreviations are inline images' alone, so an XObject's `/G` is the
  resources'. Its colour space is a device space's name, a name the
  resources' `/ColorSpace` defines, or an Indexed array over either
  (never itself Indexed) with its table in the content, each byte onto
  the base's component range (§6.2). Its data, found as §6.1 finds it
  (`/L` read only from a dictionary that read whole), goes through its
  filters as a stream's does, within the page's limit and `MAX_STREAM`;
  an image filter must end them. Content that ends before `ID` is a gap.
- **Samples.** 1, 2, 4, 8 or 16 bits a component, rows padded to a
  byte; data short of its rows, or an index past what binary64 or a
  `usize` counts, reads as zeros. Each component goes through its
  `/Decode` pair (by default an Indexed space's index range, else the
  space's component ranges, §6.2: 0..1, Lab's, ICCBased's `/Range`),
  interpolated so a span past binary64 is no overflow, into the image's
  space and through §6.2 to sRGB. A space of one component at eight
  bits or fewer is read through a table of its codes, each converted
  when first met (so a code no pixel uses is never converted); any
  other remembers the last pixel's colour. Every pixel, and every
  colour converted, is charged as work. A colour that cannot be
  converted makes the image a gap.
- **Image masks.** `/ImageMask true` is one bit a sample, painted in
  the fill colour at the fill's alpha where the sample is 0 (or 1 under
  `/Decode [1 0]`).
- **Masks.** An image XObject's `/SMask` is read as greyscale whatever
  it names (one that says it is an image mask is none), at any size,
  its values the image's alpha at the nearest of its pixels, and its
  `/Matte` taken back out of the colours (§11.6.5.3) in sRGB after they
  are converted; else its `/Mask`: a stencil, which must be an image
  mask, its paint the alpha, sampled alike, or a colour key's ranges of
  raw samples that leave a pixel out. A mask that cannot be read, or that
  memory does not suffice for, leaves the image opaque; a mask's own
  masks are not read. The fill's alpha
  (`/ca`) multiplies the image's.
- **Nothing.** An image mask painted in `/None` colorants, or an image
  whose own space is one (§6.2), marks nothing and is no gap.
- **JPEG.** `DCTDecode` is eight bits a component and never an image
  mask, and must end its filters. It goes through td-jpeg, whose frame
  must be the image's size and component count. Three components are
  YCbCr as the Adobe APP14 marker's transform says where it has one (0
  is RGB, any other YCbCr, as libjpeg reads it), which overrides
  `/ColorTransform` (Adobe Technical Note 5116), else as
  `/ColorTransform` says, else YCbCr (§7.4.8); YCbCr is `decode`d, RGB
  `decode_untransformed`. td-jpeg runs whole once started, so before it
  reads even its header, the building of its Huffman tables (64 Ki
  entries for each a stream defines, at most 32, counted as the most
  each DHT segment's length holds at 17 bytes a definition, once for
  the header and once to decode) is charged as work;
  its tables (2 MiB), its peak as td-picture reckons one (a progressive
  frame's coefficients beside its planes) and its RGB are charged to
  the budget, each refused charge a gap; and its samples and
  coefficients are charged as work. Its RGB stays charged while the
  image is read; an allocation of td-jpeg's own refused is a want of
  memory like any other, a gap.
- **Gaps.** JPX, CCITT and JBIG2 data, a JPEG td-jpeg does not read, a
  size of zero, a width that is not 1, 2, 4, 8 or 16 bits, a space that
  is not one, and any fault of the document's in reading an image (a
  filter that does not decode, an object that does not parse) are
  `Missing::IMAGE`: only the caller's bounds and encryption stop the
  page there. So it is for functions' sample and program streams and
  Indexed tables in streams, which are then no colour, and for a form's
  stream, then `Missing::RESOURCE`.

### 6.4 Text

The interpreter keeps the text state as part of the graphics state
(`Tc`, `Tw`, `Tz` as a factor, `TL`, `Tf` and `gs /Font`, `Tr` from 0
to 7, `Ts`; ISO 32000-2 §9.3), so `Q` restores it, and the text and
line matrices beside it, which `BT` resets and `Td`, `TD` (which also
sets the leading), `T*`, `Tm`, `'` and `"` (which sets the word and
character spacing first) move; a matrix that would not be finite is
not taken. `Tj`, `'`, `"` and `TJ` show strings: each byte a code, each
code a glyph handed to `Device::glyph`, then the text matrix moved by
the code's width in thousandths of the font size, plus the character
spacing, plus the word spacing after the single-byte code 32 whatever
it names, all scaled horizontally; a `TJ` number moves it back by
thousandths of the font size, scaled alike (§9.4.4). A `TJ` array of
anything but strings and finite numbers (a nested array or dictionary)
is no operand (`Missing::OPERATOR`).

A `Glyph` carries where its outline is (an embedded TrueType program's
bytes and the glyph's id in it, or a substitute `Face` and the
character to find there), its text, its advance in ems on the writing
axis before spacing, `em` (the glyph's em square, one
unit an em, into user space: the font size, horizontal scaling and
rise, then the text matrix), the current transform, and its fill and
stroke by the render mode: fill (0, 4), stroke (1, 5), both (2, 6),
neither (3, 7), each with the state's colour and alpha, a stroke with
the state's `Line` in user space as a path's is, and a paint of `/None`
colorants none. A glyph with neither is still handed over, for its
text, as an OCR layer's is. An empty string reports nothing.

An embedded program's bytes are those the page's font table holds:
each font is read at its first use and kept until the page ends,
never let go before it, so for one play of a page a program is one
slice, at one place and length, for every glyph it draws, and two
programs at one place are the same bytes. A device may key what it
keeps of a program on where it is for that long, as td-pdf-paint's
display list does; `tests/text.rs` holds two programs decoded into the
page's storage to their places across six glyphs, one in a form
XObject that names its font by its own resources.

A glyph in a clipping mode (4 to 7) carries `clip`: its outline joins
the text object's clip, which `Device::push_text_clip` pushes at `ET`
as one clip scope, counted among the state's clips and popped by `Q`
or the stream's end as any clip is (ISO 32000-2 §9.3.6). The clip is
pending once a glyph has been handed over with `clip`, so a text object
that hands none (nothing shown, or no glyph placeable) pushes nothing;
one left open is closed where the next `BT` begins or its stream ends;
`BT` or `ET` with operands is skipped and closes nothing. The device
keeps one pending clip: a glyph in a clipping mode shown while another
stream's text object holds it (a form's or a Type 3 glyph's, inside an
open text object) cannot join it, and is drawn as its painting part
and reported `Missing::TEXT`.

**Actual text.** Marked content (`BMC`, `BDC` ... `EMC`) is counted as
it opens and closes, within its stream (§14.6.1): an `EMC` closes
nothing its stream did not open, and what a stream leaves open closes
at its end. A `BDC` whose properties (its inline dictionary's own
entries as the store reads a dictionary, a nested container or a stray
item skipped whole, keys decoded and the first `/ActualText` deciding,
or the named list in `/Properties`) hold `/ActualText`, with no span
already open, opens a span: the text string, decoded as §7.9.2.2 has it
(UTF-16BE after its byte order mark, its language escapes dropped;
UTF-8 after its own; else PDFDocEncoding; what does not decode,
PDFDocEncoding's undefined codes and an odd last byte included,
U+FFFD) into storage charged to the page's budget, is the text of the
first glyph handed over inside it, of any font, and the rest have none,
until the `EMC` that closes the span's level. Each glyph after the
first in that span carries `continuation` so a selection can cover
them all without repeating the replacement text. A span inside a span is
part of the outer; a span that shows no glyph gives its text to none.

**Type 3 fonts.** A `Type3` font's `/FontMatrix` (six finite numbers,
else the font is one this reader does not show) maps glyph space to
text space. Each code's name comes from its `/Encoding`'s
`/Differences`, else the base encoding (a name, or the dictionary's
`/BaseEncoding`, of the three Latin ones; another makes the font
approximate), and names its procedure in `/CharProcs` (a name past 128
bytes names none) and its text, unless `/ToUnicode` says it; a later
name replaces both. `/Widths` from `/FirstChar` to `/LastChar`,
through the matrix's first column (its `a`, as readers place a
horizontal glyph), else `/FontDescriptor`'s `/MissingWidth` through
it, place it. Each code is handed to the device as
`GlyphSource::Played`, for its text, with no paint; then, unless the
mode is invisible (3, 7), its procedure is played as a form is, a
level deeper within `MAX_FORM_DEPTH` (past it, `Missing::RESOURCE`,
which ends a glyph that shows itself): in a saved state, the current
transform the font matrix, then the glyph's `em`, then the CTM (a
glyph whose `em` or transform would not be finite is not played,
`Missing::TEXT`); with the font's `/Resources`, else those it is shown
with; and with its own text and line matrices, starting at the
identity, the caller's again after it. A procedure whose first keyword
(an inline image or a compatibility section counting) is `d1` is
uncoloured (§9.6.4): a stencil in the colour it is shown with, its
stroke colour and alpha set to its fill's, and colour operators and
`sh` in it, in what it plays and in glyphs it shows, ignored. Images a
`d1` glyph draws are drawn as they are, though §9.6.4 allows it only
masks. A procedure that does not decode is `Missing::TEXT`, as is a
Type 3 string in a clipping mode, whose glyphs have no outline to clip
by, or in an approximate font. The string's bytes are held apart while
its glyphs play, so a glyph may show text of its own.

**Simple fonts.** `Type1`, `MMType1` and `TrueType` font dictionaries
are read once a page, the first time `Tf` or `gs` names one (by the
value it resolves to, so names for one font are one font), at most
`MAX_FONTS` a page (one past it is `Missing::BOUND`, its text not
shown); Type0 fonts below that cannot be read, and what
is not a font are read once as fonts this reader does not show, whose
strings are `Missing::TEXT`, as a string shown with no font is.

Each of the 256 codes is given a glyph name: `/Differences` first,
else the base encoding (`/Encoding`, or its `/BaseEncoding`:
StandardEncoding, WinAnsiEncoding or MacRomanEncoding, written from
ISO 32000-2 Annex D; any other name, MacExpert among them, makes the
font approximate, save in a symbolic font its program draws, which
ignores its encoding as §9.6.5.4 has it and takes only its codes' text
from it), else StandardEncoding's, as §9.6.5.4 fills what a base
leaves undefined; a TrueType program that maps codes by code (below)
has no default names. A name's character is its `uniXXXX` or `uXXXX`
to `uXXXXXX` form, or its character in a table of the names the three
Latin encodings and Symbol use, a suffix after a period ignored; a
name with no period
in its first 33 bytes, longer than any of these, has none, and no more
of it is read. That character is what a face draws, and the code's
text, unless a
`/ToUnicode` CMap says the text (for find and copy only, as §9.10.1
has it): its `bfchar` and `bfrange` entries for one-byte codes, a
range's last UTF-16 unit counting up along it or an array giving one
destination a code to the range's end and no further, an inverted
range nothing; each read a token at a time, ranges of wider codes
passed over. Each destination is decoded once, its first sixteen
UTF-16 units kept (sixteen bytes of UTF-8 take no more); one cut short
is not counted up. A code's text is at most sixteen bytes of UTF-8,
the rest dropped. A CMap stream that ends at an image filter is not
read.

An embedded `FontFile2` is read through td-font as a program
(td-font/DESIGN.md §1), parsed once, and its (3,0), (3,1) and (1,0)
maps found once. A symbolic font (flag 3), and one with neither an
`/Encoding` nor the Nonsymbolic flag (6), maps by code: through (3,0)
at `0xF000`, `0xF100` or `0xF200` plus the code or at the code, else
(1,0) at the code; a program with neither map through (3,1) at the
code, as readers do. Any other maps by name (ISO 32000-2 §9.6.5.4):
through (3,1) by the name's character, else (1,0) by its Mac Roman
code, else the `post` table's names (an empty name is none); a program
with neither (3,1) nor (1,0) through (3,0) as by code, as readers do.
A code found nowhere is glyph 0,
`.notdef`, never another code's glyph. A program that does not read,
and one of another kind (`FontFile`, Type 1, which §8.7 brings),
is drawn by the face, and the font is approximate. td-font's parse
allocates one table list of at most 64 entries (td-font's
`MAX_TABLES`) outside the page's budget and frees it before
returning, as td-jpeg's tables are the decoder's (§2).

Otherwise the font is drawn by the face that stands for it: Mono for a
fixed-pitch font (flag 1) or a Courier or Mono name, Serif for a serif
font (flag 2) or a Times, Serif or Roman name, Sans otherwise, a
subset's tag (six capitals and a plus) ignored, the name read to its
first 64 bytes. The standard Symbol or ZapfDingbats (by name, or by
the aliases SymbolMT, ZapfDingbatsITC, ITCZapfDingbats and Dingbats,
a style after a comma or hyphen ignored), drawn by a face (Sans) and
naming no base encoding, takes its built-in encoding (Annex D.5 and
D.6): each code its character there directly, Symbol's private-use
pieces (radicalex, arrowvertex, arrowhorizex) none, ZapfDingbats' the
Dingbats block in its order with its holes filled as Unicode places
those glyphs; `/Differences` still names the codes it gives, by
Symbol's names first in Symbol, and a program of that name is its own.
Another font whose name holds the words is not one of these. An
approximate font's text is shown, and reported `Missing::TEXT`.

Widths: `/Widths` from `/FirstChar` to `/LastChar` (where it is
given), `/MissingWidth` (else 0) for every code they do not give or
give as no finite number. A font with no `/Widths` takes its program's
advances, scaled by its units per em, else the face's
(`Device::advance`, in ems, for the code's character), else
`/MissingWidth`; a width that would not be finite is not taken.

Reading a font is charged as work: 256 lookups each in the glyph-name
table and the Mac Roman names; the program's length, for finding its
maps; the program's length again for each name looked up in a `post`
whose header says it names glyphs (td-font reads that table whole for
each); each code of a CMap range; and the
`/Differences`, `/Widths` and CMap tokens as they are read. A font's
program, its CMap and its tables are charged to the page's budget,
and a string's decoded bytes to its storage. A font that does not
read (a document fault) is one this reader does not show; the
caller's bounds, cancel and encryption stop the page.

**Composite fonts.** A `Type0` font's codes are read by its CMap:
`Identity-H` and `Identity-V` (two-byte codes, each its own CID), or an
embedded CMap stream, its `/WMode` 1 vertical. Another predefined CMap
needs Adobe's data, which td does not pin, and makes the font one this
reader does not show, as does an embedded CMap with no codespace or a
first `/DescendantFonts` entry that is not a `CIDFontType0` or
`CIDFontType2`. CMaps, embedded encodings and every `/ToUnicode` alike,
are read by one reader: `begincodespacerange` (a range inverted at any
byte holds nothing and is dropped), `cidchar`, `cidrange`, `bfchar` and
`bfrange` (a destination that is a name gives no text, and in a
`bfrange` array keeps its code's place), codes of one to four bytes,
each list read a token at a time and ended by anything else. `usecmap`
and a `/UseCMap` entry are not followed: in an embedded encoding they
make the font approximate; in a `/ToUnicode` the text they would give
is missing.

Each code is read from a string as §9.7.6.2 and §9.7.6.3 have it: the
shortest prefix of one to four bytes a codespace range holds (each byte
within its position's bounds); else, as a code of CID 0 the codespace
does not hold, as many bytes as the range matching the most leading
bytes is long (the shortest such; one with none), never past the
string. A code held but unmapped is CID 0 too. Only a held code has
text, and word spacing follows only a held one-byte code 32.

An embedded `FontFile3` of `/Subtype` `Type1C`, or `OpenType` whose
bytes begin `OTTO`, is a CFF program, read through td-font
(td-font/DESIGN.md §1, "CFF programs") and handed over as
`GlyphSource::Cff`, the bare program or the OpenType program's `CFF `
table; an `OpenType` one of TrueType outlines is read as a `FontFile2`
is. A simple font's CFF program must be name-keyed, and its charset
must name its glyphs: under the predefined Expert charsets, whose
names td-font does not carry, the font is drawn by the face,
approximately. Each code's glyph is found once (ISO 32000-2 §9.6.5.2):
a code `/Differences` names, or one a named base encoding names, by
that name through the program's charset; any other by the program's
own encoding as the base: a custom one gives the code's glyph and,
with it, the glyph's own name for its text (a code it leaves out is
`.notdef`, with none), and StandardEncoding by its names. Where no
encoding this reader has maps the codes (the program's own Expert or
one that does not read, with no base named, or a named base this
reader does not have), StandardEncoding's names would find almost none
of its glyphs: with no `/Differences` the font is drawn by the face,
and with them by the program, the codes they leave by
StandardEncoding's names; either way approximately. A code found
nowhere is `.notdef`. Loading charges td-font's `READ_WORK` and four
walks of the charset a code, a step a glyph each. A CFF program's
charstring widths are not read: with no `/Widths`, the face's advances
stand in. A CFF program of another subtype (`CIDFontType0C` in a
simple font, a CID-keyed program in one) is drawn by the face,
approximately.

The CID font's `CIDFontType2` `FontFile2` is read through td-font,
each CID drawn by glyph `/CIDToGIDMap` names (the identity by default
or `/Identity`, else a stream of two bytes a CID, a CID past it glyph
0; any other value, or a stream that cannot be read, leaves the font
drawn by the face, approximately). A `CIDFontType0`'s `FontFile3` of
`/Subtype` `CIDFontType0C`, or `OpenType` of CFF outlines, is read
through td-font, each CID drawn through a CID-keyed program's
charset (the program's parse charged td-font's `READ_WORK` and the
walk two steps a glyph, a CID it does not name
`.notdef`), or at the CID itself in a name-keyed one (one past its
glyphs `.notdef`). Any other CID font
(one of another kind, or none embedded) is drawn by
the face its name and flags choose, by its `/ToUnicode` text's first
character, approximately. A
CID is placed by `/W` (`c [w ...]`, or `c_first c_last w`), else `/DW`
(1000). In a vertical font, by `/W2` (`c [w1y vx vy ...]` or a range),
else `/DW2` (`[880 -1000]`: `vy`, `w1y`) with `vx` half the CID's width:
its glyph drawn with its origin the position vector away, the pen
moved down by `w1y` and the character and word spacing, unscaled by
`Tz`, and a `TJ` number moving it down the column (§9.7.4.3). Text is
the `/ToUnicode` CMap's alone. An entry of `/W` or `/W2` that is
neither form ends it; a CID's numbers not all finite are passed over,
and a list stops at the last CID.

CID ranges, width and vertical-metric ranges and text ranges are each
kept unexpanded in storage charged to the page's budget, sorted once
read (charged as work) by length, low code and the order they were
given, each marked with how far those before it reach. Ranges may
overlap, as a `cidchar` inside a `cidrange` or a `/W` entry inside a
range does: a code's range is the one given last that holds it, found
by a search down to the code, its depth charged, then back while a
range before can still reach it, each step charged. The codespace is
kept as given and tried whole in one pass, five times its ranges
charged a code. Simple fonts' `/ToUnicode` goes through the same
reader, taking only ranges of one-byte codes (written as one byte, or
two below 256); a range reaching past them, an array's included, is of
wider codes and passed over.

### 6.5 Annotations

After a page's content, `draw_page` draws its `/Annots` (ISO 32000-2
§12.5), each charged as work: the content's top-level clips popped and
its dash arrays dropped first, and each annotation in a fresh graphics
state with fresh text matrices, so neither the content nor another
annotation shapes it. An annotation is drawn by its normal appearance
(`/AP /N`: a stream, or in a dictionary of them the one `/AS` names, a
name past 128 bytes naming none) unless its `/F` flags are Hidden (2)
or NoView (6), or Invisible (1) on a type ISO 32000-2 Table 171 does
not define; Print is about paper and does not govern the screen. A
Popup is the viewer's to show and is not drawn. The appearance is
played as a form is, at the page's depth: its `/BBox` through its
`/Matrix` bounds a box, which the transform maps onto `/Rect` (its
corners put in order; §12.5.5), the form's own matrix and box clip
applied within that; with its `/Resources`, else the page's. Where
either box has no area or is past binary64, or the mapping, or the
mapping after the form's matrix, would not be finite, nothing is
drawn. An annotation that should show but has no appearance this
reader draws (none, a state `/AS` does not name, a stream with no box)
is `Missing::ANNOTATION`; a Link without one is an area, not a gap.
Annotations' optional content (`/OC`) is not read: each is drawn.

### 6.6 Shadings

Axial and radial shadings (types 2 and 3, ISO 32000-2 §8.7.4.5.3 and
§8.7.4.5.4) are painted through `Device::shade(area, shading)`, an
area and a `Shading`: its geometry (an axis, or two circles), whether
it extends past each end, its transform onto the page, and its colours,
`STOPS` (256) of them, sampled at even steps of its `/Domain` (default
`[0 1]`; its ends exactly its ends, the steps between found as §6.2
interpolates, a span past binary64 included) through its `/Function`
(one function or an array, as §6.2 evaluates them, giving exactly one
output a component of the space) and its `/ColorSpace` (§6.2; Pattern
none),
the first stop at the start and the last at the end, at the paint's
alpha. The device finds each point's place along the axis or between
the circles and the stop there, painting past an end only where it
extends. A shading in a space whose colorants are all `/None` marks
nothing, with no gap. A shading's `/Coords` (four, or six with radii
not negative), `/Domain` and function must read; one that does not, a
type 1 or 4 to 7, or a mesh stream, paints nothing and is
`Missing::SHADING`. `/Background` and `/BBox` are not read, nor
`/AntiAlias`.

`sh` paints a shading over the current clip (`Area::Clip`), in user
space, at the fill alpha; an uncoloured Type 3 glyph's is ignored
(§6.4). A Pattern colour space begins with a paint that marks nothing
(§8.7.3.1). `scn` or `SCN` takes a pattern name only in a Pattern
space, any operands before it numbers, and numbers alone take none
there, else it is no operand
(`Missing::OPERATOR`). A shading pattern (`/PatternType 2`), which
takes none, makes the paint a pattern, kept with the transform at the
start of the stream it was set in: a fill or stroke in it is
`Area::Fill` (its path, rule and transform) or `Area::Stroke` (its
path, line and transform), its shading's transform the pattern's
`/Matrix` onto that kept space (§8.7.3.1: the page's, a form's after
its matrix, a glyph's), whatever stream it is painted in, at the fill
or stroke alpha. Each is read when it paints. A pattern's `/ExtGState`
is not read. A pattern that does not read paints nothing and is
`Missing::SHADING`. Text shown in a pattern paint is drawn in black and
reported; an image mask in one is drawn in black.

A coloured tiling pattern (`/PatternType 1`, `/PaintType 1`; §8.7.3.2)
fills a path cell by cell, a level deeper within `MAX_FORM_DEPTH`
(past it, `Missing::RESOURCE`). Its `/XStep` and `/YStep` (finite, not
zero), `/BBox`, `/Matrix` (the identity unless six finite numbers;
onto the kept space, finite and invertible)
and its content stream, decoded once, must read, else it paints nothing
(`Missing::SHADING`). Each point of the path, its curves' control
points counted, is taken into pattern space, and the steps at which the
cell's box meets their box are found in each direction: none is
nothing; more than can be counted (past binary64, or past `i64`'s exact
floats), or more than `MAX_TILES` cells, is `Missing::BOUND`, with
nothing painted; and the count is charged as work before any cell is.
A cell whose transform would not be finite is not drawn
(`Missing::BOUND`).
Then, in a saved state of its own whatever bound the stack is at, with
the path pushed as a clip, each cell plays its content in the default
graphics state (black paints, the default line and text state, fresh
text matrices, not uncoloured) at the fill's alpha, under its step and
the pattern's matrix, its `/BBox` clipping it, with the pattern's
`/Resources`; the caller's text matrices and uncoloured state are its
own again after. The path and its pending `W` are kept aside while the
cells play, so a `B` strokes it and a `W f` clips by it after. An
uncoloured tiling pattern (`/PaintType 2`) and a stroke in a tiling
pattern paint nothing and are `Missing::SHADING`.

## 7. Decisions the user made

What is built on this crate follows choices the user made when it was
designed, kept here because they bind the roadmap:

- **A viewer of its own, confined.** td-pdf-view is its own jailed
  application, the fourth static one on td's runtime
  (`applications/jail.md#per-application-allowlists`, which calls a
  fourth a decision), not a document type inside td-web or td-mail:
  confinement like td-web's, over rendering untrusted documents inside
  the programs that hold mail and browsing.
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

§6.1 plays a page's paths, graphics state, clips, device colour and
form XObjects. What follows is what it gains, each in an increment of
its own (§8.7), with these bounds beside §2's:

| Bound | Value | Why |
|---|---|---|
| `MAX_OUTLINE` | 65 536 | outline items, page labels or named destinations read |

A shading fills or strokes through `Device::shade` (§6.6), leaving
`fill` and `stroke` a colour's; a tiling pattern draws its cells
within a clip of the path.

**Colour.** Built: §6.2.

**Images.** Built: §6.3.

**Transparency.** Built: §6.1's groups. Soft masks, blend modes
other than Normal and knockout groups remain drawn as Normal, with no
mask and as plain groups, and reported `Missing::TRANSPARENCY`; the
viewer composites a group as a layer of
the pixels its box covers within the tile being drawn, charged to that
tile's budget.

**Patterns and shadings.** Built: §6.6's axial and radial shadings
and coloured tiling patterns. Uncoloured tiling patterns, strokes in a
tiling pattern, and function-based, free-form, lattice and mesh
shadings (types 1, 4 to 7) remain `Missing::SHADING`.

**Links.** A link annotation is reported to the caller with its
rectangle and its target: a page of this document, by `/Dest` or a
go-to action, or a URI action's bytes (§1). Appearances are drawn
(§6.5).

### 8.2 Text and fonts

Built: §6.4, simple, composite and Type 3 fonts and clipping text, by
an embedded TrueType program or a substitute face. What follows is
what text gains, in the commits §8.7 lists.

The viewer draws a glyph's outline as a path under its `em` and
current transform (`Rasterizer::fill` and `stroke`), not through
td-ui's scaled glyph masks, which take one scale and no larger than
512 pixels. Both sides read programs through td-font, the `no_std`
reader td-ui's TrueType reader moved into (td-font/DESIGN.md), which
td-ui re-exports and the compositor and the recipe evaluator mount by
file: this crate for the mapping, the viewer for the outline, which
it reads into storage charged to its tile's budget
(td-pdf-paint/DESIGN.md §2).

**Fonts.**

- `FontFile3` programs (built: §6.4), and `FontFile` Type 1 later
  (§8.7).
- MacExpertEncoding beside the three Latin ones, CFF's Expert encoding
  for a program built on it, and ZapfDingbats' glyph names (`a1` on)
  in `/Differences`.

**Fonts a document does not embed** (§7). The faces are td-ui's pinned
ones: JetBrains Mono, Noto Serif and Noto Sans for §6.4's Mono, Serif
and Sans. Glyphs are placed by the document's `/Widths`, unscaled, so
a line keeps the length its author set; a standard-14 font with no
`/Widths` is placed by the face's own advances, and its lines may be
longer or shorter than intended. This was the user's decision over
pinning Adobe's metrics or metric-compatible faces: no new pinned
data, at the cost of that drift.

**Words and lines.** Documents often draw no space glyph: a word's end
is a `TJ` offset or a move. The viewer uses the advance
and the next origin to infer a space past a fifth of an em and a line
break past half an em across the baseline (td-pdf-view/DESIGN.md).

### 8.3 Outline and navigation

The document outline (`/Outlines`), page labels (`/PageLabels`) and
named destinations (`/Dests`, the `/Names` tree's `/Dests`) are read on
request, each under the document's budget, `MAX_OUTLINE` entries and
`MAX_TREE_DEPTH` levels, with a cycle in their sibling or kid links
ending the walk, for the viewer's contents pane and its links.

### 8.4 The viewer: td-pdf-view

td-pdf-view is a td-ui program, its own crate over td-pdf-paint, the
`no_std` library of its painter and view. The painter, the view and the
program on a host are built and state themselves in
td-pdf-paint/DESIGN.md and td-pdf-view/DESIGN.md; the rest of what
follows is their roadmap. Its contract with this crate:

- It implements `Device` over td-coverage's rasterizer (built)
  (`td_coverage::coverage::Rasterizer`, `td_coverage::stroke`), not
  td-page's vector painter, whose display list is built only from SVG
  text and holds no images or glyphs. It composites what the rasterizer
  covers itself, through `td_coverage::coverage::Spans`, keeps the clip
  scopes §8.1 pushes as masks, and samples images under an arbitrary
  transform with a sampler of its own.
- Glyph outlines come from the program bytes §8.2 hands over, read
  through td-font (§8.2): TrueType as embedded subsets are (glyphs by id
  with no Unicode cmap, the (3,0) and (1,0) cmaps of formats 0, 4 and 6,
  `post` glyph names, no `hhea` or `hmtx`, whose widths the document
  gives), and CFF alone or in an OpenType program (built, cubic
  outlines through td-font's `cff::Sink`). Type 1 comes later.
- A window reads one document (whether one process serves one window or
  several is §8.5's choice on td). Its render thread owns the document's
  bytes, read into storage charged to the document's budget, and the
  `Document` that borrows them, for the document's lifetime; the window
  asks it for tiles at a scale and zoom, the outline, a find, and gets
  them back, so the `&mut Document` is never shared and the window
  never waits on a render. Each request carries a child budget, a work
  allowance and a cancel flag the window sets when the view moves on.
- A page is played once into a display list (built:
  td-pdf-paint/DESIGN.md §4) the render thread keeps for the pages
  near the view, under a budget of its own; tiles are painted from it,
  so panning does not decode a page's content, fonts and images again
  per tile. The list holds the images' pixels and each font program
  once, and the oldest pages' lists go when it is full.
- It reads the document from a path or from standard input (`-`), or
  the copies the portal hands it in its handoff directory (§8.5, "Open
  with"; td-pdf-view/DESIGN.md), and opens no other document: a link to
  a page moves the view; a URI is passed
  to the program's opener only when the person activates it (on td,
  a td-open packaged with it, as mail's and news's are, counted in its
  task bound and allowlist). Like every td-ui program it also reads its
  pinned faces and its theme file.
- Its memory is the document's bytes; its object store (§2); eight
  times one stream's limit (§2); the image decoder's reckoned peak
  (§8.1); the pages' display lists; the tiles held, and their group
  layers (§8.1); the rasterizer's scratch; td-ui's window buffers
  (three, of the window's size), its pinned faces and their atlases.
  The budgets it chooses fit within its jail's cap on td (§8.5).

### 8.5 Reaching the viewer

td-mail and td-web open a PDF in td-pdf-view in both configurations
(`applications/host-mode.md`, "The two-configuration rule"), by one rule: a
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

- `./install-apps` installs td-pdf-view in `~/.local/lib/td` beside
  the programs td-net launches, with `~/.local/bin/td-pdf-view` a link
  to that file for direct use (built:
  `applications/host-mode.md#an-unjailed-installed-launch`).
- td-mail and td-web find it beside their own file (td-ui's `viewer`,
  built): a launch by name or by path, or a program run with no launch,
  finds the build it came with, and no variable a shell left behind
  names another's. It must be owned by the program file's owner and
  writable by no one else, so no other user who can make files in that
  directory can plant one. This replaces the `TD_PDF_VIEWER` variable
  and the launch-trust question an earlier draft left open (§8.8).
- The viewer inherits the program's environment but its
  `WAYLAND_SOCKET`, and needs no runtime directory of the session's:
  it opens nothing but its document and starts no opener (links are
  §8.7's later step). A program on a `WAYLAND_SOCKET` descriptor is on
  its own connection, which the viewer cannot share, and any
  `WAYLAND_DISPLAY` beside it may name no socket or another
  compositor's: it opens documents as it did before. Any other gives
  the viewer the display as td-ui finds it, the launch having made it
  absolute.
- td-mail (built) opens a PDF attachment it saved at an absolute path
  in the viewer, the saved-attachment response now carrying the part's
  declared type, and hands it to `$OPENER` or `xdg-open` should the
  viewer not start, or refuse it before any window (its exit status
  td-ui's `viewer::REFUSED`: encrypted, too large, or one that does
  not open); every other attachment, or a PDF with no viewer, goes to
  the opener as before.
- td-web (built) offers a kept reply that is a PDF to the viewer on
  its "not shown" page, and only the person's `Ctrl+O` opens it: the
  viewer run with `-`, a thread of its own writing the kept body to its
  standard input while holding a shared handle of the body and its
  charge, until it has written it or the viewer has gone, and reaping
  the viewer; the window never waits on it, and the body stays kept for
  `Ctrl+S` (td-web/DESIGN.md §5, "Opening a PDF"). A reply beginning
  `%PDF-`, served with no type or as `application/octet-stream`, is no
  longer shown as text.
  Without a viewer, td-web behaves as it did. The viewer runs unjailed
  as the caller, as every
  `applications/host-mode.md#an-unjailed-installed-launch` program does.

**On td.** td-pdf-view is a static application on td's runtime, the
fourth after mail, news and web
(`applications/jail.md#per-application-allowlists`, which calls a
fourth a decision: the user made it, for
confinement like td-web's over rendering inside td-web or td-mail), with
no network, no fetch service and no file of the human's but the document
it is handed.
How a document reaches it is the general "open with" route below, which
every handler takes, Firefox among them; the user chose it over a
viewer always running or a new request from the portal to root.

**Open with.** On an unconfined desktop, `xdg-open` runs the handler a
type names, as the user, who may run anything. On td an application
runs as its own account in a jail only root builds, and only the
compositor, which owns the session's input, asks root to start one
(request `0d`, a launcher card's start), "no more than repeating a
click". The portal stays unable to start anything; the person's pick,
made on the compositor's own UI, is what starts a handler. This is
`OpenFile`'s route; `OpenURI`'s links keep theirs, the caller naming
the browser and a closed one failing the request.

The handlers are a fixed set both the portal and the compositor
compile in, each with the intake the portal calls: `firefox`, for any
file, and `pdf`, td-pdf-view's application, for PDFs. A caller is the
application the broker authenticates (`td.AppId`), or, with none, the
session's one uid, so every caller without one is one caller; never a
bus connection, of which one application may hold 128; every
per-caller bound below is keyed on it.

1. **The request.** An application calls `OpenFile` with a descriptor,
   as td-open does. Before anything is shown, the portal requires a
   readable regular file of at most 4 GiB, captures its name once
   from the descriptor, and reads its head with a positioned read: a
   PDF by td-ui's `viewer::is_pdf` rule (`OpenFile` declares no type,
   so its name ending `.pdf` and its signature) has both handlers,
   each while its handoff view is there to copy into;
   anything else has `firefox` alone, as every file has today. A
   caller's `td.handler` narrows the set to the handler it names
   (`firefox` or `pdf`). Naming `pdf` stands for the declared type a
   caller that knows one has, as td-mail does for an attachment saved
   under a name without `.pdf`: the signature is still required, and
   a document without it is refused with NotSupported, as `web` is for
   a file today. The spec's `ask` option is ignored, as it is today.
2. **Who must choose.** A set of one handler that is running, which
   only the portal can say (its bus name held by its assigned account,
   as `OpenURI` authenticates a browser today: a window's app id proves
   nothing), is handed the file with no chooser, when that handler adds
   a document beside what it shows, as Firefox's tab does. Any other
   set, and any handler that would replace what the person is reading
   (td-pdf-view, until it opens windows of its own), is chosen; a
   document for a handler that adds, which another document's pick is
   still starting, joins that wait under that pick's deadline rather
   than raising a card of its own, as it would be handed the handler a
   moment later anyway.
3. **The chooser.** The portal asks the compositor, on a
   `td_portal_manager_v1` connection of its own (version 2), to let the
   person choose among the handlers' names, naming the caller's
   application, or none, and the file's name. That connection takes
   the private listener's second slot, beside the FileChooser dialog's,
   and keeps alive as the dialog's does, by a `wl_display.sync` about
   every ten seconds under the 30-second inactivity timeout. The
   compositor draws the chooser itself, an overlay like the launcher
   card, stacked above every portal dialog so no portal toplevel can
   cover or dress it, and holds a compromised portal to the same rules
   the portal keeps:
   - its rows are only those of the names in its own handler set that
     root's installed set admits, as the card's are, by display name,
     at most four, with Cancel; none left is a refusal;
   - its text is the compositor's own: the caller by its launcher
     display name, "a program" when the portal names none or one with
     no launcher row, and a file
     name it bounds itself (the handoff's alphabet and 128 bytes,
     refusing others), so a compromised portal can mislabel a chooser
     but never put free text in it, and the chooser proves no caller to
     the person;
   - a row is picked by a press on it or by its number key, never by
     Enter or by a selection carried over: no row is selected when it
     maps, and it takes no input until half a second has passed with
     none, each key or press before then starting the half second
     again, so a person typing into another window when it maps picks
     nothing; Escape, Cancel or a press outside it cancels; every key
     press and button press while it is shown, the ignored ones
     included, is its own and reaches no client;
   - it does not rise over the lock or the attention screen, whose
     approval and PIN prompts included, the launcher, the sheet or the
     screenshot card, a request made then being refused, and a lock,
     secure attention or one of those opening while it is shown cancels
     it.

   The pick is a choice of which application opens a document, made
   on the compositor's UI as a card's press is; it is not elevation
   (principle 7), grants nothing beyond that start, and needs no secure
   attention.
4. **The start.** The person's pick, input the compositor itself
   delivered to its own chooser, is the consent. The compositor sends
   `0d` for the chosen handler whether or not a window claiming it is
   mapped, since root's start of a running unit changes nothing, and
   answers the portal `chosen(name)` once root accepts the start or
   joins one already in flight (`84`, `ff 01`), or `refused` when its
   worker cannot take the request or root refuses it. The bar shows
   the start as it shows a card's. Root's interface does not change;
   the portal can ask for a chooser, never make the pick. The handler's
   window is not raised: a running Firefox opens a tab where it is, as
   a link does today.
5. **The handoff.** Only then does the portal copy the document, under
   the name captured in step 1, into the chosen handler's handoff
   directory, refusing a copy that is no longer a regular file within
   the limit or whose first bytes are not the head it read: that pins
   the type the person saw, and a caller that changes it after the pick
   has caused only a handler's start; the rest of the content is
   hostile to every handler anyway, which parses it in its jail. It
   calls the handler's bus intake once its authenticated name appears,
   the name's appearance and the intake's answer together within 30
   seconds of `chosen`: Firefox's `OpenURL` with a `file:` URL,
   td-pdf-view's `Open` with the copy's directory and name inside its
   own `Opened`, which it refuses to resolve anywhere else. A handler
   that does not appear in time fails the request.
6. **Bounds.** One chooser is shown at a time, and a request while one
   is shown is refused, never queued; so is one from a caller whose
   last chooser closed without a pick (cancelled, expired, withdrawn
   or left behind) less than 10 seconds before. A chooser lives at
   most 60 seconds, then closes as cancelled, and the portal withdraws
   it (destroying it) when its caller closes the request or leaves;
   the compositor cancels every chooser of a portal connection that
   ends, and the portal opens one such connection per chooser. The
   compositor keeps its own bounds, whatever the portal does: one
   chooser, its 60 seconds, and a gap after one closes before the next
   is shown, 2 seconds after a pick and doubling after each chooser in
   a row that closed without one, to at most 60. The portal's open
   requests stay bounded at 16, 4 a caller, links included, beside its
   bound per bus connection before the caller is known. The person's
   cancel is the Request's response 1; a refusal, a failed start or
   the portal's own deadline is response 2.

   Each phase has its own deadline, enforced on the portal's 10-second
   owner audit: finding a running handler 20 seconds, as today; the
   chooser 110, its connection's 20-second handshake and the 90 it waits
   on the compositor (the card's 60, up to 3 for root's installed set,
   the 15 a picked start has for root's answer); from `chosen` to the
   intake's answer 30. Each is enforced on the audit, so a request is
   answered within 190 seconds. A card the person leaves up is closed
   by the compositor as cancelled, response 1, and cools its caller;
   only the portal's own deadline answers 2.
7. **No default.** Every start through a chooser is the person's pick;
   the compositor keeps no preference to remember one by (§8.8).

What each part amends, in its own landing:

- **The compositor.** `td_portal_manager_v1` version 2: a
  `choose_handler(new_id, names, caller, file)` request making a
  choice object, whose destruction withdraws it, with the events
  `chosen(name)`, `cancelled` and `refused`, cut over together with
  the portal, which refuses a version-shifted registry; the chooser
  overlay, its input and its bounds; td-compositor/DESIGN.md wherever
  it changes: the manager's version and what it carries, its
  conformance list, the overlays' precedence, the launcher card's
  "with no mapped surface" `0d` and "the one way it starts a
  program", which a pick now bypasses, and the private-listener
  passage, which names uid 1000 where the code admits 991.
- **td-authd.** Its `0d` passage (td-authd/DESIGN.md, the private
  channel's requests) states the second way the compositor reaches
  it: a pick on a chooser the portal asked for, as much the person's
  click as a card's.
- **The portal.** `OpenFile`'s handler set, checks before the
  chooser, captured name, head check and chooser wait; `td.handler`'s
  `pdf`; `applications/portals.md` (the `OpenURI` row, the service
  bounds and who draws the dialog) and `unsafe/td-portal.md` if the
  connection carries a descriptor. Built; the chooser connection
  carries none.
- **The caller.** td-open waits 200 seconds for an answer, step 6's
  sum with a margin, and its usage and `--with` gain `pdf` (both
  built); td-mail names `pdf` for an attachment it knows is one
  (`applications/updates.md#opening-links-and-attachments`).
- **Handoff directories** (built). td-authd's `prepare-portal-handoff`,
  once the image's registry declares `pdf`, prepares td-pdf-view's
  `Opened` and its view for the portal at startup as Firefox's is
  (td-authd/DESIGN.md's portal handoff, `unsafe/td-authd.md`'s portal
  files), granted to the viewer read-only; each view keeps its own
  newest 16 copies. A compromised portal now writes every handler's
  `Opened` and calls every handler's intake, which
  `applications/privilege-separation.md` states beside Firefox's view.
- **The viewer as a td application** (built). `pdf` is carried in the
  ledger at 65541 (WORKLOADS.md) and ships in every image, source-built,
  so a PDF's card always has both rows: the `td-pdf-view` program recipe
  and the `pdf` package, with `PDF_DOCUMENTS_FROM=portal`, the Wayland
  socket, `~/Opened` read-only and `org.td.pdf.*=own` and nothing else,
  its launcher card "PDF Viewer", and the `[pdf]` unit an oracle's boot
  starts it by. It runs the standard seccomp program until an allowlist
  is derived from its realized binary
  (`applications/jail.md#per-application-allowlists`), which its
  `[pdf-evidence]` asks `--probe-application-filter` for by name. Its
  bus traffic is driven by `[pdf-open-evidence]` (`applications/bus.md`):
  a boot whose host presses the card's key asks the portal to open a PDF,
  waits on the compositor's report for the card to offer td-pdf-view
  first and settle, prints the line the host answers with `1`, and then
  requires td-pdf-view's window to show the document, td-open's answer 0
  and the portal's record.
- **Resources** (built). Its jail's `memory-high`, 3137 MiB, is the sum of
  the budgets §8.4 names with td-ui's buffers on a 3840x2160 output, a
  document's own counted twice, since a handed document opens on a worker
  while the one shown keeps its budgets until it is replaced. So a budget
  refuses before the cap, far above a 64 MiB handoff; `memory-max` is
  128 MiB above it.
- **td-web.** td-web calls no portal and forbids `unsafe`, so it cannot
  pass a descriptor itself. Its route is through a file in its own
  private `/tmp`, as td-news writes its digest, opened through a td-open
  packaged with it, which sends a file it opened by path; no grant of
  the human's files is needed. That amends td-web/DESIGN.md ("calls no
  portal", §1, §3, §5 and §7) and its recipe.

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

1. td-font's PDF needs (td-font/DESIGN.md §4; the shared reader itself
   is built); td-math's functions §8.1 needs; td-jpeg's untransformed
   output; each in its own crate's increment.
2. Interpreter, colour, images, TrueType text, standard-font
   substitution; the device trait and golden-image tests of a reference
   painter. Built so far: the core (§6.1), colour and functions (§6.2),
   images (§6.3), simple, composite and Type 3 fonts and clipping text
   (§6.4), annotations' appearances (§6.5), transparency groups (§6.1),
   shadings and tiling patterns (§6.6): the step is built.
3. td-pdf-view, run on a host as `td-pdf-view FILE`. Built: the
   painter and the view (td-pdf-paint/DESIGN.md), which links no std
   and was built for bare metal by hand, and the program
   (td-pdf-view/DESIGN.md), which paints a page's tiles from its
   display list: the step is built.
4. CFF fonts: built (§6.4; td-font/DESIGN.md §1, "CFF programs";
   td-pdf-paint/DESIGN.md §2).
5. The host route (§8.5): built (the install beside the launched
   programs, td-ui's `viewer`, td-mail's attachments and td-web's
   `Ctrl+O`).
6. The route on td, the "open with" route (§8.5), in its own
   increments: the compositor's chooser, the portal cut over to its
   protocol (built: td-compositor/DESIGN.md, "Open with"); `OpenFile`
   through it, starting a closed Firefox (built: applications/portals.md,
   OpenURI); td-pdf-view as a td application, with its intake (built:
   td-pdf-view/DESIGN.md, and §8.5's bullets); and PDFs routed to it
   (built: applications/portals.md, OpenURI), with root's handoff
   directory for it (built: td-authd/DESIGN.md, "Portal handoff"). The
   step is built; td-web's route to the viewer on td (§8.5) remains.
7. Find, selection and copy (built, td-pdf-view/DESIGN.md).
8. Then, in order: the standard security handler from revisions 5 and
   6, Type 1 fonts, soft masks and blend modes, the remaining shadings,
   CMYK JPEG, and JPX, CCITT and JBIG2.

### 8.8 Open questions

Raised in review of this roadmap and left to the increment that builds
the part they concern:

- **Host launch trust.** Settled (§8.5, "On a host"): the viewer is
  found beside the program's own file, not named by a variable, and
  needs no runtime directory of the session's; a program on a
  `WAYLAND_SOCKET` descriptor keeps its old opener.
- **td-web's kept body.** Settled: the document holds it as a shared
  owner (`BudgetShared`), each save and each viewer writer taking a
  handle, so neither consumes it and no order between them is needed.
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
- **The portal's check.** Settled (§8.5, "Open with"): the head read
  to choose is compared with the copy's first bytes, and nothing kept
  is evicted before the choice.
- **td-mail's opener.** Settled: the caller names no handler; the
  portal finds them by the document, and the person chooses.
- **A remembered handler.** "Always use this for PDF documents" needs a
  preference the compositor keeps across sessions, which it has none
  of, and a place to clear it; until then each start is chosen.
- **Shared resources.** Fonts and image XObjects shared across pages are
  decoded again per page unless the viewer's cache keys them by object
  number.
- **Recursion.** Tiling patterns join forms and Type 3 glyphs under
  `MAX_FORM_DEPTH`; td-font bounds composite-glyph depth and CFF
  subroutine depth.

## 9. State

Built: §1 to §6, with `Document::open`, resolution, `Document::stream`,
the page list, §6.1's `Document::draw_page`, §6.2's colour, §6.3's
images, §6.4's text, §6.5's annotations and §6.6's shadings. The
tests write their
documents byte by
byte (`src/tests/`): tables,
cross-reference and object streams, a hybrid file, incremental
updates, each repair, wrong and indirect lengths, filter chains,
encryption in each trailer it can be named in, page-tree cycles and
depth, every refused reservation, byte of budget and unit of work
stepped from nothing, a refusal on a live document keeping nothing,
cancel, and every prefix of each document and thousands of mutations
of it, none of which may panic. `src/tests/colour.rs` holds each
space's colour to a value worked out by hand (Lab's mid grey to its
luminance, Indexed's entries from a string and a stream and over Lab,
a Separation through a type 2 function, DeviceN through a calculator)
and a space within itself to its bound; each function type on its own
(domain and range clipping, stitching's subdomains and its depth
bound, linear and bilinear samples through `/Encode` and `/Decode`,
every calculator operator and every error it refuses, its stack and
step bounds, the integer and real kinds at their edges, exponent
reals, logical shifts, a half rounded once, an angle below 360, an
index past the stack, procedures nested past their bound); arrays of
one-output functions; optional arrays refused when malformed, bounds
in order, forty stitched functions; samples of every width; colours
past binary64, special alternates and Indexed over Indexed refused; an
ICCBased base's range; `/None` colorants marking nothing; three
thousand mutated calculator programs; and every
byte of budget and unit of work short of a page in those spaces
refused by name.
`src/tests/image.rs` holds each image to its pixels: grey samples of
every width and inverted by `/Decode`, short data padded, RGB, CMYK,
Indexed, a Separation and a named space; an image mask in the fill
colour at the fill's alpha and inverted, a soft mask and a stencil of
other sizes, a colour key; a JPEG encoded by td-jpeg in the test, drawn
as YCbCr, untransformed under `/ColorTransform 0`, and YCbCr again
under an Adobe marker that overrides it, and refused at the wrong size
or as not a JPEG; inline images with an inline Indexed space and a
filter, as a mask, in a named space, and broken, their data still read
past; each gap; an image drawn by the reference painter; work and
budget short of a page of images refused by name or left a gap, never
a panic; mutated JPEGs and two thousand mutated inline images;
td-jpeg's progressive and grey fixtures matching their baseline twins;
JPEGs misdeclared (a mask, four bits, a filter after DCT) left gaps,
and an inline JPEG untransformed; work short of a JPEG's samples
refused before it is decoded, and a page budget inside a parent with
less room leaving a gap; unreadable soft and stencil masks, a soft mask
that says it is a mask, and a stencil that is not, leaving the image
opaque; a soft mask read as grey and taken before `/Mask`; a matte
taken back out; `/None` colorants marking no image; ICCBased's `/Range`
as its decode, unaligned 4-bit rows, a decode past binary64, an
XObject's `/G` the resources'; inline dictionaries with escaped and
stray names, null and parameter arrays, an inline Indexed over Lab and
not over Indexed, and content ending before `ID`.
`src/tests/content.rs` plays pages into a recording device, which pins
each call (paths, rules, transforms, colours, widths, dashes and
alpha), and into a reference painter in the test, which samples pixel
centres by winding under its clip stack and draws ASCII golden
pictures: device colours, the saved and restored transform, nested
clips, even-odd beside nonzero, curves and their shorthands, a form's
matrix and box, and forms within forms to their bound. It holds each
gap to its `Missing`; inline image data holding `EI` read past, white
space after an `/L` that misses paid for, and work short of an `/L`
never taking an `EI` inside the data; a
contents array joined mid-operator, and a comment ending a part; the
state stack's bound and the clips it unwinds; a form's unmatched `Q`,
and its unpainted path and
pending clip, kept to the form; a clip pushed after its paint; closing
once and starting again after a close; caps, joins, miter limits and
phases; one dash kept however often it is set; groups and indirect
blend modes; text operands; nesting and syntax losing one operator;
a form with no box or with its own resources; a device refusing each
call in turn, and a cancel set by the device mid-page, each leaving
every clip popped; every prefix and two thousand mutations of a stream
using every operator, each ending with every clip popped; and every
byte of budget and unit of work short of a page refused by name, its
clips popped too; annotations drawn onto their rectangles through their
appearance's matrix in a fresh state after the content's clips are
popped, `/AS` choosing a state, each flag and a Popup, a missing
appearance reported and a Link's not, a box of no area, and a device
refusing each call, budget and work over an annotated page, every
clip balanced; boxes past binary64 or of no area and an overflowing
mapping drawing nothing, a missing box reported, a Link's and an
undefined type's appearance drawn, no `/AS` naming no state, an
appearance's own resources, and one annotation's colour and clip
not reaching the next; a transparency group opened under the form's
transform at the current alpha, its contents at full opacity, ended
after its box clip is popped, a plain and a knockout group, groups
past their bound played into their parent, and a device refusing each
call of nested groups leaving groups and clips nested and balanced; a
group taking `/ca` not `/CA`, with no box, `/I` and `/K false` read
quietly, a `q` ... `Q`, an unclosed `q` and a Type 3 glyph inside it
ending nothing, two groups in turn; a group past the bound drawing its
fill and stroke at `/ca`; an annotation's appearance as a group; and a
page's own `/Group` not read; axial and radial shadings by `sh` over
the clip, recorded and as painter pictures, extended and not; shading
patterns filling and stroking at `/ca` and `/CA` through the pattern's
matrix onto the page's space and a form's; each shading this reader
does not paint, an uncoloured tiling pattern and text in a pattern
reported; and
a device refusing each call, budget and work over shadings; a pattern
keeping the space it was set in through a transformed form, an
uncoloured glyph and `cm`, and `sh` in user space; `scn` refusing a
name outside a Pattern space and stray operands, a Pattern space
beginning blank, and `Q` taking a pattern back; and a function giving
too few outputs, an array of functions, a Separation and a `/None`
space, and reversed, wide and malformed domains; a tiling pattern's
cells as a painter picture, `B` stroking the path after its cells, a
device refusing each call over a tiling fill, cells past `MAX_TILES`,
an uncoloured pattern and a stroke reported, and budget and work over
a tiling fill; a `W f` clipping by its path after its cells, a cell's
default state at the fill's alpha, a pattern in an uncoloured glyph
keeping its colours, cells placed by the pattern's matrix and not by
`cm`, negative steps, malformed patterns and uncountable steps
reported, a pattern drawing itself ended at the depth bound, and one
using its own resources.
`src/tests/text.rs` holds each glyph to its source, text, place and
paint: a face's glyphs at its advances and the face each name and flag
chooses; `/Widths`, character, word and horizontal spacing, rise and
`TJ` adjustments; the line operators and the leading; `BT` resetting
the matrix and `Q` the text state; the transform and `gs /Font`; the
three Latin encodings and `/Differences`, every name they give having
its character; `/ToUnicode` single and range entries, arrays of them,
surrogate pairs, ranges of wider codes passed over, a text cut at
sixteen bytes and not counted up, an array kept to its range, an
inverted range, and a CMap behind an image filter unread; an embedded
TrueType program through its Unicode, symbol and Macintosh maps and
`post` names, by code or by name as its flags and encoding say, a code
found nowhere `.notdef`, an empty name no Mac Roman code nor `post`
name, `post` read from its header, a symbolic program ignoring its
encoding and read at 0xF100, a program with only a symbol map, one
named
Symbol exact, and one that does not read drawn by the face; its
advances without `/Widths`; `/MissingWidth` and `/LastChar`; a rotated
text matrix and rise; text in `/None` colorants handed over unpainted;
word spacing on code 32 renamed and not on a space by name; names
longer than any known read no further, and a face chosen by a long
name's first 64 bytes; `TJ`
refusing nested containers; each render mode; Type0, Type3 and broken
fonts, a missing font, approximate fonts and empty strings reported or
not; the font bound, and names for one font kept once; composite
fonts: `Identity-H` placed by `/W` and `/DW` and drawn by glyph id, a
`/CIDToGIDMap` stream and a CID past it, an embedded CMap's codes of
each length, outside its codespace and cut short, two-byte
`/ToUnicode` text and word spacing on a one-byte space, `Identity-V`
by `/DW2` and `/W2` with a `TJ` number along the column, and fonts
whose CMap or CID font cannot be read; ranges overlapping in `/W`,
`cidrange` and `bfrange` and a code given twice, the later; a
`/CIDToGIDMap` that cannot be read drawn by the face; word spacing
only on a held one-byte 32, and no text outside the codespace;
inverted codespaces, and partial matches over two- and four-byte
ranges; names in a `bfrange` array, and a simple font's wide range
passed over; an embedded vertical CMap with `/W2` ranges, `/DW2`,
character spacing and `Tz`; Type 3 glyphs played through the font
matrix and placed by their widths, `d1` taking the fill colour and `d0`
keeping its own, a glyph's own text matrix kept to it, invisible
glyphs not played, a font showing itself ended at the depth bound,
and a Type 3 string in a clipping mode reported; clipping text pushed
at `ET` and popped by `Q`, a text object left open closed by the next
or its stream's end, one showing nothing pushing nothing, and a fill
clipped to a glyph in the painter; clipping text inside another
stream's open text object drawn unclipped and reported, `1 ET` and
an unplaceable glyph pushing nothing, Type 3 named and base encodings
and a later name replacing an earlier, a seven-number matrix refused,
a glyph taking the resources it is shown with, a `d1` glyph's strokes
and the glyphs it shows in its fill colour and `d1` after a colour
ignored, and a device refusing each call of a page of clipping text
and Type 3 glyphs leaving every clip balanced; `d1` not first after an
inline image or a compatibility section, a `d1` glyph's `sh` ignored, an
unknown Type 3 base encoding reported, `/MissingWidth` placing a Type
3 code, and an unplaceable Type 3 glyph reported; Symbol's and
ZapfDingbats' built-in encodings, `/Differences` over them, a base
encoding replacing them, and Symbol's names in any font; `/ActualText`
inline and by property list, in UTF-16BE, UTF-8 with a bad byte and
PDFDocEncoding, a span within a span, a span showing nothing, and Type 3
glyphs in a span; a form's stray `EMC` and open span kept to it,
nested and escaped keys, an empty text, a `BMC` within a span, undefined
PDFDocEncoding codes, an odd UTF-16 byte and a language escape, a span
over a composite font, only the standard Symbol names and their
aliases taking the built-in encodings, Symbol's Greek names in a
Symbol font, and budget and work over spans and a Symbol font; every
seventh byte of
budget and every 1009th unit of work short of a page of text refused
by name, and every 101st for composite fonts and 97th for Type 3; and
a thousand
mutated programs and CMaps, as many embedded and `/ToUnicode` CMaps,
and as many Type 3 procedures, every clip balanced.
`src/tests/cff_fonts.rs` builds CFF programs byte by byte: a simple
font's `Type1C` glyphs found by `/Differences`, a named base and
StandardEncoding names, standard and own, and a code found nowhere
`.notdef`; with no `/Encoding`, by the program's own custom encoding,
a code `/Differences` names by that name instead, and the default
StandardEncoding by its names; an OpenType program's `CFF ` table
drawn; a CID-keyed program in a simple font, a `CIDFontType0C` in
one, another subtype and bytes that do not read each drawn by the
face, approximately; and a CID font's `CIDFontType0C` drawing each CID
through its charset, one it does not name `.notdef`; a custom-encoded
code's text its glyph's name, a code its encoding leaves out `.notdef`
with none; programs under the Expert charsets drawn by the face; a
font no encoding here maps drawn by the face, or by its program with
`/Differences`, approximately; and a name-keyed program in a CID font
drawing each CID at its glyph, one past them `.notdef`.
`tests/confinement.rs` holds the sources to `no_std` and no `unsafe`,
the manifest to its six siblings, and the bounds to this document's
table.
