# td-tls and td-x509

td's own TLS: `td-x509` judges certificates and `td-tls` runs the protocol.
Both do arithmetic only through `td-primitives`, whose design states what
that code promises about time and memory. This document is normative for
both crates.

Until the cutover ("Adoption") no td program uses them. Every connection
runs on Rustls with `td-tls-provider`, and `td-crypto/TLS.md` and
`td-tls-provider/DESIGN.md` describe what ships.

## What it is for

The features are those td's programs use, and no more:

| Consumer | Role and peer | Versions its peers need | ALPN |
| --- | --- | --- | --- |
| td-net, and td-web and td-agent through it | client of arbitrary web servers, source mirrors, proxies and private bundles | 1.3, 1.2 | `h2`, `http/1.1`, or none |
| td-mta submission | client of the operator's smarthost, implicit TLS or STARTTLS | 1.3, 1.2 | none |
| td-mta port 25 | server to any sending host, by STARTTLS | 1.3, 1.2 | none |
| td-mta gateway | server that requires a client certificate from a private CA | 1.3 | none |
| td-mta JMAP | server to browsers and mail programs | 1.3, 1.2 | `http/1.1` |
| td-https, for td-forge and td-web's site | server to browsers | 1.3, 1.2 | `http/1.1` |
| td-acme, in td-mta and td-https | client of the certificate authority | 1.3 | `http/1.1` |

What td-mta asks beyond a handshake:

- STARTTLS. A session starts on a socket that has carried plaintext. The
  protocol state holds no socket and reads no byte it is not lent, so what
  was read before the reply to STARTTLS stays the caller's, who refuses any.
  A handshake that fails closes the connection and is never retried in the
  clear.
- A choice of certificate by the name the client asks for. The server hands
  its caller that name and the caller answers with an identity, a default or
  a refusal: port 25 always answers, JMAP only for its own names, the gateway
  for its own names or none.
- Certificates that change while it runs. An identity is lent for one
  handshake and copied nowhere, so a renewed one serves the next connection
  and those open are not touched.
- Peers that speak only TLS 1.2, on every row above but the gateway and the
  authority. A connection says which version and suite it has, for the
  `Received` line and the logs.
- A clock that moves, and work that can be metered: each step takes one
  record, and the time is an argument to it.

### Versions

TLS 1.3 and TLS 1.2, nothing older. TLS 1.2 stays because of two consumers:

- td-net fetches from servers that speak nothing newer, `cdn.kernel.org`,
  a source pin's host, among them.
- An SMTP sender whose STARTTLS fails may deliver in the clear. Refusing TLS
  1.2 at td-mta would make such mail less private.

td-acme and td-https could do without it. The gateway does: both its ends
are td's, so a client certificate is asked for only in TLS 1.3, where it is
encrypted and bound to the whole transcript.

A client says the oldest version it takes, and offers TLS 1.3 whatever that
is. What the peer chose is asked of the connection.

TLS 1.2 is an ECDHE key exchange with an AEAD suite and the extended master
secret (RFC 7627), or no connection. Renegotiation is refused, and
`renegotiation_info` is sent and checked empty (RFC 5746); a server that
does not answer with both extensions is refused. A client refuses TLS 1.2
from a server whose random carries RFC 8446 4.1.3's downgrade mark, or that
has already asked for another TLS 1.3 hello, and td's server sets that mark.

### Algorithms

| Kind | Taken |
| --- | --- |
| TLS 1.3 suites | AES-256-GCM-SHA384, AES-128-GCM-SHA256, ChaCha20-Poly1305-SHA256 |
| TLS 1.2 suites | ECDHE-ECDSA and ECDHE-RSA with each of the same three |
| Groups | X25519, P-256, P-384 |
| Handshake signatures | ECDSA P-256/SHA-256, P-384/SHA-384, P-521/SHA-512; Ed25519; RSA-PSS with SHA-256, 384, 512; in TLS 1.2 also a curve with another of those hashes, and RSA PKCS#1 with them |
| Certificate signatures | ECDSA on the three curves with any of the three hashes, Ed25519, RSA-PSS, RSA PKCS#1; RSA keys as `td-primitives` takes them, 2048 bits and up |

The client sends an X25519 share and answers a HelloRetryRequest for the
other two. The server takes the first suite of these that the client lists,
since a client knows which its machine is quick at, and the first group above
that the client sent a share of. It asks for a share, once, only from a
client that sent none it can use, and only once it knows that all else can
be settled. The second hello must have that one share and no other, and
repeat the first in everything but early data, which must be gone, tickets,
padding and an encrypted hello; the server keeps a digest for that. A server
signs with a P-256 key.

### Extensions

Sent or read: server name (never for an address), supported versions,
groups, signature algorithms, key share, cookie, ALPN, and in TLS 1.2 the
extended master secret, point formats and renegotiation information. A
client refuses an extension it did not offer, and one in a message it is not
for. A server ignores one it does
not know. A repeated extension is refused, known or not, and a message has
at most 64. The same holds for the groups of a client's key shares.

What a hello has that td knows is read whole, though this version or this
server has no use for it: a client's cookie, its tickets and how they may be
used, TLS 1.3's shares in a TLS 1.2 hello, and point formats in a TLS 1.3 one.

`certificate_authorities`, which may say whose certificates a peer takes, is
not one td knows. So its value is not read and a malformed one is passed over,
as RFC 8446 4.1.2 and 4.3.2 ask for what a side does not recognise. A hello's
`legacy_version` is not looked at beside `supported_versions`, unless it is
SSL 3.0's or older, which is refused (D.5).

