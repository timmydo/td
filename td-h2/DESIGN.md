# HTTP/2 frames and HPACK

td-h2 is td's HTTP/2 wire layer: the frame codec of RFC 9113 and the
header compression of RFC 7541. It is `no_std` over `core` alone, with
no dependencies, no I/O, no clock and no allocation: every buffer and
table is storage its caller owns, sized by the caller, and every input
it reads comes from a network peer and is treated as hostile. It forbids
`unsafe`. Stream state, flow control and settings semantics belong to the
connection that uses it, not to this layer.

## Frames

`frame::split` takes the first complete frame from the front of the
caller's received bytes. It reads the nine-octet header first and refuses
a frame longer than the receiver's `SETTINGS_MAX_FRAME_SIZE` from the
header alone, as a FRAME_SIZE_ERROR connection error, so a reader never
holds more than one header and one frame of that size; an incomplete frame
asks for more bytes. `frame::decode` then checks the frame's fixed layout
(RFC 9113, "Frame Definitions") and returns a `Frame` whose payload slices
borrow the input:

- the stream rules: DATA, HEADERS, PRIORITY, RST_STREAM, PUSH_PROMISE and
  CONTINUATION on stream 0, and SETTINGS, PING and GOAWAY on any other
  stream, are PROTOCOL_ERROR connection errors;
- the lengths: RST_STREAM and WINDOW_UPDATE of other than four octets,
  PING of other than eight, GOAWAY shorter than eight, SETTINGS not a
  multiple of six or an acknowledgement with a payload, a padded frame
  without its pad length, a PUSH_PROMISE too short for its promised
  stream and a HEADERS frame too short for its priority fields are
  FRAME_SIZE_ERROR connection errors; a PRIORITY frame of other than five
  octets is a FRAME_SIZE_ERROR on its stream;
- padding as long as the rest of the frame or longer, a HEADERS frame's
  priority fields included, is a PROTOCOL_ERROR
  connection error; DATA keeps its whole payload length, padding included,
  for flow control;
- a WINDOW_UPDATE of zero is a PROTOCOL_ERROR, on the connection for
  stream 0 and on the stream otherwise; a stream whose priority names
  itself is a PROTOCOL_ERROR on that stream; priority fields are otherwise
  parsed and ignored, as RFC 9113 deprecates the scheme they signal;
- the reserved bit of every stream identifier and window increment is
  ignored; a frame type RFC 9113 does not define is returned as `Unknown`
  for the receiver to ignore.

The writers (`write_settings`, `write_headers` for HEADERS and
CONTINUATION, `write_data`, `write_window_update`, `write_rst_stream`,
`write_ping`, `write_goaway` and the SETTINGS acknowledgement) write one
unpadded frame into a caller buffer and return its length, or `TooSmall`
when it does not fit, having written nothing the caller will read.

An `Error` names whom a violation ends: the connection (a GOAWAY with
its code) or one stream (an RST_STREAM with its code).

## HPACK decoding

A `Decoder<CAP>` holds one connection's decoding table in `CAP` octets.
Its maximum size is the `SETTINGS_HEADER_TABLE_SIZE` its owner
advertised, cut to `CAP` and to 65,535; the table starts at that size.
An owner advertises no more than that cut size (`Decoder::scratch_len`
reports it), or a peer's size update past it is refused.
Entries are stored oldest first as two two-octet lengths, the name and
the value; RFC 7541 counts 32 octets of overhead per entry and the store
spends four, so a table at its maximum size always fits `CAP`. Eviction
moves the remaining entries down, at most `CAP` octets per added entry; a
lookup walks the entries, of which there are at most `CAP / 32`.

`decode` takes one whole header block, a scratch buffer and `Limits`,
and hands each field to the caller's sink in order. Bounds and refusals:

- an integer takes at most four continuation octets (values below 2^28);
  more is refused;
- a string or representation running past the block, index 0, an index
  past both tables, a Huffman string with more than seven bits of
  padding, padding that is not EOS's leading ones, or the EOS symbol
  itself, a dynamic table size update after the block's first field, and
  one over the advertised size, are malformed;
- the scratch, at least the table's maximum size, holds a field's
  Huffman-decoded name and value while they are used; a field whose name
  and value together, Huffman-coded or not, are longer than the scratch is
  refused, so its length bounds the largest field emitted; a dynamic-table
  name is copied there before an insertion that may evict the entry it
  came from;
- `Limits` bounds the decoded list's size as
  `SETTINGS_MAX_HEADER_LIST_SIZE` counts it (each name and value plus 32)
  and its number of fields.

A malformed block leaves the table in an unknown state: its error is a
COMPRESSION_ERROR, which ends the connection
(`DecodeError::is_compression_error`). Every other refusal (a list past a
limit, a field past the scratch, or the sink's own refusal) stops the
fields emitted but decodes the block to its end, adding its entries, so
the table stays in step with the peer's encoder and only that header list
is refused. A field too large for the scratch would, as an entry, exceed
the table's maximum size, so it empties the table exactly as adding it
would. Decoding a block costs time in proportion to its length times the
table's entries.

## HPACK encoding

An `Encoder<CAP>` holds the encoding table, never larger than the peer's
`SETTINGS_HEADER_TABLE_SIZE` nor `CAP` nor 65,535. The peer's decoder
starts at `SETTINGS_HEADER_TABLE_SIZE`'s initial 4,096 (or the size given
to `starting_at`); a table limit below it, and every later change the
peer's settings force, is signalled with dynamic table size updates at
the start of the next block, the smallest size since the last block
first when the final one is larger (RFC 7541, "Maximum Table Size").
Shrinking evicts at once, so no later field refers to an entry the
peer's decoder has dropped.

Each field is encoded as an index when the static table or the dynamic
table holds it exactly; otherwise as a literal with incremental
indexing, its name indexed where a table holds the name (the static
table first), when its entry fits the table; otherwise as a literal
without indexing. A field marked sensitive is a never-indexed literal
(RFC 7541, "Never-Indexed Literals") and never enters the table, so a
credential sent on a connection that also carries other requests' fields
is not made guessable through the table. Each string is Huffman-coded
when that is no longer than the octets themselves, if the encoder was
made with Huffman coding.

`encode` takes the block's fields as groups in order, so a connection
can pass its pseudo-header fields and the request's own without copying
them together. It first checks the caller's buffer against
`block_bound`, twelve octets per field plus its name and value and eight
for size updates; a buffer short of that is refused before anything
changes, so the table never runs ahead of what the peer receives.

## Conformance

RFC 7541's examples (integers, the field representations, and the
request and response sequences with and without Huffman coding) are the
codec's oracle, byte for byte and table size for table size, beside RFC
9113's connection preface.
