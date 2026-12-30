# TLS configuration and session contract

## Status and ownership

This is the contract of the public TLS facade: ClientConfig, ServerConfig,
the shared ClockHandle, ServerIdentity, TrustStore and socket-free client and
server sessions. td-tls speaks the protocol beneath it, and td-tls/DESIGN.md
has the choices of versions, suites, groups, signatures and records;
configurations apply their
fixed policies and immutable name routing. DESIGN.md records
acceptance and output contracts. td-mta's listeners and outgoing
connections and td-https use them. What is not qualified is under "Open
qualification".

All public types are td-owned and expose only std or td-crypto types.
Backend configuration, certificate, verifier, error and connection objects
remain private. There is no runtime backend selector. td-crypto performs no
socket, filesystem, DNS, logging or mail-policy operation. td-mta owns those
operations, trusted input loading, resource leases, deadlines and
configuration publication. The shared facade neither grants gateway
authorization nor selects mail routes.

The facade has immutable, shareable `ServerConfig` and `ClientConfig`
handles and one exclusively owned `TlsSession` per connection.
Configurations retain parsed material; sessions retain their configuration
until dropped. Handles are Send; configurations are Sync and sessions permit
only exclusive mutation. Creating/dropping sessions and backend work may
allocate within the separately qualified TLS allowance. These are not
allocation-free crypto operations.

## Fixed protocol and algorithm policy