### Left out

- Session resumption, tickets, pre-shared keys and early data. A client
  reads NewSessionTicket and drops it; a server sends none. Each TLS 1.2
  connection then costs td-net a round trip more than a resumed one, and
  each connection one path validation. In return no connection inherits
  another's authentication, no ticket key exists, and nothing can be
  replayed. Consumers keep connections open instead.
- Compression, exporters, encrypted client hello, QUIC, raw public keys,
  record size limits, post-handshake authentication, finite-field groups,
  CBC and static-RSA suites.
- Revocation: CRLs, OCSP and stapling. No consumer checks it with Rustls.
- Client certificates in TLS 1.2, and a client that has one in any version.
  td-crypto admits a mandatory one in TLS 1.2, for td-mta's gateway listener.
  `serve` refuses that listener, and a gateway is the operator's own, so it
  can speak TLS 1.3. No other program asks a client for a certificate, and
  none has one to give. TLS 1.2 would send it in the clear, and would need
  one more signed message and its own proof of the client.
- Hybrid post-quantum key exchange. `td-primitives` has ML-KEM-768, and
  X25519MLKEM768 would be one more group: an addition after the cutover, not
  part of it.

## Crates

`td-x509` holds the DER reader, certificates, names and path validation.
`td-tls` depends on it and on `td-primitives`. Neither has another
dependency, `unsafe`, a socket, a file, a clock or a thread.

`td-primitives` uses `std`, so these crates cannot yet declare `no_std`.
Their sources name only `core`, which a test in each holds, and they declare
it when `td-primitives` can.

Neither crate allocates. `td-primitives` does, within bounds no peer moves:
an AES key's schedule, under 2 KiB; a server's signature, some 70 bytes; and
to check an RSA signature, several numbers as long as the key's modulus,
which is 1 KiB at most. A caller lends every buffer: the record, which is
opened in place, the output, and the handshake storage in which a peer's
messages are joined and this side's made. A length the peer states is
compared with what is left before a byte is copied, so it can fill a buffer
but not size one.

## Certificates

### DER

One reader takes single-octet tags and minimal definite lengths below 64
KiB. It refuses trailing bytes, padded integers, BOOLEANs other than `00` and
`ff`, set unused bits, non-minimal OID arcs, an encoded default, and any
time but RFC 5280's two forms in whole seconds. It never recurses on input.

### A certificate

Version 3 only, at most 32 KiB and 64 extensions, none repeated. The two
signature algorithm fields must be equal, a serial number has 20 octets at
most and is not negative, a CA has a name, and only a CA has name constraints.
Basic constraints, key usage, extended key usage, subject alternative name and
name constraints are read; any other critical extension refuses the
certificate, and policies are among those: none is evaluated.

### A path

A peer presents its leaf first and the others in any order. Those after the
eighth are ignored, and one of the others that does not parse is left out of
the search, since servers send certificates no path needs. A leaf that does
not parse is refused.

A path runs from the leaf by equal, byte-for-byte issuer and subject names
to an anchor. On it:

- every certificate is inside its validity at the caller's `now`;
- the leaf's key is one td takes, whole and of a size it accepts;
- the leaf is not a CA, and its key usage, if stated, allows signatures;
- every CA says it is one, and its key usage, if stated, allows signing
  certificates;
- extended key usage, if stated by the leaf or by a CA above it, names the
  end being authenticated; `anyExtendedKeyUsage` does not count;
- each CA's path length holds, every CA below it counted, self-issued or not;
- each CA's name constraints, the anchor's included, hold for every
  certificate below;
- signatures verify from the anchor down, so no key is used before
  something above it has vouched for it.

The rule on a leaf's key usage is RFC 8446 4.4.2.2's, and TLS 1.2 here signs
its key exchange as well, so nothing else a leaf's key could be for is of use.
Many validators let one by.

An anchor is a name, a key and optional limits: name constraints, a path
length and extended key usage, as its own certificate states them. That
certificate's dates and signature mean nothing: being in the caller's list is
what trusts it. It is read in one of two ways:

- `Anchor::from_certificate` holds it to what a CA on a path is held to, and
  to be for servers or clients. The table of public roots is made so.
- `Anchor::from_named` takes what a person or their configuration names as an
  authority, since that says all the rest would: of any version, without the
  CA bit or the key usage of one, with extensions unknown here though critical,
  with no name. A server that signed its own certificate is so its own
  authority, unless that calls itself a CA, which no server may be. The limits
  hold, `anyExtendedKeyUsage` being none, and one that cannot be read refuses
  it.

Neither takes one whose key td takes no signature from: it is `Unsupported`.
A program lends a list of anchors, or, for named ones it keeps, their
certificates end to end, `Anchors::Certificates`, since nothing can keep an
anchor beside the bytes it borrows. Those are read again at each step of a
search, so the bounds below hold that work too. A program asks `check` when
it loads them: a search ends at none that is refused, and does not say so.

The peer chooses what the search costs, so it is bounded: 128 issuers tried,
24 signatures checked and 100,000 comparisons of a name with a constraint in
one validation. Past any, the path is refused. A search that fails reports
the most telling reason it met, never "untrusted" for a path that failed
otherwise.

### Name constraints

