# HTTP/2 in td-net's transport

td-net's own transport (`net/src/transport`) speaks HTTP/1.1 through
td-h1 and, for a client given an HTTP/2 pool, HTTP/2 over TLS through
td-h2 (`td-h2/DESIGN.md`, "Client connection"). td-fetchd's counted
HTTPS requests are its one user (`applications/updates.md`, "td-mail and
td-news", the fetch service); every other td-net client (release and ISO
downloads, S3, the mirror, `td-curl`, Git's HTTP(S) helpers, td-fetchd's
streams) offers no ALPN and speaks HTTP/1.1 alone. There is no HTTP/2 over
cleartext and no HTTP/3.

## Negotiation

A client given a pool (`Client::with_h2`) offers `h2` and then
`http/1.1` by ALPN on each https connection it makes straight to an
origin, for an exchange held to a whole deadline with no bound of its own
on each read and write. An exchange without a deadline, or with such
bounds, stays on HTTP/1.1: over HTTP/2 every wait and every shared write
is bounded by deadlines alone. Its TLS configuration is otherwise the one it
was given: the same rustls over td-tls-provider, TLS 1.2 and 1.3, the
same roots, with only `alpn_protocols` set on a copy. ALPN is part of
rustls's core, so the crypto admission (`builder/src/crypto_policy.rs`:
rustls's `custom-provider`, `std` and `tls12` features, td-tls-provider's
closure) is unchanged and no dependency is added. td-tls-provider's
suites are all AEAD over an ephemeral key exchange, which RFC 9113, "Use
of TLS Features", asks of HTTP/2 over TLS 1.2.

When the server chooses `h2`, the exchange goes over HTTP/2 on that
connection. When it chooses `http/1.1`, or nothing, the exchange goes over
HTTP/1.1 on the connection just made, exactly as for a client that offers
no ALPN. A connection through a proxy or to a Unix socket offers nothing.
The request head is first written by td-h1 whichever version carries it,
so a head td-h1 refuses is refused before anything is connected; over
HTTP/2 its field names are lower-cased, `host` becomes `:authority`, and
td-h2 refuses what HTTP/2 does not carry (connection-specific fields, a
value with whitespace at either end). A body's length, when known, is sent
as `content-length`, and a POST, PUT or PATCH without a body sends
`content-length: 0`, as over HTTP/1.1. Waiting on `expect: 100-continue`
is HTTP/1.1's alone: over HTTP/2 the field is sent as given and the body
goes at once, within the windows; td-h2 skips a 100 as any informational
head, and a response that ends before the body does ends its sending,
the stream reset once the response is dropped.

Redirects followed by `Client::send_following` are sent the same way,
each hop over HTTP/2 where its origin chooses it, under the same rules:
the methods, the credentials dropped at the first hop, the count, a
redirect from https to plain http refused and several `location` fields
refused.

## Pooling and sharing

A connection whose server chose `h2` goes into the client's pool under
its key: the origin it reaches (scheme, host and port, the transport's
`Reach`) and the client's share key, which names everything else the
connection was judged by. A request takes a pooled connection only under
an equal key, while the connection is younger than 60 s, has had no
GOAWAY, has not stalled, has stream identifiers left and, when its driver
last looked, could open one more stream within the server's
`SETTINGS_MAX_CONCURRENT_STREAMS` and its own sixteen (td-fetchd's most
workers). A request that finds no such connection makes one; requests
that find none at once each make one. A pool keeps eight connections; one
made past that carries its own exchange and closes once it carries
nothing. A pooled connection closes once it has carried nothing for 4 s,
once it carries nothing after a GOAWAY, a stall or past 60 s, and once its
pool is dropped and it carries nothing. Closing sends GOAWAY and TLS's
close.

A connection stalls when nothing has been read from the server for 3 s
while a request on it waits on the server alone (its stream open, its
response not ended, and nothing of it received and unread, which could
hold the server back by flow control) or while the driver is inside a
write: the clock starts at the later of what was last read and the
earliest such wait or write, a request's wait starting when its head is
sent and again whenever its reader gives a window back. A request still
waiting when it went (its deadline, perhaps shorter than 3 s, passed)
leaves its wait behind, counted as before, until the server is next
heard from, so requests with short deadlines stall a silent connection
too. A stalled
connection takes no new request again, while the requests on it go on
within their deadlines, so a server gone silent without closing, or no
longer reading, holds at most the requests already on it, and the next
makes a new connection. Both the driver, waking when the connection
would stall, and a request looking for a connection apply the rule; the
latter matters while the driver is held in its write. A slow server costs
a new connection, not a failure. A request itself is held to its
deadline alone: a response whose head came without its end, and whose
body then stops, lasts to the deadline, as over HTTP/1.1.

