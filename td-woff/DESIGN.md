# td-woff

td's reader of the containers a web font comes in: a bounded, `no_std`
library that says which container a font's bytes are in and decodes
WOFF 1.0 into the sfnt bytes td-font reads (td-font/DESIGN.md), in
storage its caller supplies. It opens no file and reads no environment;
a caller hands over the bytes, as td-web does with a page's
`@font-face` sources (td-css/DESIGN.md, "Font faces"). A font file is
untrusted input: every read is bounded and a malformed file is refused
by name, never a panic.

## Containers

`sniff` reads a font's first four bytes and nothing more:

- `TrueType`: an sfnt of TrueType outlines, version `00 01 00 00` or
  Apple's `true`, which td-font reads as it is;
- `Cff`: an sfnt of CFF outlines (`OTTO`), which td-font's face reader
  refuses by name;
- `Collection` (`ttcf`), which td-font refuses;
- `Woff` (`wOFF`), which `Woff` decodes (below);
- `Woff2` (`wOF2`), which td does not decode: WOFF 2.0 needs a Brotli
  decoder and the format's table transforms;
- `Unknown`: anything else, or fewer than four bytes.

## WOFF 1.0

[WOFF File Format 1.0](https://www.w3.org/TR/WOFF/), a W3C
Recommendation: an sfnt's tables, each stored or compressed as a zlib
stream, behind a header and a directory of its own.

`Woff::read` checks the header and directory before anything is
decoded, and refuses, each naming its item:

- a file shorter than the 44-byte header, a signature other than
  `wOFF`, a flavour other than TrueType's two and `OTTO` (a collection
  cannot be wrapped), a `length` field other than the file's length, a
  table count of zero or past `MAX_TABLES` (64, td-font's), a
  `reserved` field not zero, and a directory past the file;
- a table whose offset is inside the header or directory, past the
  file with its stored length, or not on a four-byte boundary; whose
  stored length passes its own (`origLength`); whose own length passes
  `MAX_SFNT_BYTES` (32 MiB, td-font's); a tag not greater than the one
  before it (the directory is sorted, and no tag repeats); and a table
  overlapping another, or the metadata or private block;
- a metadata or private block with a length and no offset, or one
  inside the header or directory or past the file, and the two blocks
  overlapping;
- a decoded size, the sfnt's 12-byte header, 16 bytes a table and each
  table padded to four, past `MAX_SFNT_BYTES`.

The header's `totalSfntSize` and version fields, and the metadata and
private blocks' contents, are not read: the decoded size is computed,
not taken. The overlap checks compare each table with every one before
it, at most 2,016 comparisons at 64 tables.

`sfnt_len` is the decoded size, so a caller holds the font's storage to
its own budget before it decodes: td-web asks it before charging a
face. `flavor` says whether the font holds TrueType or CFF outlines.
`decode(out, window, admission)` writes exactly `sfnt_len` bytes into
the caller's `out`, refusing storage of any other size: the sfnt header
with its search fields computed from the table count, a record a table
in the directory's order with its own length and the checksum the
directory gives, the offsets laid one after another from the end of the
records, and each table at its offset, zero-padded to four. A table
whose stored length is its own is copied. Any other is a zlib stream
(RFC 1950): a deflate method, a window no larger than 32 KiB, a header
check that holds and no preset dictionary, then raw DEFLATE inflated by
td-inflate straight into the table's place in `out`
(`decompress_raw_prefix_streaming`), held to the table's length: it
must make exactly that many bytes, and its four-byte Adler-32 trailer
(td-inflate's `adler32`) must end the stored bytes and match. `window`
is DEFLATE's history, at least `WINDOW_BYTES` (32 KiB), the caller's;
`admission` admits td-inflate's Huffman tables, the one allocation a
decode makes (a few hundred entries a dynamic block). A refused decode
leaves part of a font in `out`, the caller's to discard.

Its error is `Error`: `Truncated`, `Malformed` and `Limit` naming their
item, `Storage`, and `Inflate` carrying td-inflate's `RawError`.

## Trust and build

A standalone `td-*` roster crate (AGENTS.md, "Rust code"): `no_std`
over td-inflate (and through it td-alloc and td-std), no external
dependency, `unsafe_code` forbidden, and Clippy denying production
panics and unchecked indexing. td-font is a development dependency
alone, for the tests' round trip.

## Tests

`tests/woff.rs` builds fonts byte by byte as td-font's own tests do,
wraps them as WOFF files, their tables stored or deflated by a small
fixed-Huffman encoder in the test, and holds:

- each container by its first four bytes;
- a WOFF of stored tables, and one mixing stored and deflated ones (a
  thousand-glyph font, `cmap`, `head`, `hhea`, `hmtx` and `loca`
  deflated, `glyf` and `maxp` stored), decoded to the very sfnt they
  were made from, byte for byte, which td-font then reads;
- metadata and private blocks passed over; the CFF and Apple flavours
  and a collection refused;
- storage of any other size refused, and a window too short;
- each header and directory refusal above, one change to a good file
  at a time, and the two blocks overlapping;
- a decoded size past the bound and a table count past `MAX_TABLES`
  refused, `MAX_TABLES` itself read;
- each zlib refusal: header, check, preset dictionary, checksum,
  trailing and short trailers, a stream that makes too few bytes, one
  that makes too many, and one empty;
- three thousand files mutated from two good ones, by bit flips, bytes
  in the header and directory, truncation and scattered bytes, each
  read or refused without a panic, and those that decode read by
  td-font without one.
