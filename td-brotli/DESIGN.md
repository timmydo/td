# td-brotli

## Contract

`decode` reads a single [RFC 7932](https://www.rfc-editor.org/rfc/rfc7932.txt)
stream from memory. The caller owns the input, writable output, separate
word scratch and work allowance. The function returns the exact output
length. A container that promises a particular length checks that result.
On error discard the output. Neither output nor scratch needs clearing
between calls. The caller provides fresh limits for each independent
stream and chooses what to report or try next.

There is no allocator, I/O, recursion, external dictionary or dependency.
This crate does not fetch fonts, parse WOFF, handle HTTP or enable the
nonstandard large window extension.

## Bounds

- A length field admits at most 16 MiB per meta-block. Before decoding
  any of it, check its end against the output slice and charge the whole
  decoded size. The slice is also the history, with references limited
  to bytes already written and at most the stream's window. Copy in
  order for overlap. A greater distance indexes the fixed dictionary
  with the transformed result checked against the remaining block.
- `SCRATCH_WORDS` is 409,780 u16 words, enough even at all independent
  maxima. A smaller slice can work for smaller tables. Each of three
  block categories needs at most two prefix codes for switching, over
  258 types and 26 counts. Up to 256 types each need a literal mode,
  64 literal and 4 distance map entries, and at most one code per
  category per index across 256 indexes. Alphabets have at most
  256 literal, 704 command and 520 distance symbols. Each code has
  16 additional length counts. Partition anew each meta-block.
  Smaller temporary arrays, including the 704 code lengths and a
  single 272-symbol map code, have fixed stack bounds.
- Each call spends a unit per meta-block, metadata byte, decoded byte,
  command (even a dictionary transform emitting nothing), prefix table
  word and explicit map entry. Moving an index to the front spends a
  further unit per preceding entry. The number of block switches is
  bounded by the number of commands, distances and literals. Prefix
  paths are at most 15 bits and repeated lengths fill only slots in
  their alphabet. Parsing or copy loops either have fixed bounds or
  are covered by these charges. Work is an operation count, not time.
- A truncated field, malformed code, padding, invalid distance,
  overrun or trailing byte fails the stream. Distinct errors identify
  exhausted output, scratch or work. Empty and uncompressed blocks
  use no scratch. No code depends on prior scratch contents.

The fixed data and attribution required for binary distribution are
in [data/README.md](data/README.md). Tests build compressed streams,
including the single-symbol repeat example of §3.5, a block switch
with a run-coded context map and an expansion from under 16 bytes
to 2 MiB. They exercise refusals and check the standard's checksums.