td-fetchd's share key (`h2_share` in `net/src/fetchd.rs`) is the
request's `public` line, the loopback policy its addresses were judged
by, and its own roots (a `tls-ca` bundle, byte for byte) or the public
ones. So public requests share a connection only with public requests to
the same origin, and account requests only with account requests naming
the same roots. A connection's addresses are judged once, by the
address-policy resolver, when it is made: a public request on a shared
connection relies on that connection's judgment, made for a public
request to the same origin under the same share key at most 60 s
before, rather than read this machine's networks again. That holds
because TLS binds the connection to the origin it authenticated, its
peer address is fixed for its life, and nothing is looked up again, so a
name rebound after the judgment never reaches another address over it.

## Threads, deadlines and memory

Each HTTP/2 connection has two threads. A reader waits on the socket with
no timeout of its own and hands the driver what it reads, at most 16 KiB
a time and four pieces ahead, through a bounded channel. The driver owns
the TLS session and td-h2's `Client` and does everything else: it opens
the streams requests ask for, in the order they came, sends their bodies
within both windows, feeds the client what the reader read, and writes
what the client owes, each buffer whole and in order as td-h2's output
contract requires. A request runs in its caller's thread: it posts its
head and body to the connection's board, wakes the driver through the
same channel, and waits on the board for its response. The board is
never locked across a read or a write of the socket. However the driver
ends, a panic included, it shuts the socket, which ends the reader, and
marks the connection over, so every request on it hears why and the pool
hands it out no more.

A request holds its caller's place (a td-fetchd worker) and its own
whole-exchange deadline exactly as over HTTP/1.1: the connect and the TLS
handshake are armed per raw read and write from it, and afterwards the
request waits for its turn, its body's room, its head and each piece of
its body never past it. A request past its deadline stops waiting, and the
driver resets its stream, so a stream an origin never answers holds no
other request and the connection goes on. Each raw write on the shared
connection is armed with what is left of the latest deadline among the
requests it carries, and never less than 1 s from the write's start, so
the reset owed for a request past its deadline still goes; a write past
that ends the connection and every request on it.

What one connection holds: td-h2's client, about 90 KiB (both HPACK
tables, a 64 KiB header block, a 16 KiB field scratch, its control
outbox and sixteen stream records); TLS's own buffers; about 96 KiB read
ahead (four 16 KiB pieces queued, one held by the reader as it waits to
queue it, and the reader's own 16 KiB buffer); 32 KiB of received
plaintext; the driver's output buffer, which holds one pass over the
board (what it writes as it takes input in, acknowledgements and
updates, stays small): request
heads, opened while the pass's output is below 256 KiB, so at most that
and one head more (at most 64 lines of 8 KiB with a browser allowance
for one of them to carry a Cookie value of up to 48 KiB and for an
address of up to 64 KiB), the rest waiting for the
pass straight after, and 64 KiB of
each request's body with its frames, 1 MiB for sixteen: about 2 MiB
at most, let go after its pass when it grew past 128 KiB; and per
request at most 64 KiB of
its body handed over ahead of the windows and at most one stream window,
256 KiB, of its response received and not yet read, since the driver
gives a window back only as the request reads. The connection's window is
sixteen stream windows, so responses held unread cannot stall another.
An ordinary response head holds at most 64 KiB and 128 fields,
including :status.

A browser connection for requests with redirects disabled has its
own pool key. The driver borrows its HPACK buffers from a byte budget
per connection. Browser connections allow 256 KiB each for the
encoded block and field scratch, about 524 KiB of protocol state
altogether. The decoded list allows 256 regular fields plus :status
and 256 KiB total. Each name, value and 32 bytes of overhead count,
including :status and every Location. HTTP/1 allows 256 field lines
and 256 KiB from the status line through the blank line.

The first browser Location value can use up to 64 KiB within the
head. Further Locations keep the 16 KiB field limit including the
name on HTTP/2 and must fit the fetch protocol's ordinary line with
its framing on HTTP/1. The fetch service checks its own line limits
before relaying fields. Dynamic tables, frame limits and the
server's own request limits are unchanged.
Interim heads and trailers use the same bounded connection scratch
and are discarded without copying fields into a delivered head.

A browser Location refused for its length reports its decoded byte
count and the limit that applied. The refusal names neither address.
A block refused before decoding has no such count.

## The retry rule

A request is sent again once, on a new connection, when the server says
it did not process it: td-h2's `Ended::unprocessed`, a GOAWAY naming an
earlier last stream or REFUSED_STREAM before the response's head, or a
connection that ended, or would take no stream, before the request's head
was sent. It is sent again only when its body can be: none, one held whole
(`Payload::Bytes`, as td-fetchd's are), or one read from the caller of
which nothing has been taken. Nothing else is sent again: not a request
the server may have processed (a reset with another code, a GOAWAY naming
its stream or a later one, a connection that ended after its head went),
and not a second time.
