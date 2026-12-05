# td-pdf

td's PDF reader: a bounded, `no_std` library over td-std and td-alloc
that takes a whole document as bytes and gives its pages, and an
interpreter that plays a page's content into a caller's device. It opens
no file, starts no thread, reads no clock and fetches nothing. The
viewer that draws what it reads is td-pdf-view (§9); td-mail and td-web
hand it documents (§10).

Status: this document states the contract the crate is built to. What
exists today is named in §11; a section the crate does not yet meet is
not yet a claim about it.

## 1. Scope

Read for display: ISO 32000-2 (PDF 2.0), and every earlier version
through it, since 2.0 keeps their syntax. A document is read, never
written: no editing, saving, incremental update, form filling or
signing.

What a document carries beyond its pages' appearance is data the
library reports, never something it does:

- **No script runs.** JavaScript, in any action, name tree or field, is
  never read past its dictionary's type. XFA is never read.
- **No reference leaves the document.** An external stream (a stream
  dictionary's `/F`), a file specification, a remote go-to, a launch, a
  submit-form or an import-data action is refused or ignored; a URI
  action is reported to the caller as bytes (§7), which the library
  never follows.
- **No embedded file is extracted**, and no multimedia, 3D or rich
  media is read.
- **No signature is validated.** A signed document is drawn as any
  other.

A document is hostile input: every count, offset, length, depth and
reference in it is checked before it is trusted, and a cycle anywhere a
reference can form one (page tree, form XObjects, resources, `/Prev`,
`/Parent`, `/Length`) ends at a bound rather than recursing.

## 2. Bounds the caller owns

The caller brings:

- the document's bytes, at most `MAX_INPUT` (256 MiB), held by the
  caller for the document's lifetime;
- a `td_alloc::Budget` for the document (its cross-reference index,
  resolved objects and page list), and a child of it for each page it
  interprets, so a page's storage returns when its interpretation ends;
- a work allowance, `u64` units charged per byte lexed, per byte a
  filter emits, per operator and per path segment, so a small document
  that expands or loops is stopped by its cost, not its size;
- a cancel flag (`&AtomicBool`), read at each operator and every 64 KiB
  of filter output.

The library's own fixed bounds, each a `MAX_*` constant in the crate and
named in its refusal:

| Bound | Value | Why |
|---|---|---|
| `MAX_INPUT` | 256 MiB | larger than any mail attachment td fetches |
| `MAX_OBJECTS` | 8 388 607 | ISO 32000 Annex C's indirect-object limit |
| `MAX_NESTING` | 64 | arrays and dictionaries within one object |
| `MAX_XREF_SECTIONS` | 256 | `/Prev` and `/XRefStm` chain |
| `MAX_FILTERS` | 8 | filters on one stream |
| `MAX_STREAM` | 256 MiB | one stream's decoded bytes |
| `MAX_PAGES` | 1 048 576 | pages in the tree |
| `MAX_TREE_DEPTH` | 64 | page-tree levels |
| `MAX_GSTATE` | 256 | `q` nesting on one page |
| `MAX_FORM_DEPTH` | 12 | form XObjects and Type 3 glyphs within one another |

A refusal returns every charge it took. Only a refused reservation or
budget charge is `Error::Resources`; work is `Error::Work`; cancel is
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
store is three td-alloc vectors under the document's budget: nodes,
bytes (decoded strings and names) and an index from object number to
its node. A container's children are contiguous nodes: while it is
parsed they sit on a scratch stack and move to the store when it
closes, so a nested container is a node index among them and parsing
never recurses. A value is a `Copy` handle (`Value`), read through the
document (`doc.dict_get(value, b"Kids")`, `doc.int(value)`), so a
caller may hold many while the store grows. An indirect object is parsed
into the store when first resolved and found there after.

## 4. File structure

1. **Header.** `%PDF-` within the first 1024 bytes; what precedes it is
   skipped, and every offset is taken relative to it.
2. **Cross-reference.** `startxref` is sought in the last 4 KiB. Its
   section is a table or a cross-reference stream (`/W`, `/Index`,
   `/Size`), and each `/Prev`, and a hybrid file's `/XRefStm`, is
   followed; an entry a newer section gave is kept over an older one.
   Object streams (`/Type /ObjStm`) are parsed whole when one of their
   objects is first resolved: each of their objects enters the store
   and the decoded stream is let go.
3. **Repair.** A missing or unreadable `startxref`, a section that does
   not parse, a cycle in the chain, or an entry whose offset does not
   begin `N G obj` for its own number, rebuilds the index once by a
   scan of the whole file for `N G obj`, the last definition of each
   number winning, and takes the trailer from the last `trailer`
   dictionary or cross-reference stream with a `/Root`; with none, from
   the last object of `/Type /Catalog`. A document that cannot be
   repaired is refused (`Error::Structure`).
4. **Streams.** A stream's data starts after its keyword's end of line.
   A `/Length` that is indirect is resolved, at most one level; one
   that does not land on `endstream` (allowing an end of line before
   it) is replaced by the distance to the next `endstream`.
5. **Encryption.** A trailer with `/Encrypt` is refused
   (`Error::Encrypted`), a document's own refusal the viewer shows in
   place of its pages. The standard security handler is a later
   increment (§11): it needs MD5, RC4 and AES-CBC in td-primitives,
   each admitted under that crate's rules with an exception recorded
   for primitives that authenticate nothing, and td-primitives is
   std-linked, so decryption sits behind a trait the caller implements,
   not a dependency of this crate.

## 5. Filters

A stream's `/Filter` and `/DecodeParms` name a chain of at most
`MAX_FILTERS`, applied in order, each held to `MAX_STREAM` and the
caller's limit and charged as work:

- `FlateDecode`: td-inflate's raw reader over the data past the zlib
  header, so a stream with a bad Adler-32 or trailing bytes still
  decodes, as every reader allows; a truncated stream is refused.
- `LZWDecode`: own decoder, codes MSB-first, `/EarlyChange` 1 by
  default.
- `ASCIIHexDecode`, `ASCII85Decode`, `RunLengthDecode`: own decoders;
  hex takes either case and white space, and a final odd digit is
  followed by 0.
- Predictors, after Flate or LZW: TIFF predictor 2 and PNG predictors
  10 to 15, with `/Colors`, `/BitsPerComponent` and `/Columns`; PNG's
  per-row filter byte governs whatever predictor from 10 up is named.
- `DCTDecode`, `JPXDecode`, `CCITTFaxDecode` and `JBIG2Decode` end the
  chain undecoded: the stream layer returns the bytes before them and
  names the image filter, which only the image path (§6) reads.
- `Crypt` is refused with the document's encryption.

An unknown filter refuses that stream; a page that needed it draws the
rest (§6).

## 6. Pages and content

**The page tree.** `/Pages` is walked once, when the document opens,
into a page list under the document's budget: each page's object and
its inherited `/Resources`, `/MediaBox`, `/CropBox` and `/Rotate`. A
node seen twice, a `/Kids` entry that is not a page or pages node, or a
depth past `MAX_TREE_DEPTH` is skipped. The crop box, clipped to the
media box, is the page's size.

**The interpreter.** A page's `/Contents`, one stream or an array whose
streams are joined at token boundaries, is lexed into a bounded operand
stack and played per ISO 32000-2 §8 and §9 into the caller's `Device`:
a trait whose calls are fill and stroke of a path under a transform,
clip, an image under a transform, a glyph, and group begin and end.
Graphics state (`q`/`Q`, `cm`, line width, cap, join, miter limit,
dash, `gs` with its `/LW`, `/LC`, `/LJ`, `/ML`, `/D`, `/CA`, `/ca`,
`/Font`) lives in the interpreter; the device is given each primitive
whole, with its colour already converted to RGBA and its clip as the
path it was set by. An operator with operands of the wrong kind or
count is skipped, as readers do; an unknown operator is skipped; a
`Q` with no `q` is ignored, and the stack is unwound at the end of each
content stream and form.

A page that cannot be drawn whole is drawn as far as it can be: an
image whose filter is not read, a font with no usable program, or a
skipped operator leaves a gap, and the page reports which of those it
met (`Missing`) so the viewer can say what it did not show. Only a
resource or work refusal, cancel, or a document error stops a page.

**Colour.** DeviceGray, DeviceRGB and DeviceCMYK, the last by the naive
complement; CalGray and CalRGB as their device spaces; ICCBased as its
`/Alternate`, else the device space of its `/N`; Lab by CIE's formula
to sRGB; Indexed; Separation and DeviceN through their alternate space
and tint transform. Functions of types 0, 2, 3 and 4 are evaluated,
type 4's calculator under its own operand-stack and operator bounds.
No ICC profile is read.

**Images.** Image XObjects and inline images, 1 to 16 bits per
component with `/Decode`, image masks, colour-key `/Mask`, stencil
`/Mask` and `/SMask`. JPEG goes through td-jpeg, which reads one and
three components; a four-component (CMYK or YCCK) JPEG, JPX, CCITT and
JBIG2 are `Missing` until a decoder for each is admitted.

**Transparency.** Constant alpha (`/CA`, `/ca`) and isolated groups by
opacity. Soft masks, blend modes other than Normal and knockout groups
are drawn as Normal with no mask and reported `Missing`.

**Shading and patterns.** Tiling patterns, and axial and radial
shadings (types 2 and 3) as patterns and through `sh`. Function-based,
free-form, lattice and mesh shadings (types 1, 4 to 7) are `Missing`.

**Annotations.** A page's annotations draw their normal appearance
stream (`/AP /N`, by `/AS` where it is a dictionary) unless hidden or
not to be printed by `/F`. A link annotation is reported to the caller
with its rectangle and its target: a page of this document, by `/Dest`
or a go-to action, or a URI action's bytes (§1).

## 7. Text and fonts

The interpreter keeps text state (`BT`/`ET`, `Tc`, `Tw`, `Tz`, `TL`,
`Tf`, `Tr`, `Ts`, the text and line matrices) and lays each shown
string's character codes as glyphs by the font's widths. The device is
given each glyph as a font, a glyph and its transform, with the
character's Unicode text where the font says it (below), so one pass
both draws and extracts.

**Fonts.**

- Simple fonts (`Type1`, `MMType1`, `TrueType`) map codes to glyphs
  through `/Encoding` (a base encoding of Standard, WinAnsi, MacRoman or
  MacExpert, and `/Differences`) and the font program's own encoding,
  charset or cmap, and place them by `/Widths`.
- Composite fonts (`Type0`) read `Identity-H` and `Identity-V`, and an
  embedded CMap stream; other predefined CMaps need Adobe's CMap data,
  which td does not pin, and are `Missing`. Their CID fonts place
  glyphs by `/W` and `/DW`, and a `CIDFontType2`'s `/CIDToGIDMap`.
- `Type3` glyphs are content streams the interpreter plays itself,
  within `MAX_FORM_DEPTH`.
- Embedded programs are handed to the device as bytes with their kind
  (`FontFile2` TrueType, `FontFile3` CFF or OpenType, `FontFile` Type 1),
  so the outlines are read where the rasterizer is (§9).

**Fonts a document does not embed.** The standard 14 and any other
unembedded font are drawn with the Noto faces td-ui already pins: Mono
for a fixed-pitch font or a Courier, Serif for a serif font or a Times,
Sans otherwise; Symbol and ZapfDingbats with what Noto covers. Glyphs
are placed by the document's `/Widths`, unscaled, so a line keeps the
length its author set; a standard-14 font with no `/Widths` is placed by
Noto's own advances, and its lines may be longer or shorter than
intended. This was the user's decision over pinning Adobe's metrics or
metric-compatible faces: no new pinned data, at the cost of that drift.

**Unicode.** A font's `/ToUnicode` CMap first; else the glyph name its
encoding gives, by `uniXXXX` and `uXXXX[XX]` forms and a table of the
Latin glyph names the standard encodings use, each with the character
ISO 32000-2 Annex D's table shows for it, written in this crate's source
from the standard; else nothing, which
draws but cannot be found or copied.

## 8. Outline and navigation

The document outline (`/Outlines`), page labels (`/PageLabels`) and
named destinations (`/Dests`, the `/Names` tree's `/Dests`) are read on
request, each under the document's budget and a count bound, for the
viewer's contents pane and its links.

## 9. The viewer: td-pdf-view

td-pdf-view is a td-ui program, its own crate with its own design
document when it lands. Its contract with this crate:

- It implements `Device` over td-ui's coverage rasterizer
  (`td_ui::coverage::Rasterizer`, `td_ui::stroke`), not td-page's
  vector painter, whose display list is built only from SVG text and
  holds no images or glyphs. It composites what the rasterizer covers
  itself, through `td_ui::coverage::Spans`, and samples images under an
  arbitrary transform with a sampler of its own.
- Glyph outlines come from the program bytes §7 hands over: TrueType
  through `td_ui::sfnt`, once it reads a font with no Unicode cmap by
  glyph id; CFF through a `no_std` reader td-ui can also use for the
  OpenType-CFF faces it refuses today; Type 1 later.
- Pages are drawn on a render thread into tiles at the window's scale
  and zoom, each under a child budget and a work allowance, with a
  cancel flag the window sets when the view moves on.
- It reads one document per window, from a path or from standard input
  (`-`), and opens nothing else: a link to a page moves the view; a URI
  is passed to the program's opener only when the person activates it.

## 10. Reaching the viewer

td-mail and td-web open a PDF in td-pdf-view in both configurations
(APPLICATIONS.md §X, "The two-configuration rule").

**On td.** td-pdf-view is a static application on td's runtime, the
fourth after mail, news and web, with its own service account, no
network and no fetch service, no file grant, and an allowlist seccomp
program (APPLICATIONS.md, "Per-application allowlists", which calls a
fourth such application a decision: the user made it, for confinement
like td-web's over rendering inside td-web or td-mail). A document
reaches it only through the portal: the portal's `OpenFile` reads the
handed descriptor (a file td-mail saved, through td-open, or a pipe
td-web writes its kept body to), and sends a document whose first 1024
bytes hold `%PDF-` to td-pdf-view's own handoff directory, anything
else to Firefox's, as today.

**On a host.** `./install-apps` installs td-pdf-view in `~/.local/bin`
for direct use, and beside td-mail and td-web in `~/.local/lib/td`, as
a companion `td-net launch` names to them (APPLICATIONS.md §X.7), so a
foreign distribution (Guix, Debian, anything with a Wayland session)
needs nothing of its own desktop's file associations. A launch of
td-mail or td-web passes the companion's path in `TD_PDF_VIEWER`,
removed from the environment when it is absent, so a variable left in
the caller's shell never names another build's. Given it, td-mail opens
a saved attachment that sniffs as PDF with it, every other attachment
with `$OPENER` or `xdg-open` as now, and td-web runs it with `-` and
writes the body to its standard input. Without it, both behave as they
do today. The viewer runs unjailed as the caller, as every §X.7
program does.

## 11. State and increments

The crate is designed here and built in order, each increment a
reviewed commit that passes on its own:

1. This document.
2. Syntax, store, cross-reference and repair, filters, page tree.
3. Interpreter, colour, images, TrueType text, Noto substitution; the
   device trait and golden-image tests of a reference painter.
4. td-pdf-view, run on a host as `td-pdf-view FILE`.
5. CFF fonts.
6. Packaging, confinement and the portal handler on td; the host
   companion; td-mail and td-web opening PDFs.
7. Find, selection and copy.
8. Then, in order: the standard security handler, Type 1 fonts, soft
   masks and blend modes, the remaining shadings, CMYK JPEG, and JPX,
   CCITT and JBIG2.

Built so far: nothing; this document only.
