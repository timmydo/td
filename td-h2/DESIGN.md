# HTTP/2 frames, HPACK and the client connection

td-h2 is td's HTTP/2 protocol layer: the frame codec of RFC 9113, the
header compression of RFC 7541, and a client connection over them. It is
`no_std` over `core` alone, with no dependencies, no I/O, no clock and no
allocation: every buffer and table is storage its caller owns, sized by
the caller, and every input it reads comes from a network peer and is
treated as hostile. It forbids `unsafe`. Sockets, TLS, threads and
deadlines belong to the program that drives a connection.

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

## Client connection

`client::Client<STREAMS, BLOCK>` is one client connection's protocol
state without I/O: the driver hands `receive` the bytes it read and
writes out what `poll_output` and `open`/`send_data` hand it. Everything
is inline: both HPACK tables at 4,096 octets, a received header block of
at most `BLOCK` octets, a field scratch of `MAX_FIELD` (16 KiB), a 2 KiB
control outbox and `STREAMS` stream records. It holds no body octet: DATA
goes straight from the driver's input to its `Handler`.

`Client` is the inline form of `Connection`. With
`Connection::with_buffers` the caller lends a nonempty header block
and at least 4,096 octets of field scratch until the connection drops.
Their lengths take the place of `BLOCK` and `MAX_FIELD` throughout.
The caller can charge these buffers to a connection without putting
large arrays on a thread's stack. Neither buffer grows during use.
Both forms keep identical HPACK table bounds and frame rules.

**Start.** A new connection's output is the preface, a SETTINGS frame
(`SETTINGS_ENABLE_PUSH` 0, `SETTINGS_HEADER_TABLE_SIZE` 4,096, the
configured stream window as `SETTINGS_INITIAL_WINDOW_SIZE` and the
configured `SETTINGS_MAX_HEADER_LIST_SIZE`, cut to `BLOCK`) and a
WINDOW_UPDATE raising the connection's window. The header list size is
advice to the server: what bounds a received block is `BLOCK`, past which
the connection ends with ENHANCE_YOUR_CALM. Both windows are at least
65,535, so a server that has not yet seen them sends within them too. The
stream window is at most 2^31-1 over `STREAMS`, and the connection's is
raised to at least `STREAMS` stream windows (at most 2^31-1), so whenever
`STREAMS` × 65,535 fits 2^31-1 every stream's window fits the
connection's and responses held unreleased cannot stall the others. The
server's first frame must be a SETTINGS frame; every SETTINGS frame is
acknowledged and every PING answered.

**The server's settings.** `SETTINGS_ENABLE_PUSH` other than 0 and
`SETTINGS_MAX_FRAME_SIZE` outside 16,384 to 16,777,215 are PROTOCOL_ERROR;
`SETTINGS_INITIAL_WINDOW_SIZE` past 2^31-1, or a change that takes an open
stream's window past it, is FLOW_CONTROL_ERROR, and a change applies to
every open stream's window. `SETTINGS_MAX_CONCURRENT_STREAMS` bounds
streams with `STREAMS`; `SETTINGS_HEADER_TABLE_SIZE` bounds the encoder's
table, signalled at the next request's head; a request head over
`SETTINGS_MAX_HEADER_LIST_SIZE` is not sent.

**Requests.** Streams are odd, from 1; past 2^31-1 the connection is
exhausted and a new one is needed. A request's names are lower-case
tokens and its values carry no NUL, CR or LF and no whitespace at either
end; connection-specific fields and `host` (carried as `:authority`) are
refused but for `te: trailers`, and the pseudo-header fields carry no
whitespace. `authorization`, `proxy-authorization` and `cookie` are sent
never indexed. The head is written as one HEADERS frame and as many
CONTINUATION frames as the server's frame size needs into the caller's
buffer of `open_bound` octets. DATA is sent within the stream's window,
the connection's window, the server's frame size and the caller's
buffer; `send_data` says how much of the body it took and whether its
frame ended the stream, so an empty end that did not fit is told apart
from one that went. A HEAD request's response carries no body, whatever
its `content-length` says.

