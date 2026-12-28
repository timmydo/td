# td-inflate

One dependency-free, safe Rust inflater for gzip, zlib and raw DEFLATE,
and td's DEFLATE encoder ("The encoder"),
`no_std` over td-std (`td-std/DESIGN.md`) with td-alloc's reservations. The
library exposes bounded byte decoders and opens no file: the engine's
`gzip_file.rs` reads a whole gzip file, refusing input past
`MAX_GZIP_INPUT_BYTES`, for builder source extraction and td-net's Debian
root layer.
`decompress_bytes_with_limit` decodes gzip, including concatenated
members; `decompress_zlib_with_limit` decodes HTTP deflate (RFC 1950 zlib
framing, not the nonstandard raw-DEFLATE variant). Both verify framing and
checksums, refuse trailing data and stop before exceeding the supplied
output limit. Gzip checks each member's CRC, size and optional header CRC.
Zlib checks its method, window declaration, header check and Adler-32;
preset dictionaries are unsupported. Raw decoding reports its consumed
prefix or requires an exact size and complete input. `adler32`, the
checksum zlib framing ends with, is public for a caller that frames
raw streams itself, as td-woff does a WOFF table's (td-woff/DESIGN.md).

`decompress_gzip_checked` performs the same bounded gzip decode with
allocation-free `GzipError` diagnostics. Append up to the specified
number of new bytes to caller storage. Restore the previous contents
on failure and retain any capacity. Report reservation refusal in
the raw decoder and in member aggregation as
`GzipError::Deflate(RawError::Allocation)`. The String adapter renders
these diagnostics for existing callers.

`decompress_gzip_streaming` decodes the members of a gzip stream of any
length, for a file a person names, as td-util's gunzip and `tar -z` do. The
caller's `read` fills a buffer it supplies, and its sink takes the output in
runs of at most `WINDOW_BYTES` from the window it supplies; a run reaches the
sink before its member's checksum is known, so nothing made of them counts
until the decoder returns without an error. It holds those two buffers
and a block's tables alone, so it bounds neither input, output, members nor
blocks: its work follows the bytes read and made, and a caller that must
bound them does so in `read` and its sink. `decompress_zlib_streaming`
uses the same window and callbacks for one zlib stream. It checks the
Adler-32 trailer incrementally and requires the input to end there.
The fetch service uses both streaming decoders for navigations and
publishes a successful end only after decoding succeeds.

`decompress_raw_exact` does the same with one raw stream, for a caller that
knows its size: the stream makes exactly `expected` bytes and ends where
its input does, or it is an error. Those bytes are its bound; the engine
decodes an OSTree file object so.

`decompress_raw_prefix_checked` uses allocation-free `RawError` values.
`decompress_raw_prefix_preallocated_checked` first reserves the caller's
validated output bound once, for formats such as PNG that know it. Nonzero
bounds up to 16 MiB round up to a power of two so repeated decodes reuse
common buffer sizes; larger bounds reserve exactly. It still refuses
output past the original bound and returns the consumed input prefix.
The ordinary raw entry point retains incremental growth.
`decompress_raw_prefix_bounded` also accepts a remaining block allowance,
capped at the decoder limit, and reports the blocks used. This lets
td-git charge all entries in a pack against one allowance.
`decompress_raw_prefix_from` reads through caller storage with the same
block and output allowances. The caller bounds the input. Resume at
the reported prefix length, excluding any bytes read ahead.
`decompress_raw_prefix_streaming` holds no output at all: each byte is
handed to the caller's sink as it is made, and only DEFLATE's history,
`WINDOW_BYTES` (32 KiB, the furthest distance a stream may name), is
kept, in storage the caller supplies; a shorter window is refused before
any input is read, and a sink's refusal stops the stream with it. It is
for a reader that consumes its output as it comes, an image's rows say,
so they are never held whole. The
same block loop writes to either through one private `Output` trait, a
`Vec` growing as before or the window, so the bounds, errors and
consumed prefix are the whole buffer's.
Before copying a match, check the distance and output limit and
reserve the entire match. Resize a whole buffer through td-alloc,
then copy from the available history in chunks. When the match
overlaps itself, the new bytes extend the pattern available to the
next copy. The window delivers one byte at a time so a sink can
stop mid-match.
The caller passes the reservation policy through each decoder, including
gzip member aggregation, output growth and Huffman tables. Engine source
extraction passes `Alloc::UNLIMITED`. The bounded gzip file reader uses the
same policy for the initial input buffer, growth after stat, and decoding.
PNG passes its caller's reservation policy into
the raw reader. All raw-decoder buffers reserve fallibly before growth.
Fixed alphabets use complete, read-only prefix tables built at compile
time. Stored and fixed blocks take no table reservations, so both can
stream through a caller's window with zero allocation allowance. Dynamic
tables still charge the caller. The older String-returning entry points adapt these errors
for existing callers and are outside the allocation-free error guarantee.