DNS and address subtrees are held in full, and an address's mask is ones and
then zeros. A wildcard name is permitted only if everything it stands for is,
and excluded if anything it stands for is. A constraint on any other kind of
name refuses every certificate below that holds a name of that kind: for
directory names, every certificate. Only alternative names are looked at for
the other kinds, so an e-mail address in a subject is held to no constraint.
No authority is ever taken to vouch for one: td-x509 reads nothing out of a
subject, and a program that asks whose certificate it is must not either.

### Names

A server is asked for by DNS name or address. A DNS name is matched only to
`dNSName` entries, without case, and an address only to `iPAddress` entries,
octet for octet. The common name is never read. A wildcard is a whole first
label over at least two others and stands for exactly one label. One
trailing dot on the name asked for is dropped.

### Roots

The public roots are a table in this repository, `td-x509/src/roots.rs`:
subject, key, constraints, path length and date of distrust for each. The
program
`td-x509-roots` makes it from the Mozilla bundle `TRUST.md` already pins as
CA roots, and it records that bundle's digest; `td-x509-test` makes it again
from the pinned file. One pin then gives the roots td ships as a file and
those compiled into its programs, and one update moves both.
`public_roots` gives them as anchors, to a client that asks for them. A
bundle root that limits its own names or uses stops the program: the table
has no words for it.

The bundle is PEM and cannot say three things Mozilla's programs add: a name
constraint on a root, a date after which a root's new certificates are not
trusted, and that a root is not for servers at all. They live in a short
list, `td-x509-limbo/src/roots.txt`, reviewed by hand at every update. It
cannot be derived from the pinned bytes, so an update reads CCADB's report of
Mozilla's roots for it. The list names the bundle it was read for, and the
report by day and digest. The program refuses another bundle, and a test
beside the pin is red until the table and the list both name the new one
(`UPDATING.md`).

A root with a date is an anchor for a leaf issued by the end of that day, and
for none once 398 days more have gone, the longest life a public server's
certificate has been allowed since 2020-09. The first rule rests on the
leaf's own word, which is
its issuer's; the second does not, so a false date gains 398 days at most.
Any anchor can have a date, `Anchor::distrusted_after`. A path it ends for
its date is `Untrusted`. A constraint on a root's DNS names says nothing of
addresses, so the list excludes those too where Mozilla states only names.

The table lasts as long as the image it is in. No program asks how old it is,
nor when a root's own certificate ends, as for any anchor: a root Mozilla
drops goes with the next image.

## Protocol

### Shape

The state machine does no I/O. The caller reads one whole record (`frame`
says how long it is), lends it with an output buffer, and writes what comes
back. `ClientHandshake::receive` takes the handshake by value and returns
either the handshake, still going, or an established connection. An error
returns neither, so a failed handshake cannot be continued. With the error
comes the alert to send, already sealed under the keys in force. A server's
flight that fails before it is whole takes its ServerHello with it, so that
alert goes in the clear. A header that `frame` refuses is one more record to
lend: `receive` refuses it for the same reason, and has the alert.

`ServerHandshake` has the same form. It takes a `Service` with each record:
how to choose an identity, the application protocols, and whom a client must
be certified by, if by anyone. An identity is a chain and its key, lent for
the one call that uses it.

Two kinds of state are types, not flags:

- Only `Connection` can seal or open application data, and only the function
  that checks the peer's Finished makes one.
- That function needs an `Authenticated`, which only the functions that
  verify a CertificateVerify, or a TLS 1.2 ServerKeyExchange, make. They in
  turn need td-x509's `VerifiedLeaf`, which only path validation makes.

A missing or reordered Certificate, CertificateVerify or Finished is
therefore a program that does not compile, not a check that could be
forgotten. A server that asks its client for nothing gets its
`Authenticated` from a function that says so and is called in one place.
Within a handshake each state names the one or two messages it takes; any
other is an unexpected message and ends it.

### The server

- The caller chooses the identity by what the client's hello asks for: a DNS
  name, an address, or nobody. It may answer with none, which ends the
  handshake with `unrecognized_name`. RFC 6066 3 has no client send an
  address, or a name with a trailing dot. The caller is told of either as it
  was sent, and decides; only a name is acknowledged. Any other text is
  refused.
- A client that offers application protocols, but none the server takes, is
  refused. One that offers none is served without.
- A client asked for a certificate must have one, valid for a client and
  under the caller's anchors. Whose it is stays the caller's question, who
  has the certificates presented. There is no asking without requiring. A
  service that asks takes TLS 1.3 only.
- The caller says the oldest version it takes, and TLS 1.2 is for a client
  that offers nothing newer. Such a client must have the extended master
  secret, name its groups and signatures, and take P-256 signatures with
  SHA-256 and P-256 among its groups, which in TLS 1.2 are the curves of keys
  too; it is served by the ECDHE-ECDSA suites alone. One that sent no
  `renegotiation_info` is served without, as there is nothing to renegotiate.
- TLS 1.2's fallback signal (RFC 7507) is not looked at. RFC 9325 3.1.3 has
  no client need it, as none may fall back to what is older than TLS 1.2. One
  that has TLS 1.3 and says hello without it sees the mark in the random, and
  must refuse it (RFC 8446 4.1.3).
- The server speaks once, and in TLS 1.2 also its own Finished after the
  client's. It sends no application data before the client's
  Finished: until then nothing shows who the client is, or that it is there.
- A client may offer a ticket from the server that was there before. It is
  ignored, and the handshake is a full one, but its extension must be the last
  (RFC 8446 4.2.11), with `psk_key_exchange_modes` beside it (4.2.9).
