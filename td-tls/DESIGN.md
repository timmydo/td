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
| td-mta submission | client of the operator's smarthost | 1.3, 1.2 | none |
| td-mta and other mail listeners | server to any sending host or mail reader | 1.3, 1.2 | none |
| td-mta gateway | server that requires a client certificate from a private CA | 1.3 | none |
| td-https | server to browsers | 1.3, 1.2 | `http/1.1` |
| td-acme | client of the certificate authority | 1.3 | `http/1.1` |

### Versions

TLS 1.3 and TLS 1.2, nothing older. TLS 1.2 stays because of two consumers:

- td-net fetches from servers that speak nothing newer, `cdn.kernel.org`,
  a source pin's host, among them.
- An SMTP sender whose STARTTLS fails may deliver in the clear. Refusing TLS
  1.2 at td-mta would make such mail less private.

td-acme and td-https could do without it. The gateway does: both its ends
are td's, so a client certificate is asked for only in TLS 1.3, where it is
encrypted and bound to the whole transcript.

TLS 1.2 is an ECDHE key exchange with an AEAD suite and the extended master
secret (RFC 7627), or no connection. Renegotiation is refused, and
`renegotiation_info` is sent and checked empty (RFC 5746). A client that
offered TLS 1.3 refuses TLS 1.2 from a server whose random carries RFC 8446
4.1.3's downgrade mark, and td's server sets that mark.

### Algorithms

| Kind | Taken |
| --- | --- |
| TLS 1.3 suites | AES-256-GCM-SHA384, AES-128-GCM-SHA256, ChaCha20-Poly1305-SHA256 |
| TLS 1.2 suites | ECDHE-ECDSA and ECDHE-RSA with each of the same three |
| Groups | X25519, P-256, P-384 |
| Handshake signatures | ECDSA P-256/SHA-256, P-384/SHA-384, P-521/SHA-512; Ed25519; RSA-PSS with SHA-256, 384, 512; in TLS 1.2 also RSA PKCS#1 with those hashes |
| Certificate signatures | ECDSA on the three curves with any of the three hashes, Ed25519, RSA-PSS, RSA PKCS#1; RSA keys as `td-primitives` takes them, 2048 bits and up |

The client sends an X25519 share and answers a HelloRetryRequest for the
other two. A server signs with a P-256 key.

### Extensions

Sent or read: server name (never for an address), supported versions,
groups, signature algorithms, key share, cookie, ALPN, and in TLS 1.2 the
extended master secret, point formats and renegotiation information. A
client refuses an extension it did not offer. A server ignores one it does
not know. A repeated extension is refused, known or not, and a message has
at most 64.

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

Neither crate allocates. A caller lends every buffer: the record, which is
opened in place, the output, and the handshake storage a peer's certificates
are joined in. A length the peer states is compared with what is left before
a byte is copied, so it can fill a buffer but not size one.

## Certificates

### DER

One reader takes single-octet tags and minimal definite lengths below 64
KiB. It refuses trailing bytes, padded integers, BOOLEANs other than `00` and
`ff`, set unused bits, non-minimal OID arcs, an encoded default, and any
time but RFC 5280's two forms in whole seconds. It never recurses on input.

### A certificate

Version 3 only, at most 32 KiB and 64 extensions, none repeated. The two
signature algorithm fields must be equal, and a CA has a name. Basic
constraints, key usage, extended key usage, subject alternative name and
name constraints are read;
any other critical extension refuses the certificate, and policies are
among those: none is evaluated.

### A path

A peer presents at most eight certificates, its leaf first and the others in
any order. One of the others that does not parse is left out of the search,
since servers send certificates no path needs. A leaf that does not parse is
refused.

A path runs from the leaf by equal, byte-for-byte issuer and subject names
to an anchor. On it:

- every certificate is inside its validity at the caller's `now`;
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

An anchor is a name, a key and optional limits: name constraints, a path
length and extended key usage, as its own certificate states them. One whose
usage names neither servers nor clients is refused. That certificate's dates
and signature mean nothing: being in the caller's list is what trusts it.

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
directory names, every certificate.

### Names

A server is asked for by DNS name or address. A DNS name is matched only to
`dNSName` entries, without case, and an address only to `iPAddress` entries,
octet for octet. The common name is never read. A wildcard is a whole first
label over at least two others and stands for exactly one label. One
trailing dot on the name asked for is dropped.

### Roots

The public roots are a table in this repository: subject, key, constraints
and path length for each. It is made from the Mozilla bundle `TRUST.md`
already pins as CA roots, and records that bundle's digest; a test re-derives
the table from the pinned file. One pin then gives the roots td ships as a
file and those compiled into its programs, and one update moves both.

The bundle is PEM and cannot say two things Mozilla's programs add: a name
constraint on a root, and a date after which a root's new certificates are
not trusted. Both live in a short list beside the table, reviewed by hand at
every update. A root with such a date is left out of the table, as a leaf's
issue date is its issuer's own claim. The list cannot be derived from the
pinned bytes, so an update reads Mozilla's own list for it.

