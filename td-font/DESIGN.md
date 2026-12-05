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
and `outline`); `Outline` (`new`, `clear`, `is_empty`, `points`,
`contours`, `push_contour`, and `overlap` with `set_overlap` for the
font's overlap flags), the caller's storage, reused across glyphs so a
steady state allocates nothing; `Point` in font units with its
on-curve bit; `Error` (`Truncated`, `Missing`, `Unsupported`,
`Malformed`, `Limit`, each naming its item); and the bounds
`MAX_FONT_BYTES` (32 MiB), `MAX_TABLES`, `MAX_POINTS`,
`MAX_CONTOURS`, `MAX_COMPONENTS` and `MAX_DEPTH`.

The reader's growth (an outline's vectors, the table directory) is the
allocation debt `builder/allocation-debt.tsv` records for
`td-font/src/sfnt.rs`; moving it onto caller-supplied storage
throughout is its own increment.

## 2. How it is consumed

- **td-ui** depends on td-font and re-exports the module as
  `td_ui::sfnt`, so its consumers and its own modules (`coverage`,
  `face`, `face_file`) name it as before (td-ui/DESIGN.md, "Reader and
  coverage").
- **The compositor** mounts `src/sfnt.rs` by path, beside td-ui's
  `coverage`, `atlas`, `face` and `face_file`, in its host build and in
  its direct-rustc target build (td-compositor/DESIGN.md, "Chrome
  text"); the target build already links td-std's library.
- **td-recipe-eval** mounts it by path too, for its screen oracles; the
  control-plane workspace takes no roster crate, and names `alloc` as
  `td_std` for its mounted files, as it does for td-encoding's (and
  the engine for td-inflate's).
- **td-pdf** will depend on it for what a PDF's font programs need
  (below).

So that every mounter can compile it, `src/sfnt.rs` names nothing of
std, nothing of its mounter (`crate`, `super`), declares no module and
mounts no file, and takes its heap type as `td_std::vec::Vec`, which
every mounter has; `src/lib.rs` holds the crate-level attributes a
mounted file cannot, and its test holds `sfnt.rs` to those rules.

## 3. Tests

The reader's behaviour is tested through td-ui's re-export, where its
fixtures already were: `td-ui/tests/sfnt.rs` encodes its own fonts (every
compact coordinate form, composites, the cmap formats and each refusal)
and rasterizes them through td-ui's `coverage`. td-font's own test pins
the mount rule (§2).

## 4. Roadmap (not normative)

What td-pdf needs, each its own increment with its contract stated
here when it lands (td-pdf/DESIGN.md §8.2):

- fonts read by glyph id, with no Unicode cmap: the (3,0) and (1,0)
  cmaps of formats 0, 4 and 6 and the `post` table's glyph names, and
  no `hhea` or `hmtx`, whose widths a PDF gives itself;
- CFF, alone (`FontFile3` `/Type1C`, `/CIDFontType0C`) or in an
  OpenType program, with its charset, encoding and charstrings, its
  subroutine depth bounded;
- outlines delivered into a caller's sink with no allocation, for
  td-pdf's `no_std` interpreter.