- Early data ends the connection, where RFC 8446 4.2.10 has a server skip it.
  To skip it is to let records that do not open pass for a while, where every
  such record is final now. A client sends it only with a ticket that allows
  it, and no server of td's has ever given one. The exception is a name that
  moved here from another server: its clients may hold that server's tickets,
  for seven days at most (4.6.1). So before td-https serves a name, look
  whether its last server took early data, and if so have that turned off
  there seven days before the move.

### Records

- A plaintext record holds at most 2^14 bytes and a ciphertext 256 more,
  whatever its kind: TLS 1.2 seals its handshake and its alerts without hiding
  what they are. `frame` cannot tell those from clear ones, so a clear record
  over 2^14 is refused once it is whole.
- Once a side has read keys, only protected records are taken, apart from
  the single-byte ChangeCipherSpec that middlebox compatibility allows before
  the peer's Finished. A server also hears an alert in the clear until the
  client's first protected record: a client that refuses the ServerHello has
  no keys to say so with. It only ends the handshake, as closing the socket
  would.
- A client's own ChangeCipherSpec goes before the first record it protects,
  an alert too: a middlebox may let neither by without it.
- Empty handshake records are refused. A handshake message split
  over records may have nothing between its parts, and one that changes keys
  must end its record.
- In TLS 1.2 the peer's ChangeCipherSpec is what puts its key to use. It is
  taken once: when this side has the key too, before
  the Finished. Earlier, it would let another choose the keys
  (CVE-2014-0224); once this side waits for it, nothing but an alert is read
  in the clear. One before the ServerHello is let by until that is seen to be
  TLS 1.2's, and then ends the handshake.
- A TLS 1.2 record sealed with AES-GCM carries this side's sequence number as
  its part of the nonce. What the peer carries is taken as it is, since the
  number that orders its records is sealed with them.
- A message after which this side speaks, or the handshake is done, ends its
  record too.
- A client sends back a HelloRetryRequest's cookie of up to 1,024 bytes. A
  longer one, which RFC 8446 4.2.2 allows, ends the handshake with
  `internal_error`: it would have to go into the output a caller lends.
- At most 32 records in a row may carry no application data: empty ones,
  tickets, KeyUpdates and warnings. No RFC sets a number, so this ends
  connections RFC 8446 allows; without one a peer could hold a connection,
  and spend this side's time, and never say a thing.
- A sequence number never wraps. A key seals at most 2^23 records, below the
  2^24.5 of full size that RFC 8446 5.5 allows AES-GCM. At that count
  TLS 1.3 updates its key and TLS 1.2 closes.
- A record that does not open ends the connection. All such failures are one
  error and one alert.

### A peer's alerts

What a peer's alert does is decided in one place, `connection::alert`, by the
version, the level and the description (RFC 5246 7.2, RFC 8446 6). TLS 1.2
goes by the level, and TLS 1.3 by the description alone. "Ends" is the error
`Alert` with the description, and nothing is sent back.

| Level and description | Version not known | TLS 1.3 | TLS 1.2 |
| --- | --- | --- | --- |
| warning `close_notify` | closed | closed | closed |
| fatal `close_notify` | ends | closed | ends |
| warning `user_canceled` | passed over | passed over | passed over |
| fatal `user_canceled` | ends | passed over | ends |
| any other warning | held | ends | passed over |
| any other fatal one | ends | ends | ends |

- The version is known to a client from the ServerHello or HelloRetryRequest
  on, or from the start if it takes only TLS 1.3, and to a server from the
  ClientHello on. An alert that is held is judged then: passed over in
  TLS 1.2, where some servers send one before their hello for a name they do
  not know (RFC 6066 3), and in TLS 1.3 the end.
- "Closed" before the handshake is done is the error `Closed`.
- A level that is neither is `illegal_parameter`, an empty alert
  `unexpected_message` and one of any length but two `decode_error`, in every
  version. TLS 1.2 would let two alerts share a record; nobody sends that.
- An alert passed over or held counts among the records in a row that carry no
  data, of which 32 are allowed.

### What a wrong message is called

The first of these that holds, for a field as for a whole message:

| What is wrong | Error | Alert |
| --- | --- | --- |
| It is not to come now, or not in this record | `Unexpected` | `unexpected_message` |
| It is longer than a limit of td's | `Limit` | `internal_error` |
| It cannot be read: a length that does not fit, bytes left over, or nothing where the RFC has something at least | `Decode` | `decode_error` |
| It comes twice in a list that may have it once | `Illegal` | `illegal_parameter` |
| An extension td knows, in a TLS 1.3 message that RFC 8446 4.2's table does not have it in | `Illegal` | `illegal_parameter` |
| Any other that was not offered, in its right message or not known | `Extension` | `unsupported_extension` |
| An extension TLS 1.3 requires, not there | `Missing` | `missing_extension` |
| In TLS 1.2, no `extended_master_secret` | `Unbound` | `handshake_failure` |
| In a TLS 1.2 ServerHello, no `renegotiation_info`; in either hello, an earlier handshake's | `Renegotiation` | `handshake_failure` |
| In a TLS 1.2 ClientHello, no `supported_groups` or no `signature_algorithms` | `Negotiation` | `handshake_failure` |
| A choice that was not offered, a share that is no key of its group, or any value the RFC forbids | `Illegal` | `illegal_parameter` |
| An offer with nothing in it that td takes | `Version`, `Negotiation`, `Host` or `Protocol` | `protocol_version`, `handshake_failure`, `unrecognized_name` or `no_application_protocol` |