## Protocol

### Shape

The state machine does no I/O. The caller reads one whole record (`frame`
says how long it is), lends it with an output buffer, and writes what comes
back. `ClientHandshake::receive` takes the handshake by value and returns
either the handshake, still going, or an established connection. An error
returns neither, so a failed handshake cannot be continued. With the error
comes the alert to send, already sealed under the keys in force.

Two kinds of state are types, not flags:

- Only `Connection` can seal or open application data, and only the function
  that checks the peer's Finished makes one.
- That function needs an `Authenticated`, which only the function that
  verifies CertificateVerify makes. It in turn needs td-x509's
  `VerifiedLeaf`, which only path validation makes.

A missing or reordered Certificate, CertificateVerify or Finished is
therefore a program that does not compile, not a check that could be
forgotten. Within a handshake each state names the one or two messages it
takes; any other is an unexpected message and ends it.

### Records

- A plaintext record holds at most 2^14 bytes and a ciphertext 256 more.
- Once a side has read keys, only protected records are taken, apart from
  the single-byte ChangeCipherSpec that middlebox compatibility allows before
  the peer's Finished.
- Empty handshake and alert records are refused. A handshake message split
  over records may have nothing between its parts, and one that changes keys
  must end its record.
- At most 32 records in a row may carry no application data.
- A sequence number never wraps. A key seals at most 2^23 records, below the
  2^24.5 of full size that RFC 8446 5.5 allows AES-GCM. At that count
  TLS 1.3 updates its key and TLS 1.2 closes.
- A record that does not open ends the connection. All such failures are one
  error and one alert.

### After the handshake

KeyUpdate is taken and, if asked for, answered before the next application
data, however many times it was asked. `close_notify` ends the reading side.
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
- Time is the caller's argument. Only certificates use it.

### Limits a caller sets

Handshake storage bounds a peer's largest message. 64 KiB is what consumers
lend; a message that does not fit is refused at its header. Messages other
than Certificate have limits of their own, all below 17 KiB.

## Proof

Each rule above has a test that fails when the check is removed; a commit
that adds one says which were seen to fail.

- **Published answers.** RFC 8448's traces for the key schedule, transcript,
  records and message parsing. They use SHA-256 only, so the SHA-384 schedule
  rests on handshakes with Rustls. Their server key is 1024-bit
  RSA, which td refuses, so its authentication is not replayed. Signature
  and cipher vectors stay with `td-primitives`.
- **Rejected input.** Certificates and flights minted by the tests with one
  thing wrong each, after x509-limbo's and BoGo's cases, but td's own.
- **Damaged input.** Every parser is run over its valid inputs cut at every
  length and with every byte changed in several ways. It must return, and
  what it accepts must satisfy its invariants. This needs only `std`.
- **Against Rustls.** While Rustls is in the tree, `td-tls-provider`'s tests
  mount these sources and hold the two to the same answers: handshakes both
  ways in every suite and group, and paths and names against
  `rustls-webpki`. Where td is stricter on purpose the test names the case.
- **Against others.** Before the cutover, a host-only run against public
  servers and against the browsers and mail programs td serves. It is not
  part of a build, which is offline.

An outside corpus would be a new pin in a new class and is not assumed.

## Adoption

The crates land in parts, each complete and tested, with no consumer moved.
One landing then moves every consumer and deletes Rustls, `rustls-webpki`,
`rustls-pki-types`, `webpki-roots`, their closure, `td-tls-provider`, their
pins and vendoring, and the documents about them. td never has two TLS
stacks in use.

`td-crypto` keeps its facade, so its consumers keep their code: its sessions
wrap these instead of Rustls's. td-net's transport moves onto td-tls itself.

`builder/src/crypto_policy.rs` admits `td-crypto` and its fellows by the
digest of their manifests and locks. The `td-builder` that checks a landing
may be main's, which would refuse the cutover's manifests. So a landing
before it teaches the policy to admit exactly those two sets of digests, the
present and the next, and the cutover removes the old set.

The cutover also needs: TLS 1.3 and 1.2, both roles, the root table, and an
independent review of both crates whole, not only of each part.

## Open decisions

1. **TLS 1.2 with the extended master secret required everywhere.** td-crypto
   requires it now; td-net does not. Recommended: keep 1.2 and require it, so
   there is one key derivation.
2. **No resumption in td-net**, which has it now. Recommended: accept the
   cost stated under "Left out".
3. **Roots from the pinned Mozilla bundle, with a hand-kept list** of
   constraints and dates, in place of `webpki-roots`. Recommended: yes; the
   list is short, and the alternative is another pin of the same data.
4. **Outside test corpora** (x509-limbo, Wycheproof's certificate-level
   cases, BoGo) as test-only pins. Recommended: pin x509-limbo before the
   cutover, since td's own cases share its author's blind spots.
