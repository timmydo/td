# td-inflate

One dependency-free, safe Rust inflater for gzip, zlib and raw DEFLATE,
`no_std` over td-std (`td-std/DESIGN.md`) with td-alloc's reservations. The
library exposes bounded byte decoders and opens no file: the engine's
`gzip_file.rs` reads a whole gzip file, refusing input past
`MAX_GZIP_INPUT_BYTES`, for builder source extraction, td-net's Debian
root layer and td-util's `tar -z`, which mounts it.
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

Input is bounded at 257 MiB, gzip members at 4096 and DEFLATE blocks at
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

Tests retain the original stored, fixed and dynamic Huffman, malformed
stream, checksum, output-bound, block-budget and member-budget cases.
The streaming reader is held to the whole buffer's bytes, consumed
prefix and output-bound error, over a stream whose history wraps its
window at the furthest distance (`src/lib.rs`, outside the mounted file).
Zlib tests cover framing, dictionary refusal, checksum, trailing bytes,
empty output and every truncated prefix. Fetch-service loopback tests
exercise negotiation and framing through the actual HTTP reader. PNG's
independent oracle suite continues to check image decoding.

Allocation helpers use the sibling `td-alloc` implementation under its
reservation and error contract (`td-alloc/DESIGN.md`).