One message can be wrong in several ways, and which is met first is no part of
the contract. A Finished, a ServerHelloDone or a ClientKeyExchange over its
limit has no form so long, so it is `Decode`. In a client's hello an extension
td does not know is ignored, as in a server's CertificateRequest.

### After the handshake

KeyUpdate is taken and, if asked for, answered before the next application
data, however many times it was asked. TLS 1.2 has none. There a server may
ask for another handshake once, in a record that holds a HelloRequest and
nothing else: the client answers `no_renegotiation` at once, `Received::Answer`,
as the server may wait for that and then go on, and is silent if it has closed
its side. A second one, and any other handshake message after the handshake,
ends the connection; so does a client's hello. A HelloRequest
during the handshake ends that, where RFC 5246 7.4.1.1 has the client ignore
it: a server asks so for a handshake that is already under way. Its
warnings are let by. A key that has sealed all it may there seals only the
`close_notify`: `is_worn` and `send` say so, for the caller to connect again.
`close_notify` ends the reading side. In TLS 1.2 it ends this side's data too:
`send` refuses, and `close` is the answer (RFC 5246 7.2.1).
A caller that reaches the end of its stream without one has a truncated
connection and is told so by asking.

### Secrets

Every secret and key type wipes itself when dropped, and none is `Debug`,
`Clone` or printable. Traffic secrets are replaced as the schedule moves on.
Copies the compiler leaves behind when it moves a value are not wiped; that
limit is `td-primitives`' too.

Comparisons of a MAC or a Finished go through `td_primitives::ct::eq`. The
length of a record's padding shows in the time taken to strip it, as RFC
8446 5.4 discusses; its content is authenticated first.

### Inputs

- Randomness is a value, `Entropy`, that a handshake takes whole at its start:
  read from the kernel, or fixed bytes in a test. A failure to read it is a
  handshake that does not start. A P-256 or P-384 scalar out of range, one
  in 2^32 at worst, fails the handshake rather than being drawn again.
- A client asked for another group makes that share from randomness of its
  own. The first secret has served X25519 already, and one secret on two
  curves would let what one exchange gives away, by a fault or its timing,
  tell of the other. Asked only for a cookie, it sends the same share again,
  as RFC 8446 4.1.2 has it.
- Time is the caller's argument. Only certificates use it.

### Limits a caller sets

Handshake storage bounds a peer's largest message; one that does not fit is
refused at its header. Messages other than Certificate have limits of their
own, all below 17 KiB, but for a CertificateRequest, which may have 64 KiB
where the storage has them. A server presents at most eight certificates and 64
KiB, `MAX_CHAIN`. `room_for` a chain is that and 2 KiB for all that goes with
it: what a server's storage and its output need. A client's needs
`room_to_read`, by the oldest version it starts with. In TLS 1.2 a server may
ask for a certificate behind its own, which the client still keeps; so 16 KiB
are added for the names of authorities, a longer request fits behind a shorter
chain, and a chain with less behind it may take the rest. In TLS 1.3 it asks
before,
and storage of 16 KiB is enough for a short chain too. A server that
lends less than its identity's chain needs fails that handshake with
`internal_error`. A peer may have limits of its own: Rustls takes no
certificates of more than 64 KiB with their framing.

### What a session takes

| For | How much | Until |
| --- | --- | --- |
| a handshake's storage, on a client from TLS 1.2 on | `room_to_read` the longest chain it takes: 82 KiB for 64 | the handshake is done |
| the same, on a client of TLS 1.3 alone | the same function: 66 KiB for 64, and 16 at least | the same |
| the same, on a server that asks for nothing | `MAX_HELLO`, 16 KiB, or `room_for` its own chain if that is more | the same |
| the same, on a server that asks for a certificate | `room_for` the longer of the two chains, and `MAX_HELLO` at least | the same |
| a record, lent for one call | `MAX_RECORD` | the call returns |
| output, lent for one call | `MAX_FLIGHT` on a client, `room_for` its chain on a server; then the data and `Connection::ROOM` | the call returns |
| a handshake's state | under 2 KiB | the handshake is done |
| a connection | under 384 bytes, and an AES key's schedule for each direction | it is dropped |
| stack, for one call | under 96 KiB, with the tests' own frames | the call returns |

Storage is a session's own; the program has it back with the peer's
certificates in it, `Peer::into_storage`, and an error drops it. What is lent
for one call can serve every session of a thread. The stack is measured on
x86-64 as td-tls's tests build it, over every kind of signature and a path of
eight certificates. td-mta holds its transport to a thread of 240 KiB.

## Proof

Each rule above has a test that fails when the check is removed; a commit
that adds one says which were seen to fail.

- **Published answers.** RFC 8448's traces for the key schedule, transcript,
  records and message parsing. They use SHA-256 only, so the SHA-384 schedule
  rests on handshakes with Rustls. Their server key is 1024-bit
  RSA, which td refuses, so its authentication is not replayed. Signature
  and cipher vectors stay with `td-primitives`. TLS 1.2's key derivation is
  held to NIST's answers, the first of each hash with a 1024-bit key block.
  The pseudorandom function, "key expansion" and the order of the keys:
  `tls.rsp` of CAVP's component testing, `800-135testvectors/tls.zip` at
  csrc.nist.gov (SHA-256
  `5944b3affa6bfccd1fc4b2876ab273526910447aa754effae0db9fe7c8412793`). The
  extended master secret, and the key block made from it: ACVP-Server's
  `TLS-v1.2-KDF-RFC7627` `internalProjection.json` (SHA-256
  `1e07e391505f5ffd8ae3a2f533f56ba516e5a73ee39f8fcc51b7b408fe88a016`), tcId
  61 and 81. Neither has a Finished, so its answers are derived, not
  published: made by a program that shares no code with td-tls and gives
  CAVP's answers too. A TLS 1.2 record's
  nonce and header are held to the RFCs' layout by tests that build it.