In every decoder but `decompress_gzip_streaming`, `decompress_zlib_streaming` and
`decompress_raw_exact`, input is bounded at 257 MiB, gzip members at 4096 and DEFLATE blocks at
2^20 per decode, shared across gzip members. Huffman lookup is bounded by
15 code bits. Each tree keeps a fixed 1 KiB table for codes of up
to nine bits. Longer codes and holes use the bit reader. The reader
buffers up to 47 bits, fetching four little-endian bytes at a time
or a shorter final fragment. A short lookup requires all bits of its
code even at the end of input. Both the consumed prefix and the start
of a stored block exclude unread whole bytes in the buffer.
Code-length trees must be complete.
Literal/length and
distance trees may also have just one one-bit code. A distance tree
may be empty if no match needs a distance. The literal/length tree
must always include the end-of-block symbol.
Output grows only after checking its bound; gzip holds the
aggregate output and at most one bounded member before appending it.
Callers supply any tighter input, output and concurrency budgets.

`src/gzip.rs` owns the sole inflater. The dependency-free control-plane
workspace, td-png and direct-rustc target recipes mount that same source,
with the engine's shared CRC/Adler module, preserving their existing build
shape. The compositor session tests and the td-https host test that
compares HTTPS Git servers mount it too. The file names its heap
types as `td_std::format`, `td_std::string` and `td_std::vec`, so each
mounter supplies `td_std`: td-util, td-png and td-compositor (which
mounts `gzip.rs` in its tests alone) depend on td-std, td-util's and
td-compositor's recipes build its rlib, and the engine, whose workspace
takes no crate beyond its own, names `alloc` as `td_std`. The td-https
host test uses the same alias. `src/lib.rs`,
the crate root, carries the `no_std` attribute a mounted file cannot,
and its test holds `gzip.rs` to those three names and to no `std` path.
td-net uses the Cargo library for fetch-service decoding. There is no
registry dependency, unsafe code, shell or host decompression tool.
Recipe source staging and both control-plane fingerprints include the
relocated implementation. td-web, td-mail and td-news do not change.

## The encoder

`src/deflate.rs` is td's one DEFLATE encoder, public as `deflate`,
through which td-git compresses the pack entries it writes.
td-util's gzip, td-png's encoder and, through it, td-compositor's
screenshots mount it by `#[path]` beside `gzip.rs`, and it names its
heap types and the CRC the same way, so the root's test holds it to the
same words (`td_std`'s `vec` alone).

LZ77 runs over hash chains of three-byte prefixes: greedy at levels 1
to 3, lazy from 4 (a match is emitted only if the next position has
no longer one), with zlib's per-level chain, lazy, good and nice
lengths, so a level costs and gains about what zlib's does. A
three-byte match further than 4,096 back is a literal. Matches reach
back at most 32,767 bytes, one short of the window, so a candidate's
chain link is never the slot the current position just took. Each
block holds at most 16,384 tokens and is written in whichever of a
dynamic Huffman code, the fixed code or stored blocks costs fewest
bits. Dynamic codes come from a two-queue Huffman build over the
block's counts, its weights halved (never below one) until no code
passes 15 bits, or 7 for the code-length code. Every tree has at least
two codes, so each is complete, as every reader requires of the
code-length code and accepts of the others. The output depends only on the
input and the level.

`compress_into(scratch, level, input, sink)` allocates nothing: the
hash heads, one window of chain links and one block's tokens are the
caller's `SCRATCH_WORDS` (81,920) words, 320 KiB, reusable across calls
whatever they hold, of which a short input clears only a table sized
to it. Output goes to the sink a run of at most 4 KiB, or one stored
block's bytes, at a time, from a 4 KiB buffer on the stack; a refusal
ends the stream with the sink's error. Work is linear in the input:
one call visits at most `STEPS_PER_BYTE` (64) chain candidates per
input byte plus 65,536 before every later search visits one, each
comparing at most 258 bytes, and a block's codes take a fixed bound of
Huffman builds over at most 288 symbols. Table positions restart every
GiB of input so they fit a word. `compress` and `gzip` hold the whole
output, for td-png and tests, and are outside the caller-storage rule.

A stream past what a caller holds is made of parts, one call of
`compress_part_into` each and all but the final one without `last`: such a
part ends at a byte, in an empty stored block, and the next finds no match
in it. td-util's gzip compresses 16 MiB at a time so, between
`gzip_header` and the checksum and size it keeps itself; one part gives the
bytes of `gzip`.

On this repository's 5,359 tracked files (163 MB) at level 6 the
encoder writes 54.8 MB of raw DEFLATE, as zlib's level 6 does within
0.2%, at about 63 MB/s on one core of the development host; level 1
writes 61.3 MB at 180 MB/s and level 9 54.5 MB.

## Tests

Tests retain the original stored, fixed and dynamic Huffman, malformed
stream, checksum, output-bound, block-budget and member-budget cases.
The streaming reader is held to the whole buffer's bytes, consumed
prefix and output-bound error, over a stream whose history wraps its
window at the furthest distance (`src/lib.rs`, outside the mounted file).
Zlib tests cover framing, dictionary refusal, checksum, trailing bytes,
empty output and every truncated prefix. Fetch-service loopback tests
exercise negotiation and framing through the actual HTTP reader. PNG's
independent oracle suite continues to check image decoding. The
encoder is read back by the inflater at every level over text, source,
noise, runs and every byte value in the fixed code, each block form
where it is smallest, matches almost a window back across blocks,
reused scratch against fresh, a short scratch and a refusing sink, and
skewed counts against the length limits and completeness.

Allocation helpers use the sibling `td-alloc` implementation under its
reservation and error contract (`td-alloc/DESIGN.md`).
