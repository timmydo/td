# HTTP/1.1 client codec

td-h1 is td's HTTP/1.1 wire layer for clients (RFC 9112): it writes
request heads, parses response heads and decides how each body is framed,
and decodes the chunked transfer coding. It is `no_std` over `core` alone,
with no dependencies, no I/O, no clock and no allocation: every buffer is
the caller's, and every response octet comes from a network peer and is
treated as hostile. It forbids `unsafe`. Connections, TLS, proxies,
redirects, content codings and deadlines belong to the program that
drives it.

Whitespace is SP and HTAB alone (RFC 9110, "Whitespace"), and a field
value, sent or received, holds no control octet but HTAB (RFC 9110,
"Field Values").

## Request heads

`request::write` writes `METHOD target HTTP/1.1`, `host`, the caller's
fields in order, `content-length` for a body of known length, or
`content-length: 0` for a POST, PUT or PATCH without one, and
`connection: close` when asked, into a caller buffer of `request::bound`
octets. Before writing anything it refuses a method that is not a token;
a target that is not in one of RFC 9112's request-target forms (origin
form, absolute `http` or `https` form, authority form with its port for
CONNECT, `*` for OPTIONS) or that holds `#`; a host that is not `uri-host[:port]` (a
name of unreserved, sub-delims and percent octets, or a bracketed IP
literal, so never userinfo); a field name that is not a token; a field
value holding a control octet; and the fields the head writes itself or
that would reframe the message (`host`, `content-length`,
`transfer-encoding`, `connection`): nothing a caller passes can add a
line or change the framing.

A body of a length not known in advance is sent chunked: the head says
`transfer-encoding: chunked` (`Body::Chunked`), each piece of 1 to
`request::MAX_CHUNK` (1 MiB) octets goes after the size line
`request::chunk_size` writes and before `CHUNK_END`, and `LAST_CHUNK`
ends the body with no trailers. An empty piece is refused, since it
would end the body.

## Response heads

The line-oriented td-http client and the whole-head parser share
`response::parse_status_line` and `response::framing`. The latter takes
the parsed version and final status, request kind and validated length
and chunked fields. Each client enforces its own field and reuse policy.

`response::parse` takes the bytes received so far and the kind of
request it answers (`Asked`: HEAD, CONNECT or another). A head is
complete at its first blank line; lines end in LF with or without CR.
Each call scans from the start of its input, so a caller calls it again
only once more octets have arrived. A head longer than
`Limits::max_head`, or with more than `Limits::max_fields` field lines,
is refused; a shorter unfinished one asks for more. Refused as
malformed:

- a status line other than `HTTP/1.1` or `HTTP/1.0` (so HTTP/1.x for x
  above 1 too), a space, a status from 100 to 599, and an optional
  reason without control octets, and status 101 on ordinary requests.
- obsolete line folding, a field line without a colon, a name that is not
  a token (so no whitespace before the colon), and a value holding a
  control octet other than HTAB; values are trimmed of surrounding SP and
  HTAB;
- `content-length` values that are not digits, overflow 64 bits or
  disagree, across a list or repeated lines;
- a transfer coding other than `chunked`, `chunked` applied twice or not
  last, an empty `transfer-encoding`, and any `transfer-encoding` in an
  HTTP/1.0 response (RFC 9112, "Transfer-Encoding"): td decodes no other
  transfer coding, and reading such a body to the connection's end could
  be read differently by an intermediary.

An informational head (1xx) is returned for the caller to skip, its
fields not emitted and its framing fields ignored. A final head's fields
go to the caller's sink in order, names as sent; the sink may refuse, and
fields emitted before any refusal or error are void. Its body is framed
as RFC 9112, "Message Body Length", says: a tunnel with no body for a 2xx
to CONNECT, whatever it declares; none for a response to HEAD, 204 or
304; chunked when `transfer-encoding` says so, overriding any
`content-length`; otherwise `content-length`; otherwise until the server
closes. The connection is reusable only for HTTP/1.1 without
`connection: close`, a delimited body that is not a tunnel, and not both
`transfer-encoding` and `content-length`.

## Secure WebSocket upgrade

The origin-form upgrade GET from `request::websocket` has a fixed
set of fields and fits `request::websocket_bound`. The separate
`request::websocket_bearer` entry adds only one bearer credential of
nonempty graphic ASCII for an application-selected service. Allow
another 24 bytes plus the credential length.
The HTTPS origin uses the same canonical authority as Host with the
default port omitted. The caller supplies a parsed URL and the base64 key
for 16 fresh random bytes. Only `response::websocket` takes HTTP/1.1
101, as the first head, with CRLF line endings. It applies the usual
head and field limits, requires Upgrade and Connection and matches one
Sec-WebSocket-Accept against the caller's expected value. It refuses
connection close, body framing fields, extensions and subprotocols.
The returned byte count leaves any first frames to the caller.

## Chunked bodies

`chunked::Decoder` decodes as bytes arrive, into the caller's buffer,
stopping at the body's end so the octets after it stay the caller's. A
chunk size is at most sixteen hex digits; a chunk-size line, extensions
included, is at most `Limits::max_line` octets. Extensions are held to
RFC 9112's grammar ("Chunk Extensions": whitespace only before and after
`;` and around `=`, a token name, an optional token or quoted-string
value) and skipped; a quoted string holds no control octet but HTAB.
Each trailer line must be a field line (a token, a colon, a value
without a control octet but HTAB), so a last chunk missing its blank
line cannot take the next response's head as trailers; trailers are at
most `Limits::max_trailers` octets in all and dropped. A size line
without digits, data longer than its size and a CR not followed by LF
are refused, and so is a lone LF ending any line of the framing: RFC
9112 takes one only in start and field lines, and the chunked framing's
lines end in CRLF. Chunk-size parsing is strict: whitespace after a size
is taken only before a `;` (RFC 9112's BWS), so a size padded with
spaces and no extension (`5 `) is refused.