- **x509-limbo.** C2SP's 9,810 certificate paths, BetterTLS's among them, as
  a source pin (`TRUST.md`, "Pinned upstream data"). The `td-x509-test`
  recipe runs `td-x509-limbo` over them: td judges each as the corpus asks,
  or `td-x509-limbo/src/exceptions.txt` names it, td's verdict and the reason.
  An exception that stops being one fails the test too. `refusals.txt` beside
  it has the error of every case refused as asked, so that one refused for
  another reason than before fails: by name, but for BetterTLS's 8,671 name
  constraints, which are counted by error.
- **Signatures.** A whole handshake, with td as the client and as the server,
  for every kind of key and signature a peer may prove itself with, and one
  refused for each misuse: PKCS#1 v1.5, a curve with another's hash, a salt
  of another length, a scheme that is not the signature's. The tests make
  them with arithmetic of their own.
- **Rejected input.** Certificates and flights minted by the tests with one
  thing wrong each, after BoGo's cases, but td's own.
- **Damaged input.** Every parser is run over its valid inputs cut at every
  length and with every byte changed in several ways, and then over inputs
  damaged at random in several places at once: millions of messages, and
  thousands of chains, whole flights and streams of records, sealed as they
  should be. It must return, and what it accepts must satisfy its
  invariants. The seeds and counts are fixed, so a run is the same every
  time and takes seconds. This finds what small changes to valid input
  reach; no fuzzer led by coverage has run.
- **Against Rustls.** While Rustls is in the tree, `td-tls-provider`'s tests
  mount these sources and hold the two to the same answers: handshakes both
  ways in every suite and group, and paths and names against
  `rustls-webpki`. Where td is stricter on purpose the test names the case.
- **Against OpenSSL.** The `td-tls-test` recipe runs `td-tls-peers`: Debian's
  `openssl` (`TRUST.md`, "Debian test peers") as the server of td's client
  and the client of td's server, a connection for each row. Every version,
  suite and group; every kind of key OpenSSL can show, a client's in TLS 1.3
  among them, and every scheme it may sign a handshake with; ALPN; a retry;
  another server's ticket, and early data with it;
  chains up to 64 KB; small and padded records; key updates; both ways a
  connection ends; and each refusal, by its reason here and the alert at the
  other end. `s_server` cannot send a cookie over a Unix socket, all a build
  has, nor be made to sign wrongly in TLS 1.3.
- **BoringSSL's test suite.** The `td-tls-suite` recipe compiles the suite's
  runner, a Go program that is a TLS client or server of its own and breaks the
  rules one at a time, and runs it over the check's loopback with
  `td-tls-peers` as the shim it asks for connections. Both sides and versions
  are judged, by the alert and by td's own error. The tests that do not run
  are named: `td-tls-peers/suite.json` switches off those that cannot pass,
  each with its reason, grouped by what td has not or decided otherwise, and
  `src/features.rs` says which feature a test's flags ask for that td has not.
  The counts of tests that pass, that lack their feature and that are switched
  off are held, so none stops running unseen and no new one is switched off by
  a pattern that happens to fit it. Where td ends a connection as the suite
  asks, but by another alert that is as right, the test runs all the same and
  must fail by td's alert: `src/suite.rs` names it. Resumption, tickets among it, a
  certificate of td's client and an RSA or Ed25519 key of its server are the
  large parts that td does not have, so the suite says nothing on them.
- **Chains of public sites.** `td-tls-provider/tests/site_chains.rs` has two
  tests that no gate runs. `collect` makes one plain handshake with each
  server it is given a name of, by Rustls and trusting nothing, and writes down
  the chain. `judge` has td-x509 and `rustls-webpki` judge each, with the same
  roots, by the name and at the time it was asked for, and then altered in
  eight ways: another name or time, a part missing or damaged, another order.
  It connects to nobody. The chains are not in the repository. Of 398 names on
  2026-12-25, chosen for the variety of who issues and who runs them, 388
  showed a chain, from issuers of 47 names in 22 countries, and name 62 of the
  112 roots. Both take all 388, and agree on each altered one. 359 spoke TLS
  1.3. Of the 29 that spoke TLS 1.2, seven have no extended master secret, so
  td would refuse those, 1.8% of the 388: three certificate authorities' own
  sites, three universities' and a research council's. One more server ended
  the handshake with handshake_failure, and nine did not answer. This says
  nothing of servers that are not public websites, mail's among them.
- **Against others.** Before the cutover, the two runs of "Before the cutover
  lands". They are not part of a build, which is offline.

## Adoption

The crates land in parts, each complete and tested, with no consumer moved.
One landing then moves every consumer and deletes Rustls, `rustls-webpki`,
`rustls-pki-types`, `webpki-roots`, their closure, `td-tls-provider`, their
pins and vendoring, and the documents about them. The two stacks are never in
use together.

