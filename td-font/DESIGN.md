# td-font

td's reader of font programs: a bounded, `no_std` library over td-std
that takes a font's bytes and gives its metrics, its character maps and
its glyphs' outlines. It opens no file and reads no environment, clock
or descriptor: a consumer hands over the bytes. It is shared, so one
reader serves every consumer: td-ui's faces, the compositor's chrome
text, the recipe evaluator's screen oracles, and td-pdf (td-pdf/DESIGN.md
§8.2).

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
bounds of every glyph), `glyph_count`, `glyph` for a scalar, `advance`
and `outline`); `Outline` (`new`, `with_storage`, `clear`, `is_empty`,
`points`, `contours`, `push_contour`, and `overlap` with `set_overlap`
for the font's overlap flags), the caller's storage, reused across
glyphs so a steady state allocates nothing; `Point` in font units with
its on-curve bit; `Error` (`Truncated`, `Missing`, `Unsupported`,
`Malformed`, `Limit`, `Refused`, each naming its item); `Grow`, the
storage an outline grows into; and the bounds `MAX_FONT_BYTES` (32
MiB), `MAX_TABLES`, `MAX_POINTS`,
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
store refused. `clear` empties all three stores. `Vec`'s growth, and
the table directory's, are the allocation debt
`builder/allocation-debt.tsv` records for `td-font/src/sfnt.rs`; `Grow`
keeps `sfnt.rs` naming nothing but `td_std`, so every mounter (§2)
compiles it as before.

## 2. How it is consumed

- **td-ui** depends on td-font and re-exports the module as
  `td_ui::sfnt`, so its consumers, its own modules (`face`,
  `face_file`) and td-coverage's `coverage` name it as before
  (td-ui/DESIGN.md, "Reader and coverage").
- **The compositor** mounts `src/sfnt.rs` by path, beside td-coverage's
  `coverage` and td-ui's `atlas`, `face` and `face_file`, in its host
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
mounts no file, and takes its heap type as `td_std::vec::Vec`, which
every mounter has; `src/lib.rs` holds the crate-level attributes a
mounted file cannot, and its test holds `sfnt.rs` to those rules.

## 3. Tests

The reader's behaviour is tested through td-ui's re-export, where its
fixtures already were: `td-ui/tests/sfnt.rs` encodes its own fonts (every
compact coordinate form, composites, the cmap formats and each refusal)
and rasterizes them through td-ui's `coverage`. td-font's own unit tests
pin the mount rule (§2) and its manifest. `tests/embedded.rs` builds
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

## 4. Roadmap (not normative)

What td-pdf needs, each its own increment with its contract stated
here when it lands (td-pdf/DESIGN.md §8.2):

- CFF, alone (`FontFile3` `/Type1C`, `/CIDFontType0C`) or in an
  OpenType program, with its charset, encoding and charstrings, its
  subroutine depth bounded.