TLS 1.3 and TLS 1.2, and nothing older. A server that requires a client's
certificate takes TLS 1.3 alone, where it is encrypted. Every connection
makes a full certificate-authenticated handshake: there is no resumption, no
ticket is sent, and one received is read and dropped. Renegotiation,
compression, post-handshake client authentication, early data, half-RTT
application data, key logging and secret extraction do not exist, and nothing
in the environment turns anything on. A TLS 1.3 KeyUpdate is bounded record
work, not renegotiation. TLS 1.2 requires the extended master
secret ([RFC 7627
§5.2](https://www.rfc-editor.org/rfc/rfc7627.html#section-5.2)).

The cipher suites, in the order a client offers them, are:

| Version | Suites |
| --- | --- |
| TLS 1.3 | AES_256_GCM_SHA384; AES_128_GCM_SHA256; CHACHA20_POLY1305_SHA256 |
| TLS 1.2 | ECDHE_ECDSA_WITH_AES_256_GCM_SHA384; ECDHE_ECDSA_WITH_AES_128_GCM_SHA256; ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256; ECDHE_RSA_WITH_AES_256_GCM_SHA384; ECDHE_RSA_WITH_AES_128_GCM_SHA256; ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256 |

The table omits the standard TLS_ prefix. This list admits only
forward-secret ECDHE and AEAD suites. A server takes the first of them that
the client lists. Clients offer groups in the order X25519, secp256r1,
secp384r1, with a share of X25519. A server takes the first of that order the
client sent a share of, and asks for another share only from a client that sent
none it can use. There is no post-quantum or hybrid group, so this
deliberately supplies no protection against future quantum decryption of
recorded traffic; adding one is a group in td-tls over td-primitives'
ML-KEM-768, with its own resource and interoperability qualification.

Certificate signatures may use ECDSA with P-256, P-384 or P-521 and SHA-256,
SHA-384 or SHA-512; Ed25519, with no small-order key; or RSA with
2048..8192-bit keys and SHA-256,
SHA-384 or SHA-512 using PKCS#1 v1.5 or PSS. RSA PSS here uses rsaEncryption
public keys, not restricted RSASSA-PSS SubjectPublicKeyInfo. Require MGF1
with the same hash, salt length equal to the digest length and trailer field
one. RSA PKCS#1 signature identifiers are taken with
absent or NULL parameters. No SHA-1, DSA, Ed448 or post-quantum signature
algorithm is admitted. Trust anchor self-signatures are not path signatures and need
not be reverified; anchors remain explicit trusted configuration, not
verified peer identities.

The handshake signature schemes are ecdsa_secp256r1_sha256,
ecdsa_secp384r1_sha384, ecdsa_secp521r1_sha512, ed25519,
rsa_pss_rsae_sha256, rsa_pss_rsae_sha384, rsa_pss_rsae_sha512,
rsa_pkcs1_sha256, rsa_pkcs1_sha384 and rsa_pkcs1_sha512. The last three are TLS
1.2 only. As for certificate signatures, ed25519 takes no small-order key:
a leaf a CA issued to one verifies as a chain, and its CertificateVerify or
ServerKeyExchange signature is what is refused. TLS 1.2 ECDSA scheme hash
selection does not constrain the signing curve; TLS 1.3 requires the named
curve. The TLS 1.2 client accepts a
server ECDSA key on any admitted curve, including one not among the
groups it offered: RFC 8422 section 5.1 puts that compliance on the
server, and the client tolerates its absence. Certificate-path
verification and handshake-signature verification have separate
algorithm sets.

These are accepted algorithms, not an assertion that every intersection of
key, version and suite can negotiate. Exhaustive policy inventory tests plus
representative positive and excluded-algorithm negative fixtures are
required. Existing P-256-only loopback fixtures do not prove the complete
inventory.

## Material and configuration admission

Admit material on the cold control path from borrowed byte slices, then
construct configurations from admitted handles and a shared clock.
Constructors retain no caller slice; success owns parsed material and
failure publishes no usable configuration. The caller charges input,
temporary, parsed, shared and overlapping allocations to its generation
reservation. There is no implicit file read, OS certificate store,
certificate download, trust cache or fallback to an older configuration.

A local identity consists of a leaf-first PEM certificate chain and a
separate unencrypted PKCS#8 PEM private key. Accept CERTIFICATE and PRIVATE
KEY labels only, LF or CRLF, standard padded base64 and ASCII whitespace
between blocks. Refuse mixed labels, unknown text, extra key blocks, empty
chains, malformed base64, trailing DER, encrypted keys, PKCS#1/SEC1
standalone keys and PEM headers. Apply byte ceilings before decoding: chain
64 KiB, key 16 KiB, explicit trust bundle 128 KiB. Limit a presented/local
chain to eight certificates, each certificate DER to 16 KiB and their
aggregate DER to 64 KiB. An explicit trust bundle contains at most 128
certificates. Decoding must not allocate based only on an unchecked input
length.

For the initial local signing identity accept P-256 keys in exactly the
PKCS#8 subset already defined in DESIGN.md, wrapped by PRIVATE KEY PEM.
Managed ACME uses that same representation. This local restriction does not
restrict the peer key algorithms above; a server with a P-256 identity
negotiates ECDSA TLS 1.2 suites. Adding other local key formats is a
compatibility increment, not permission for the loader to try arbitrary
backend parsers. Input keys and temporary decoded copies follow the
secret-lifecycle contract; ordinary buffer clearing supplies no universal
erasure claim.

Require key/leaf agreement, a non-CA leaf usable for server authentication,
valid dates for every supplied chain certificate at admission, supported
key/signature algorithms, and SAN coverage of every configured exact DNS
name. When KeyUsage or ExtendedKeyUsage is present it must permit the
operation; absent usage extensions follow normal X.509 verification
semantics. Validate chain ordering and each supplied issuer
relationship/signature; reject duplicate certificates. An omitted root is
permitted. This consistency check does not establish trust in the last
certificate: remote peers apply their own roots. Private deployments may use
an explicitly configured self-signed server leaf with the same key,
validity, usage and name checks. Do not substitute a generated self-signed
certificate.

Local identity admission additionally limits each certificate to 64
extensions, X.509 v3 and dates from 1970. It requires
an uncompressed P-256 leaf point and canonical owned metadata encodings;
DESIGN.md specifies the exact subset and partial-chain signature limits.
Local admission alone does not establish remote trust.

A server configuration contains at most 16 identities and 512 exact DNS-name
bindings, with at most 32 names per identity and 253 ASCII bytes per name.
Names are validated, folded ASCII DNS names without a trailing dot;
configured wildcard route keys, IP literals and duplicate/conflicting
bindings are refused. A certificate's valid wildcard SAN can cover an exact
configured name under ordinary certificate name-validation rules. Store a
checked local identity index, never an application pointer or mail
identifier, in the routing table.

Selection policy is explicit and cold-selected by the adapter. HTTPS
requires matching SNI and refuses missing/unknown SNI. A direct-SMTP
configuration has one identity and uses it for absent, matching or
unrecognized well-formed SNI; an unnecessary SNI refusal could drive
opportunistic senders to retry in plaintext. A gateway-SMTP
configuration also has one identity and permits absent SNI, but refuses
present SNI that does not match a configured name. Malformed SNI, an address
sent as a name, and a name with a trailing dot are refused in every mode. These
are generic selection modes in the facade, not imported mail-role types. The
concrete IdentitySelection modes are RequiredName for Http1,
DefaultIdentity or MatchPresentName for Smtp. Other combinations are
refused. SNI is a routing claim, not client authentication. The mail
adapter also validates HTTP authority against its listener/name policy.
Neither SNI nor a certificate authorizes JMAP.

Server client authentication is either disabled or mandatory with an
explicit private trust bundle. There is no optional mode.
CertificateRequest omits CA-subject hints to bound its length; the
complete configured anchor set still verifies every client. With
mandatory authentication, verify chain, dates and client-auth usage
before accepting Finished; no public root fallback is allowed. No AIA,
CRL or OCSP network fetch is performed; v1 does not claim online
revocation checking. Gateway revocation is applied by td-mta's current
pin/address policy and configuration-generation rules. Client
configurations use either the pinned public root set or one explicit
bundle that replaces it completely. Invalid/empty explicit trust is an
error. Initial explicit stores admit the CA-only, unconstrained-anchor
subset specified in DESIGN.md; they refuse anchor EKU, path length and
name constraints rather than silently discarding them. Public roots
retain their upstream anchor constraints. Verify server chain, dates,
usage and the supplied DNS name; send that name as SNI. V1 outbound
mail/ACME has no client identity. The facade need not expose
client-certificate signing until a real consumer requires it; test-only
mutual peers are not public API consumers.

HTTP/1.1 clients offer only `http/1.1` ALPN, and HTTPS servers select only
it; absence is accepted for HTTP/1.1 compatibility. Refuse a negotiated
unknown protocol. SMTP configurations offer/select no ALPN. The facade
receives a fixed td-owned protocol selector, never an arbitrary ALPN list.
td-mta reaches its store over a local Unix socket, without TLS. No h2 engine
or ACME TLS-ALPN-01 protocol is implied.

A td-owned shared Send + Sync clock trait returns optional UTC seconds since
Unix epoch. Its callback performs bounded, nonblocking work; configurations
retain a shared clock handle and never retain a short-lived caller borrow.
ClockHandle owns and serializes the source; a health check reads its
retirement without waiting for a callback. Missing time returns Clock and
leaves the source available for other operations; callback unwind permanently
retires the shared source and later calls return Crypto. A poisoned handle
also refuses. Callbacks must not reenter the handle. DESIGN.md defines the
consuming unwind boundary and its limits.
All time comes from this clock, with no hidden system fallback.
Missing/unrepresentable time fails Clock, including on an open connection.
td-mta owns monotonic deadlines and clock-health policy. Check local server
material at identity selection and handshake completion, when the selected
identity is known; do not let an expired unrelated SNI identity block
another valid identity within an already admitted configuration. Cold
configuration construction still requires every included identity to be
valid; a candidate with expired material is refused atomically.
Replace or explicitly remove that material before publication; do not silently
omit configured identities. An existing configuration can continue serving
its other valid identities while a candidate is refused. Single-identity
configurations can also check at session creation. Peer verification checks peer dates. Configuration
construction is not a permanent validity grant. Established policy and
publication/revocation remain with td-mta.

Every operation of a session reads the clock once, before anything else, and
ends the session if there is no time, whether or not the step needs it: a
handshake, a ticket on an open connection, a write or a close. Before results
are published, the clock's retirement is looked at again without another
callback.

## Session progress and buffers

Construct a session from one immutable configuration; client construction
also receives the checked server DNS name. No credential or application byte
may be accepted before the full handshake completes. Configurations contain no
mutable session cache.

The socket-free operations are: receive one complete TLS record, drain
pending ciphertext, read received plaintext, queue plaintext, request a
clean close, report transport EOF, inspect progress, and abort. Each
operation returns fixed td-owned progress/errors. No method retains caller
buffers after return. Progress includes input/output readiness and
read/write closure independently of the overall phase, so a caller cannot
confuse clean read EOF with a fully closed connection. Before handshake
completion, application read/write calls return Blocked with no consumption.
Failed sessions return their fixed error; closed reads report EOF and closed
writes fail. Status inspection is always available and does no protocol work.

The interface is:

```rust
TlsSession::client(Arc<ClientConfig>, &str) -> Result<TlsSession, TlsError>
TlsSession::server(Arc<ServerConfig>) -> Result<TlsSession, TlsError>
status(&self) -> TlsStatus
receive_record(&mut self, &[u8], socket_unwritten: bool) -> Result<TlsProgress, TlsError>
drain_ciphertext(&mut self, &mut [u8]) -> Result<usize, TlsError>
read_plaintext(&mut self, &mut [u8]) -> Result<TlsProgress, TlsError>
queue_plaintext(&mut self, &[u8]) -> Result<TlsProgress, TlsError>
close(&mut self) -> Result<(), TlsError>
transport_eof(&mut self) -> Result<(), TlsError>
abort(&mut self)
```

TlsProgress is Bytes(count), Blocked(reason) or Eof; Eof is read-only.
BlockedOn identifies PeerInput, DrainPlaintext or DrainCiphertext. TlsStatus
contains phase, pending plaintext/ciphertext counts, wants_input, write_ready,
read_closed, write_closed, optional HandshakeInfo and optional fixed error.
HandshakeInfo contains TlsVersion (V12/V13) and PeerEvidence:
VerifiedServerName for clients; Unauthenticated for ordinary servers; or
VerifiedClientLeaf([u8; 32]) for mandatory client authentication.
Status is cached from the last successful operation, or fixed on terminal
failure; it is not a fresh clock-health or authorization query. A shared
clock fault is observed on the next operational call. Readiness describes
facade buffers: the caller also tracks its socket-write tail, flushes it
before handshake intake and retains it before draining further ciphertext.
Application Blocked results cannot account for that external tail. The
caller must combine both states when choosing its next socket operation.

Every returned error invalidates the entire output slice and previously
obtained evidence; callers discard these and all retained socket-write tails.
A clean close before Finished is terminal Invalid. Abort sets terminal Invalid
unless an earlier failure already fixed another error. Closed describes both
halves closed with facade output drained; transport completion still requires
the caller's retained output to finish draining.

The caller assembles the five-byte record header and its declared body in a
preallocated wire buffer. `receive_record` accepts exactly one record or
consumes none. The wire reservation is 18437 bytes. td-tls takes smaller
records: 16384 bytes of plaintext, and 256 more when sealed, in either version
([RFC 5246
§6.2.1](https://www.rfc-editor.org/rfc/rfc5246.html#section-6.2.1),
[§6.2.3](https://www.rfc-editor.org/rfc/rfc5246.html#section-6.2.3), [RFC
8446 §5](https://www.rfc-editor.org/rfc/rfc8446.html#section-5)).
Extra records, a length that does not match and oversized records are
refused. Partial network reads remain caller framing state; no
intake call waits for another record.

A handshake message, whole or fragmented, is put together in the session's
handshake storage, whose size is fixed when the session is made (DESIGN.md,
"TLS over td-tls"). One that does not fit is refused at its header.

Intake returns Blocked without consumption when received plaintext must be
drained. During handshake only, drain outgoing ciphertext before accepting
another record. Established sessions continue accepting records while
application output is pending, so both peers can read while writing. An
exceeded limit is
terminal Capacity, never circular backpressure. The TLS 1.2 alert exception
below is a terminal refusal, not a wait for an already-closing peer to read.
Each intake call receives the caller's current indication of
socket-unwritten ciphertext, in addition to the facade's own pending-output
state.

Queueing plaintext accepts at most one 16384-byte chunk and reports the exact
count, or Blocked with zero consumption. Empty application/output slices on
an otherwise permitted operation consume zero without progress. A short
acceptance is legal and promises no socket transmission. Blocked identifies
whether to drain plaintext, drain ciphertext or supply peer input; it cannot
require input while refusing that input in the same state. Drain operations
write at most caller capacity and report their exact count. Unwritten bytes
remain owned by the session. A drained chunk can split a TLS record; the
caller retains any socket-unwritten suffix before draining again and reports
that outstanding suffix to intake. Never regenerate drained bytes.

The session's buffers have the sizes DESIGN.md gives ("TLS over td-tls"). An
established session holds at most one record of input and, of output, one
application record, the update of a key before it and the close after it. The
room a handshake's flight needed is given back once the flight has drained. A
caller-owned socket tail is separately charged to
the pump. At most one application record is pending per direction;
unread plaintext blocks intake until drained. Available handshake work must
advance without a new socket-read event. Prove progress with a
bounded-capacity transport, simultaneous writes in both directions, one-byte
fragmentation and short output buffers; unbounded in-memory pipes cannot
establish absence of a backpressure deadlock.

One record may carry several handshake messages, or
finish a message fragmented across records. The input/reassembly ceilings
bound that work; a call count alone supplies no elapsed-time bound on
certificate verification or entropy. Deadline expiry is enforced
between calls by the owner. DESIGN.md's blocking/abort limits remain
unchanged.

## Authentication evidence, failure and close

Progress distinguishes Handshaking, Open, Closing, Closed and Failed. A
handshake report exists only after full certificate verification and
Finished validation have succeeded. It
contains the negotiated TLS version and td-owned peer evidence:
Unauthenticated for ordinary inbound TLS, VerifiedServerName for outbound
TLS, or VerifiedClientLeaf with SHA-256 of the verified client leaf DER for
mandatory mutual TLS. It is bound to this session/configuration; it is not a
reusable authorization credential.

The mail adapter combines VerifiedClientLeaf with current gateway pin and
socket-address policy before constructing its Gateway proof. It binds
outbound VerifiedServerName to the configured endpoint and refuses
credentials before that proof. Policy-generation/slot leases stay entirely
in td-mta. No raw peer certificate, claimed SNI or debug string crosses this
API.

Fixed TLS errors have eleven categories: Capacity, Invalid, KeyMismatch,
Verification, Unbound, Renegotiation, Version, Negotiation, Protocol, Clock
and Crypto. Unbound is a peer of TLS 1.2 without the extended master secret
and Renegotiation one without secure renegotiation; Version and Negotiation
are a peer with no version, or no suite, group or signature, in common. So a
log names what the peer lacks: td-mta's `tls_failed` event and td-https's
stderr do, with the peer's address. Any other fault of the peer's is
Protocol. Verification carries a fixed
td-owned reason: Missing, Untrusted, Expired, NotYetValid, Name, Usage,
Signature or Other. These same reasons apply to local certificate admission:
expired/not-yet-valid dates, missing SAN coverage, CA-leaf/wrong-usage and
bad issuer signatures map to their corresponding reason. Malformed
encodings, unsupported algorithms, duplicate/misordered local chains and
malformed/empty configured trust bundles are Invalid. A well-formed
certificate/private-key disagreement is KeyMismatch. No error carries
backend diagnostics, paths, peer-controlled strings or secrets. The control
path may attach trusted profile/index context.

Blocked is progress, not an error. Every returned session error retires the
connection: discard pending plaintext/ciphertext, invalidate handshake evidence
and refuse later operations except status/abort/drop. Constructor errors return
no session. A plaintext write after local write closure is explicitly terminal
Invalid, including discarding any queued close_notify. Repeating the close
operation itself is idempotent. Session/config Debug exposes no secret state.

Narrow unwind boundaries retire affected state. A failure or a caught unwind
retires its session; it leaves the configuration, its identities and their
keys, which nothing changes, to the others. A clock's unwind retires the shared
clock, which then refuses all session work; ordinary
missing time retires the affected session without retiring that source.
Abort, OOM and panic hooks retain DESIGN.md's limits.

Requesting clean close stops new plaintext writes and appends close_notify
after queued output. Drain it completely before transport close completion;
completion does not prove receipt. Receiving close_notify allows draining
previously authenticated plaintext, then reports clean read EOF. In TLS 1.3,
the local write half may remain open. After peer close, intake consumes and
discards any further syntactically framed, size-bounded record unopened.
Malformed framing still fails Protocol.

TLS 1.2 requires prompt close_notify response and write closure. Discard
unencrypted pending writes. Ciphertext that consumed sequence numbers cannot
be omitted before another encrypted record: receiving a visible TLS 1.2 alert
record with pending encrypted output returns Protocol and aborts, whether that
output remains inside the facade or in a caller socket-write tail. Otherwise
process the alert normally and queue the close response when appropriate.
Never splice a close alert after omitted or partially transmitted ciphertext.
This conservative refusal also applies when the local write half is already
closed: simultaneous close_notify with local output still pending is Protocol.
It does not discard already delivered application success; the adapter records
TLS close failure separately from completed mail transactions.
The version-specific rules are in [RFC 5246 §7.2.1](https://www.rfc-editor.org/rfc/rfc5246.html#section-7.2.1)
and [RFC 8446 §6.1](https://www.rfc-editor.org/rfc/rfc8446.html#section-6.1).

Transport EOF without received close_notify is terminal Protocol, during a
handshake too. Any alert record that is one by its outer content type is
refused before handshake completion, TLS 1.2's encrypted ones and its warnings
included, where td-tls alone would pass some over. A protected TLS 1.3 alert is
judged by td-tls; neither an error nor closure produces handshake evidence.

Reads may continue after local close. No record follows the local
close_notify: an error discards what is queued and sends no alert, and a
KeyUpdate is not answered. Exercise malformed, oversized and
bad-MAC records after local close.

Once both directions are closed and output is drained, report Closed. Abort
immediately fences operations, clears retained I/O as hygiene and emits no
records; the adapter also closes the socket. Close/abort are idempotent.

## Open qualification

td-mta serves while this is open:

- Gateway authorization reaches no runtime. Verified pin and peer-address
  evidence and `check_gateway_policy` exist, but `serve` refuses gateway
  listeners and receiving refuses a session carrying gateway evidence.
- The shared clock's serialized callback cuts four busy established
  sessions' record throughput to under a third of what private clocks give
  (DESIGN.md, "Clock contention"). Removing it changes
  `UtcClock`'s contract, and its cost at service load is not measured.
- Retained peer state, decoded-message expansion, separate header and body
  polling, and admission of concurrent sessions and simultaneous traffic are
  not all accounted.
- Rust allocations, stack and whole-process RSS are not measured for complete
  generations with all admitted sessions and worker warm-up.

Tests contact only local peers.