`td-crypto` keeps its facade, so its consumers keep their code: the sessions,
identities and trust stores over td-tls, in `td-crypto/src/over_td_tls`, take
the place of those over Rustls. td-net's transport moves onto td-tls itself.

It comes before td-mta moves its mail to td-db, so that the new server
starts on td-tls. What a consumer can see of it: td-net requires the extended
master secret of a TLS 1.2 server, td-net no longer resumes sessions, the
public roots come from the pinned bundle in place of `webpki-roots`, and a
server follows the client's order of suites, not its own.

### The policy

`builder/src/crypto_policy.rs` admits `td-crypto` and its fellows, and the
`td-builder` that checks a landing is main's. So it knows both sides of the
cutover before the cutover comes. `td-crypto/Cargo.toml` says which side a
tree is on, and the whole tree is judged by that:

- **On Rustls**, every manifest and lock has its reviewed digest, and the
  active graph is the reviewed one.
- **On td-tls**, `td-crypto`'s manifest differs from the reviewed one in
  comments and in its dependencies alone, which are exactly `td-primitives`,
  `td-tls` and `td-x509`, by path. The lock of each admitted crate names its
  reviewed local crates, those two in place of `td-tls-provider`, and no
  other package, table or `source`; the active graph is the same set. All
  other manifests, and the locks of the std-only siblings, keep their
  digests. Cargo gets an empty vendor directory. `td-tls-provider` must be
  gone. Another roster crate may then depend on these, as nothing external
  comes with them.

A consumer's lock is held by names, not by a digest, since a consumer may
gain a local crate before the cutover: then the policy's one list of local
crates changes, and serves both sides. The cutover deletes the side of
Rustls.

### Behind td-crypto's facade

td-mta and td-transport name nothing of Rustls, so mail moves with
`td-crypto` alone. What they rely on, and where it comes from:

| Need | From |
| --- | --- |
| no socket, one record at a time | td-tls's shape |
| partial reads and writes, output drained before more input | the session's own buffers: td-tls takes and gives whole records |
| 1 to 16 identities, 512 exact names, a name required (HTTPS) or not (SMTP) | the routing the facade has, inside `Service::identity` |
| a changed name after a retry refused | td-tls |
| an address asked for, or a name with a trailing dot, refused | `Asked`, the name as it was sent, which `Service::identity` refuses |
| an identity of eight certificates and 64 KiB, and as much from a peer | `MAX_CHAIN`, with `room_for` or `room_to_read` it lent |
| a live change of certificate | a session keeps its `ServerConfig` and makes a `Service` of it for each record |
| STARTTLS | a new handshake on the same stream; what was buffered before it is the caller's to refuse |
| a clean close told from a cut | `Connection::is_peer_closed`, which `transport_eof` asks |
| public roots, or private ones in their place | a list of `public_roots` made once, or `Anchors::Certificates` |
| the clock, and one that fails | the facade reads it for each call, and `Trust::now` takes it |
| version and peer, for a Received header | `Connection::version`, `Peer::certificates` |
| no failed session used again | handshakes are taken by value; a `Connection` refuses |

That facade is written: `td-crypto/src/over_td_tls`, with the names and
signatures of the one in use. No program has it. It mounts the sources of
both crates by path, under `cfg(test)`, since a dependency would change the
manifest and lock that `crypto_policy.rs` pins. What belongs to no backend is
shared by the two: the PEM and PKCS#8 readers, the certificates admitted, the
clock, the errors, and `tls_types.rs`. One set of tests runs over both for
identities and for trust. The new one's sessions also go over pipes of seven
bytes with each other, with the old facade, with Rustls and with a scripted
peer. The cutover switches the names `td-crypto` exports, and deletes the old
files and every test that needs Rustls.

The scripted peer (`td-crypto/src/tests/scripted_peer.rs`) stands in Rustls's place
afterwards. It speaks both versions in both roles with every suite, presents a
client's certificate, and sends what td-tls does not: a retry, a ticket
nobody asked for, a request for new keys. It is written from the RFCs apart
from td-tls and shares no code with it, is held to Rustls while there is one,
and signs with arithmetic that is not td-primitives' where a test says so
(`independent_signers.rs`). td-mta's process tests have it at their other end.
Its limits: td wrote both readings of the RFCs, and its key exchange, AEAD and
hashes are td-primitives'. What nobody here wrote is in OpenSSL's rows of
`td-tls-test` and in BoringSSL's suite, which do not go through the facade.

Neither facade sends an alert but `close_notify` and the refusal of a
HelloRequest: a session that fails is dropped with what td-tls sealed for
it, and the peer sees a closed socket. So
the alerts of "Shape" reach a peer only from a program on td-tls itself, and
why a peer of td-mta's was refused is in td's own log alone.

`td-crypto/TLS.md` is the contract of both. Where they still differ, td-tls's
way is meant:

- A peer's KeyUpdate is answered with the next data sent, not by itself, so a
  side that only reads never answers.
- A TLS 1.2 session whose key is worn out by a write closes with that write's
  record: `write_closed`, and the next write fails.
- A server takes the suite its client put first, and the share it sent.
- A signature scheme that does not fit the certificate's key is `Protocol`,
  not `Verification(Other)`.
- A server that asks for certificates speaks TLS 1.3 alone. Rustls does it
  over TLS 1.2 too, with the client's certificate in the clear.
- From a peer, a certificate may have 32 KiB, not 16, and those after the
  eighth are not read, where Rustls's facade refuses the chain as `Capacity`.
  From a server all may have what the client's storage holds, 82 KiB, not 64.