**Output order.** `open` and `send_data` first write everything
`poll_output` would, then their own frames, and the driver writes each
buffer it is handed, whole, before taking the next. So the rest of a
control frame a short buffer cut finishes before anything else, a
stream's HEADERS precede anything about the stream, and heads reach the
wire in the order streams were opened. Within what `poll_output` writes
the order is fixed, not the order of making: the outbox's control frames
first (a SETTINGS or PING acknowledgement, a reset for a malformed
response), then the RST_STREAM frames `cancel` owes, even for a stream
cancelled before those control frames were queued, then window grants,
then an owed GOAWAY. Control frames wait in the 2 KiB outbox; `receive`
stops while less than 64 octets are free there, so a server that floods
SETTINGS or PING waits on this side's writing instead of growing it. The
owed resets have `STREAMS` places, which every `open` empties before a
stream can take a place (`poll_output` writes those its buffer holds), so
one is always free. No grant is written after a failure, and
`closed` drops whatever was waiting, since nothing can be written.

**Receiving.** A frame is at most 16,384 octets, the size this side
never raises. A header block is at most `BLOCK` octets in at most 32
frames and is not interrupted by another frame; past those it is
ENHANCE_YOUR_CALM, otherwise PROTOCOL_ERROR. Every block is decoded, a
reset or finished stream's too, so the HPACK table stays in step. The
server opens no stream: PUSH_PROMISE, and HEADERS, DATA, RST_STREAM or
WINDOW_UPDATE naming an even stream or one not yet opened, are
PROTOCOL_ERROR, and a stream error on such a stream resets nothing. A
HEADERS frame refused before its block is read (a stream depending on
itself) ends the connection, since its block cannot be decoded. Frames
that cost nothing to send and carry nothing (empty DATA, PRIORITY,
unknown types) are bounded only by the driver's deadlines on the
requests they hold up.

**Response heads.** `:status` comes first, once, three digits not
starting with 0; no other pseudo-header field, and none in trailers.
Names are lower-case tokens and values as for requests; `connection`,
`keep-alive`, `proxy-connection`, `transfer-encoding`, `upgrade` and `te`
are refused; `content-length` values must agree and DATA must match them,
except for 204, 304 and a response to HEAD, which carry no DATA but an
empty frame. An informational head (1xx) is skipped and must not end the
stream; 101 is refused. Trailers must end the stream and are decoded and
dropped; DATA before the final head is refused. A malformed response resets its stream with PROTOCOL_ERROR; a
head over the configured list size or field count, a field over
`MAX_FIELD`, or the handler's refusal resets it with CANCEL. Either way
the handler hears `Ended::Refused` and the connection goes on.
When a Location in a final response exceeds the field scratch and
causes the refusal, `Handler::oversized_location` first receives
its decoded byte count. This uses the length checked by HPACK,
without storing the value or changing table processing.

**Flow control.** DATA past the connection's window is a connection
FLOW_CONTROL_ERROR, past a stream's a stream FLOW_CONTROL_ERROR; padding
counts. Body octets count against their stream until the driver
`release`s them; a stream's window is granted back once half of it is
due, so what a driver holds of one response is at most its stream window,
and the connection's once half a stream window is due, so a response the
driver drained goes on however many others it holds, whenever `STREAMS`
× 65,535 fits 2^31-1 ("Start"). Padding, and octets
of a stream reset or gone, are given back by the connection itself.

**Ends.** RST_STREAM ends its stream (`Ended::Reset`, saying whether the
final head had come); GOAWAY ends every stream above its last stream as
`Ended::Unprocessed` and opens no more. `Unprocessed`, and REFUSED_STREAM
before a final head, mean the server did not process the request, which
may be sent again on another connection. A connection error ends every
stream (`Ended::Connection`) and owes GOAWAY with its code; `closed` ends
every stream still open when the transport ends, failed or not, owing
nothing. `cancel` resets one stream; `shutdown` sends GOAWAY and lets
open streams finish.

## Conformance

RFC 7541's examples (integers, the field representations, and the
request and response sequences with and without Huffman coding) are the
codec's oracle, byte for byte and table size for table size, beside RFC
9113's connection preface; the connection's oracle is RFC 9113's
request and response examples ("Examples"), the informational head and
trailers among them.