- A private anchor whose Ed25519 key is on no point is refused, where Rustls's
  facade takes it and it verifies nothing.
- A signing key has no retirement. It never changes once made and td-primitives
  keeps no state of it, so a signature that fails, or unwinds, ends only its
  own session.

What it asks of td-mta was measured in a rehearsal, not by a check that runs:
a copy of the tree with `td-crypto` switched to that facade, and the same tree
unchanged beside it. The facade was an earlier one, whose client had no room
for a request behind a server's chain. Both were built for release, for x86-64
with glibc, not musl as shipped. Peaks are of a whole probe process, from
td-mta's allocation probe (requested bytes) and its RSS probe (KiB):

| Probe | Rustls, bytes | td-tls, bytes | Rustls, KiB | td-tls, KiB |
| --- | --- | --- | --- | --- |
| `--tls-clients` | 888,012 | 1,002,796 | 4,808 | 4,164 |
| `--tls-handshake` | 922,999 | 925,186 | 5,064 | 4,012 |
| `--tls-large-chain` | 1,163,242 | 1,195,161 | 5,176 | 4,304 |
| `--tls-generations` | 2,537,509 | 2,559,265 | 6,632 | 5,796 |
| `--tls-generation-routing` | 4,022,445 | 4,021,750 | 7,780 | 7,080 |
| `--tls-generation-trust` | 3,629,503 | 5,371,409 | 7,892 | 8,616 |
| `remote12` | 959,312 | 954,197 | 5,020 | 4,188 |
| `remote13` | 1,036,592 | 954,193 | 5,160 | 4,276 |

- A client's session takes 84 KiB when made, where one on Rustls takes 3 and
  grows. The rehearsal's took 68, without that room.
- A generation with private roots takes 2.0 MiB, not 1.2, under td-mta's bound
  of 8.
- The TLS policy test passes on its stack of 240 KiB. How much less would do
  was not measured.
- The Rustls peer of `remote13` had to be told to expect no ticket: td-tls's
  client offers no resumption, so Rustls sends none.
- `--tls-fragments`, `--tls-certificate-list` and `remote13large` gave no
  number. They wait for what Rustls does: to gather 64 KiB of a first message
  before refusing it, and to send a large ticket. td-tls refuses that message
  at its first record.

### Conditions

TLS 1.3 and 1.2, both roles, and the root table are there, and:

- **Findings answered.** Every finding of a review of these crates is fixed,
  with a test that fails without the fix, or its refusal is a decision stated
  in this document.
- **Other peers.** Whole handshakes, td as the client and as the server, with
  OpenSSL, which `td-tls-test` holds, and with Go's TLS as BoringSSL's suite
  changed it, which `td-tls-suite` holds: every version, suite, group and kind
  of signature. Each peer brings its own cryptography. The Rustls of td's tests
  does not: it runs on `td-primitives`, through `td-tls-provider`, so a fault
  there could be on both sides and cancel out.
- **A public conformance suite.** BoringSSL's, against both roles, with a
  reason beside every case skipped, which `td-tls-suite` holds.
- **Outside answers.** x509-limbo and BetterTLS for paths and names, which
  `td-x509-test` holds, and Wycheproof for signatures, key exchange and AEAD.
- **Real chains.** A corpus of chains that servers present, judged by td-x509
  and by `rustls-webpki`, every difference explained: there is none ("Chains
  of public sites"). td refuses encodings that others bear, a default written
  out or one malformed alternative name beside the right one, and as none of
  these servers has one, it stays so strict.
- **Fuzzing led by coverage** of every parser and of both state machines, for
  a stated time without a finding.
- **The limits of TLS 1.2** as "Versions" has them, each with a test:
  ECDHE and AEAD only, the extended master secret required, no
  renegotiation, and the downgrade mark set by the server and refused by the
  client.
- **A review of its own** for the server, for TLS 1.2, and for what the time
  of a server's private-key operations shows, beside one of both crates
  whole.
- **td-mta's own probes** of allocation, RSS and stack, run again in the
  cutover's landing, on the target it ships for and within its limits. The
  rehearsal above does not stand for them.
- **The runs below**, made with the cutover's own code.

### Before the cutover lands

Two runs, on the branch of the cutover and from a developer's machine. No
gate repeats them, and what they write down is not in the repository.

- **Public servers.** td-net's client on td-tls fetches the start page of each
  site whose chain was judged ("Chains of public sites"), and one small path of
  each host that td-net downloads from: once with both versions offered, and
  once with TLS 1.2 alone, by a build changed for that, as td's client always
  offers both. A second try is made only where no connection came about. Rustls
  then makes each fetch that failed once more, which says whether it is the
  site. The client says nothing of td, bodies are read to a bound and dropped,
  and what is kept is the status, version, suite, group, sizes and error. Every
  site that td-tls fails and Rustls does not has its cause written down, and
  none is a fault of td-tls or td-x509. A server without the extended master
  secret is refused on purpose.
- **td-https over loopback.** For at most three hours in all, `td-https` on
  td-tls answers OpenSSL's client in both versions and a `td-curl` on Rustls,
  with connections that finish, fall silent and are cut short; it takes one
  request on each. No refusal is without its cause, and the process's memory
  and descriptors do not grow with the number of connections.

They look for what differs between servers and between implementations. A
failure that takes days to show, or a server that nobody thought to ask, is
found only in use: then the fix is a landing, or the revert of one.
