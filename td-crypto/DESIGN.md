# Cryptography and TLS boundary

## Status and ownership

This crate owns td's cryptographic API for its services: `Error`, `Entropy`,
`Digest` and `Crypto`, opaque SHA-256 and P-256 keys, DKIM verification,
bounded PEM readers, local server identities, trust stores, a shared clock,
and TLS configurations and socket-free sessions in both roles. Its
cryptography is td-primitives', its TLS td-tls and its certificates td-x509,
all crates of this repository; fixed known answers from AWS-LC pin
compatibility with keys and signatures made under it ("td-primitives backend
qualification" below). Mocks and interface tests are not cryptographic
conformance evidence. In this document "native" and "backend" name what is
td-tls's, td-x509's and td-primitives', as distinct from the facade's.

The two services share the crypto boundary and the network libraries.
Their network dependency graph is shown below. Each consumer may call
the facade directly. No network library depends on either service.

```text
td-mta and td-https -> td-acme, td-http, td-transport, td-crypto
td-acme             -> td-http, td-transport, td-crypto
td-http             -> td-h1, td-transport, td-crypto
td-transport        -> td-crypto
td-crypto           -> td-tls, td-x509 and td-primitives
td-tls              -> td-x509 and td-primitives
td-x509             -> td-primitives
```

These six crates are the admitted ones: td-crypto and the five over it. The
static td-https target
stages its own lock and local sources. td-mta/DESIGN.md section 3 owns
the direct mail dependency rule.

td-mta-schema owns the statements and their limits.
STORAGE.md owns local runtime and response scratch.

`td-crypto` does not depend on td-mta, its identifiers, configuration grammar,
mail protocols, storage, logging, workers or service administration. Its own
code uses std and follows the panic/indexing and unsafe contracts. Nothing in
its closure is from outside the repository.
`builder/src/crypto_policy.rs`, which DEVELOPMENT.md ("Crate manifests and
locks") names, holds more than the roster's rule for the admitted crates: the
exact manifests, for td-crypto its frame and its three dependency lines; each
lock's exact set of local crates, with no `source`; the root Cargo
configuration; and the selected normal and build graph. Changing any of them
is an explicit policy update. The
checkout's root `.cargo/config.toml` is required. Ancestor
`.cargo/config.toml` files are accepted only when each matches that same
compiled pin, allowing nested worktrees to use their own runner. Legacy
`.cargo/config` files remain refused at every level. Automatic build.rs
files are refused for all pinned local source packages in
`crypto_policy::LOCAL_SOURCES`: the six, and what they use, whose locks are
pinned by digest.
td-source-scan is td-primitives' dev-dependency. It is pinned
because the portable builds compile td-primitives' test executables
(PORTABLE.md), for which Cargo compiles it, and it is in no admitted
crate's selected graph and linked into no published executable.
The Cargo config pin contains only target runner settings, for
which Cargo selects the deepest definition. Any future pin change must
recheck ancestor merging and relative path behavior; identical files with
other settings need not have identical effective behavior. A nested
worktree that changes the pin therefore requires matching ancestor configs
too; an older worktree must rebase after an ancestor pin changes. Config
reads require regular files of at most 4096 bytes and are bounded even if
a file grows. These are trusted host checkout inputs, not a defense
against concurrent hostile path replacement.

Host tests, lints and builds of the admitted crates go through
`td-builder gate-crates crypto-cargo`, which uses a fresh Cargo home, runs
frozen and offline, and checks Cargo's selected graph first.
The native td-mta test leg builds td-db-server and td-mail from the same
checkout, so that tests can run a real store and a real mail client. These
host-only helpers follow their existing roster policy, not the private crypto
active-graph allowlist; portable crypto/mail builds and crypto-only
qualification do not require them.
TESTING.md owns helper selection and test-runner bounds; td-mta's
CONFORMANCE.md owns the fixture's evidence and limits.
The wrapper qualifies the provisioned host Rust toolchain, with the
provisioned `cc` (td-link on a td host) as its linker driver only: no
admitted crate compiles C, and the wrapper sets no C compiler or archiver
for build scripts. Host invocations
share `.td-build-cache/crypto-target` unless CARGO_TARGET_DIR is supplied.
Its build is not the portable artifact, whose inputs PORTABLE.md pins and
whose clean musl build it proves.

## Public API and failure rules

Public functions, traits, errors and opaque handles use only std types and
types defined by td-crypto. Never re-export a backend's modules, type aliases,
configuration types or error chains; a public function returning a td-tls or
td-x509 type would breach the boundary even without a direct consumer
dependency.
Concrete backend state lives in private fields/modules. There is one selected
implementation per operation in source, with no feature, environment or runtime
backend selector. The allocation-free `Sha256` and worker-oriented `BulkSha256`
are distinct resource contracts with fixed implementations, described below.

`Entropy::fill` returning success fills the entire caller slice. On a returned
error, discard the whole output, including bytes written before the error.
`Digest` streams SHA-256 and consumes its state to return exactly 32 bytes.
After any update error, callers must discard the operation; implementations
must also refuse every later update and finish. This includes test providers.
`Crypto` supplies fallible SHA-256 construction, fixed 32-byte constant-time comparison,
P-256 key generation/loading, public-point encoding and ES256 signing. Associated
key/digest types permit test implementations; shipped implementations must use
td-owned opaque types, not upstream types as their public associated types.

P-256 private keys cross the boundary as PKCS#8, public points as 65-byte
uncompressed SEC1, and ES256 signatures as 64-byte r || s. Key generation/load
are cold operations; callers supply output capacity and account for retained
key state. Signing consumes message bytes and applies SHA-256 once as part of
ES256. No undocumented prehash convention. `equal_digest` uses reviewed
constant-time code; ordinary Rust equality is not its production implementation.

After public-point extraction or signing fails, discard the key; implementations
must refuse later operations, including mocks. Crypto output buffers remain
unchanged on returned errors.

The four fixed errors are Capacity for insufficient output, Invalid for
malformed/unsupported/inconsistent key or certificate-envelope input, Entropy for recoverable random
source failure and Crypto for other recoverable provider operation failures.
They expose no provider diagnostics, nested provider error, secret bytes or
input-dependent formatted message. td-mta re-exports the shared traits and
maps these errors into its own port error enum. The shared crate never imports
that enum. The TLS configuration, progress, error and authentication contract
is [TLS.md](TLS.md); its interfaces follow the same ownership and redaction
rules.

## Backend and TLS implementation

### Worker-local entropy

`SystemEntropy::try_new` performs a nonempty one-byte random fill before
returning a handle. Construct it on its owning worker during cold setup. The
handle is neither Send nor Sync, so it cannot transfer an initialized handle
to an unwarmed thread. Empty fills succeed without reading. No Default
constructor bypasses warm-up.

Each nonempty fill is td-primitives' `random::fill`: it opens `/dev/random`
and reads exactly the requested bytes, so a process using td-crypto needs
`/dev/random` reachable and readable in its mount namespace; where it is
not, construction and every fill return Entropy. Since Linux 5.6 that read blocks only until the
kernel's CRNG is initialized, so the constructor's fill, and any fill before
that point, can wait without a deadline; this constructor supplies no timeout
or cancellation mechanism. A process that may wait therefore draws first,
before it blocks SIGTERM and SIGINT or opens anything a stop must reach;
td-mta's `serve` and `acme` do, a source test
pins it. On Linux 5.6
or newer, once that read returns no later read on the system waits, so
worker handles, handshakes and per-operation handles cannot block, though
each can still fail; worker start waits with no stop check, such as
receiving's wait for its two workers, rely on that. On an older kernel
`/dev/random` can block again whenever the kernel's entropy estimate runs
low, and nothing here prevents it. The handle holds no state and no Rust
heap buffer; there is no per-thread or process-wide generator state, no
reseeding and no exit-time cleanup. Each fill opens and closes one file
descriptor, so descriptor exhaustion is a returned failure. Beyond the
generator wait above, constructor success establishes no bound on later
elapsed time.

An open or read failure, a short read among them, maps to fixed
`Error::Entropy` and clears the entire caller slice. Callers must still
discard it; zeroed bytes are never successful entropy. There is no
weak-randomness or partial-byte fallback. This is observable hygiene, not
guaranteed erasure of compiler/caller copies. Private callback tests inject a
returned error after a partial write at the same boundary. A local sample
comparison is only a no-op/constant-output wiring check, not an
entropy-quality test.

### Streaming SHA-256

`Sha256::try_new` creates one inline td-owned operation with eight chaining
words, one 64-byte partial block, a checked byte counter and terminal-state
flag. Construction, updates and consuming finish use no heap, provider calls,
locks or OS calls. The fallible public API remains unchanged. The concrete
`Crypto` factory delegates to this constructor. This direct streaming operation
uses the owned primitive; bulk worker hashing, TLS and ES256 signing use
td-primitives' SHA-256.

The implementation adapts the FIPS 180-4 constants and compression algorithm
already present in engine/src/sha256.rs. It owns its checked streaming and
padding logic inside this crate; no engine helper or allocating file/string
adapter enters the production dependency graph. Compression uses a fixed
64-word schedule, 64 rounds and wrapping 32-bit additions. Loop counts and
memory addresses depend on public message length/round number, not message
contents. No data-dependent lookup table or hardware dispatch is used.

Checked total input length cannot exceed `u64::MAX / 8` bytes. Padding writes
the original big-endian bit length directly, without passing padding through
the counted update path. Length refusal or an internal bounds failure clears
and retires the state; later updates and finish return `Error::Crypto`. Only a
successful consuming finish returns 32 bytes. No clone/reset or alternate
backend selector is exposed. This implementation has no provider panic to
catch; the crate still requires unwinding for its other operations.

Retirement and Drop clear retained words, block and counters; compression
clears its schedule. `std::hint::black_box` follows those writes to discourage
dead-store removal in the qualified build. This is observable hygiene with
an optimization barrier, not a portable secure-erasure guarantee. Rust moves,
registers, compiler temporaries, caller input and abort/kill paths can retain
copies. No unsafe volatile-write helper or new dependency is introduced.
In the inspected x86-64 musl build, update refusal and drop without finish
clear state in place. Consuming finish clears a moved copy; the caller's
original stack slot and compression spills can retain message/state bytes.

Tests retain the four existing known answers and compare boundary lengths,
fragmentation and every split through 257 bytes against td-primitives'
separately written, CPU-dispatched SHA-256. Engine-derived code is not an
independent oracle for this implementation. Synthetic counters exercise the
limit without hashing exabytes;
counter differences also check that each upper padding-length byte matters.
Malformed private-state fixtures check fail-closed retirement. The portable
harness runs these cases and the existing mail-format digest fixtures. Its
inline state is at most 128 bytes; source and exact-artifact call-graph review
qualify the no-allocation and content-independent control/address claims for
the recorded compiler/flags/target. Repeat artifact review when those change.
This does not complete whole-service stack/RSS qualification or qualify other
primitives, targets or microarchitectural leakage outside that review scope.

### Bulk worker SHA-256

`BulkSha256` is an opaque streaming digest for bulk I/O workers, implemented
with td-primitives' inline SHA-256 context, which uses the CPU's SHA
extensions where a runtime check finds them. It implements `Digest` but does
not replace `Sha256` or the `Crypto::sha256` factory. Its contract permits
allocation and CPU dispatch; it makes no allocation-free, constant stack/RSS,
or portable secure-erasure claim. The caller bounds simultaneous contexts,
input chunks and total input, and checks deadlines between chunks. No backend
context, algorithm choice, clone or reset crosses the API.

Construction and consuming finish catch Rust unwinds and return only Crypto.
Each update removes the context before checking the cumulative
`u64::MAX / 8` byte limit and before entering the unwind boundary. Only success
restores it. Length refusal, returned error or unwind permanently retires the
operation, including after a partial update. A retired context is dropped
without clearing; compiler copies and abort/kill paths retain the ordinary
limitations. Abort, OOM and panic hooks are not contained. Tests compare
padding and chunk boundaries with the independently qualified owned digest
and inject update errors/unwinds; no test asserts a wall-clock performance
threshold.

### Inbound DKIM signature verification

The mail receiver passes the SHA-256 digest of the canonical signed headers,
the selected algorithm and the decoded DNS public key and signature to
`verify_dkim_sha256`. A parsed key yields its exact bit length and a signature
match or mismatch. Invalid keys and provider unwinds have separate errors.

The RSA path accepts a minimal PKCS#1 RSAPublicKey or a complete
rsaEncryption SubjectPublicKeyInfo with NULL parameters and zero unused
bits. The DKIM operation accepts 1,024 through 4,096 modulus bits,
including intermediate sizes. It applies the primitive's odd-exponent
bound of 3 through 2^33 − 1 and verifies PKCS#1 v1.5 SHA-256 over the
supplied digest. Only this operation uses the DKIM key range.
The Ed25519 path verifies the 32-byte digest as an Ed25519 message with a
32-byte raw public key. It rejects malformed and small-order public keys.
RFC 8463 Appendix A supplies independent signatures for both algorithms.

### Crypto factory and P-256 signing keys

`Provider` is a stateless td-owned implementation of `Crypto`; creating it does
not initialize state or warm a worker. Its SHA-256 factory delegates to
`Sha256::try_new`. Fixed 32-byte equality calls td-primitives' `ct::eq`,
which folds the XOR of every byte pair into one accumulator without an early
exit and passes the result through `std::hint::black_box`, with no
ordinary-equality fallback. That
is a source-level property; td-primitives/DESIGN.md records that no
instruction-level inspection has confirmed it in a compiled artifact, and
functional comparison tests do not establish exact-artifact timing behavior.

`P256Key` owns a td-primitives P-256 secret key and the public point derived
from it once at load, behind a private mutex. Public-point extraction and
signing serialize on that handle. Each operation borrows the key where it
lies, inside the same narrow unwind boundary, so a signature moves no copy
of the scalar. A returned
operation error or Rust unwind drops the key under the mutex. Later operations
fail Crypto; a poisoned mutex also refuses access, and the operation that finds
it drops the key. No clone,
private-scalar export or backend handle is exposed. The mutex can block;
these operations have no timeout/cancellation mechanism. A TLS identity keeps
its key apart from this handle ("Local server identity admission").

Key input is one complete unencrypted PKCS#8 v1 DER PrivateKeyInfo (version
integer zero), capped at `P256_PKCS8_CAPACITY = 150` bytes. The outer algorithm
must contain exactly id-ecPublicKey and named-curve prime256v1 OIDs. Its private
OCTET STRING contains one SEC1 ECPrivateKey sequence: version one, exactly
32 scalar octets, optional explicit [0] containing the same curve OID, then
optional explicit [1] containing a zero-padding BIT STRING with a 65-byte
uncompressed point. All lengths use minimal definite DER encoding; every
container must end exactly. The four accepted shapes are 67, 79, 138 and 150
bytes, depending on the two optional inner fields. That parse is structural.
The loader then refuses a scalar outside 1..n-1 and an embedded point that
differs from the one it derives, both Invalid, deriving the public point when
omitted. Structural acceptance alone is no key proof.

The DER entry point refuses encrypted keys, PEM, bare SEC1, PKCS#8 v2,
attributes, explicit curve parameters, compressed/hybrid/infinity encodings, overlong/indefinite lengths,
wrong/duplicate/reordered fields and trailing bytes at every level. These are
intentional subset restrictions. The formats follow
[PKCS#8](https://www.rfc-editor.org/rfc/rfc5208) and the
[ECPrivateKey structure](https://www.rfc-editor.org/rfc/rfc5915); curve
parameters may be inherited from the outer algorithm, the conventional
PKCS#8 encoding.

Generation requires caller capacity of at least 150 bytes before drawing.
It draws 32 bytes from td-primitives' `random::fill` and takes them as the
scalar when they lie in 1..n-1, drawing again otherwise (about once in four
billion draws), at most 64 times: a random failure maps to Entropy and
exhaustion to Crypto. It writes the 138-byte document with an inner public
point and curve parameters only in the outer algorithm, the shape AWS-LC
generated, and validates it against the same accepted subset before copying.
Return the used length and leave the unused tail unchanged. Public-point
output is exactly 65-byte SEC1; ES256 output is exactly 64-byte r || s.
Signing hashes the complete message with SHA-256 once; it accepts no
prehashed convention. Refuse messages beyond the SHA-256 bit-length limit.
Output buffers remain unchanged on returned errors; callers must treat them
as having no result. Caller-owned private-key input and generated output
remain the caller's secret-lifecycle responsibility.

Signing is td-primitives' ECDSA with RFC 6979's deterministic nonce from
HMAC-SHA256, so equal messages under one key give equal signatures and a
failed random source cannot repeat a nonce; it uses no entropy. It returns a
DER signature in a heap vector, which td-crypto converts to r || s, so each
signature allocates. This is not qualified for a no-allocation hot path.
A synthetic Rust error or unwind injection is not a random-failure test.

td-primitives' secret key clears its scalar words when dropped, and its
signer clears the nonce and the intermediate values it names, best effort;
td-crypto clears its scalar draw and its local copy of a generated document
with `ct::zero`. td-primitives/DESIGN.md's erasure non-claims apply: the
RFC 6979 generator's HMAC state, registers, stack spills, moved values,
caller buffers and the DER signature vector are not cleared, and abort/kill
bypasses every cleanup. Ordinary parse failures and an out-of-range or
inconsistent key map to Invalid; generation entropy failure maps to Entropy;
other generation/signing failures and caught Rust unwinds map to Crypto. No
panic payload becomes a public error. The whole-graph unwind and hook
limitations below apply.

This boundary requires Rust unwinding throughout the target graph, including
the final executable. The crate refuses its own compilation with `panic=abort`;
that check alone cannot detect linking an unwind-built rlib into a separately
compiled aborting executable. The supported portable Cargo build compiles the
whole graph with the default unwind strategy. Every future target recipe or
consumer build must preserve that strategy through final linking; a final-only
abort override is unsupported. Panic hooks still execute, and an aborting or
panicking hook is outside the boundary. Aborts, OOM and unwinding failures are not contained.
P-256 failure tests inject Rust unwinds at its private operation boundaries;
they do not establish allocation-failure or entropy-failure recovery.

Tests use only existing repository crypto material: the engine SHA-256 and
td-fido P-256 source/vector fixtures are compiled as test-only independent
oracles for the ES256 signer. Their own known-answer, valid/invalid
signature and arithmetic cases
qualify the oracle; generated signatures must verify against the message,
not its digest, and modified messages/signatures are refused. These sources
never enter the shipped backend or add a Cargo dependency. Portable staging
includes the exact oracle source files and vector data in its source digest.
The persisted-key fixtures under "td-primitives backend qualification" below
pin compatibility with keys AWS-LC wrote. Functional, grammar and failure
qualification does not complete allocation, timing, stack/RSS or service
integration work.

### Bounded PEM material syntax

`PemCertificates::chain` and `trust_bundle` borrow a complete bounded input
and validate every envelope before returning a reader. The reader stores
only the remaining slice and count. `decode_next` writes one certificate to
a caller buffer without allocation; insufficient capacity leaves the reader
and output unchanged for retry. Success leaves the unused output tail alone;
exhaustion returns None without writing. `CERTIFICATE_DER_CAPACITY` gives
callers a sufficient buffer size. Debug reports only the count.
The parser is a cold-path syntax interface, not verified identity evidence.

TLS.md owns the byte/count limits. A constructor refuses empty input, wrong
or mixed labels, headers, unknown text, invalid padding, and a malformed,
nonminimal or incomplete outer DER SEQUENCE. Inner certificate fields,
duplicate certificates, dates, names, signatures and trust are for the two
admissions below.
The constructor publishes no partial reader when a later block is invalid.
The text cap is checked before scanning; fixed counters and a four-byte DER
prefix replace input-sized temporary storage. The complete borrowed input
cannot change while a reader exists.

BEGIN may follow whitespace between blocks, including on the same line.
END starts its own line; neither marker permits trailing whitespace. LF and
CRLF are accepted, including mixed line endings; a final footer need not
have a newline. All six ASCII whitespace bytes are permitted between blocks.
Inside
base64, permit space, tab, LF and CRLF only. Standard alphabet and canonical
padding are required; padding is present exactly when the final quantum
needs it. No data may follow a padded quantum within a block. An empty DER
SEQUENCE is refused. These are intentional PEM subset restrictions.

`Provider::load_p256_pem` accepts exactly one PRIVATE KEY block, decodes
into a fixed 150-byte temporary, and delegates to the existing strict DER
and provider key checks. It does not match a key to a certificate. Its
borrowed input cap is 16 KiB; malformed/over-limit material returns Invalid,
while caller certificate output shortage returns Capacity. The temporary
clears on normal return, returned error and Rust unwind, with black_box after
clearing. That supplies ordinary hygiene only: decoded quantum temporaries,
registers, caller input and compiler copies may remain, and abort/kill can
bypass cleanup. Key construction retains the failure limits above.

Tests decode certificates of every length to a few hundred octets, encoded by
the test, and compare the base64 with a second, branching decoder; local generated
keys compare decoded PKCS#8 and public points. Exact input/count/DER limits,
truncations, malformed envelopes/padding, retry and output preservation run
in host tests and the isolated portable artifact. Syntax acceptance does
not validate X.509.

### Local server identity admission

`ServerIdentity::from_pem` accepts a bounded leaf-first chain, one P-256
PKCS#8 PEM key, one to 32 exact DNS bindings, and optional UTC seconds.
It publishes one owned identity only after all checks pass. It retains no
caller borrow and performs no filesystem, socket, DNS, trust-download or
system-clock operation. Names follow the mail configuration's ASCII hostname
shape, are folded to lowercase, and reject wildcards, IP literals, trailing
dots, underscore labels and duplicate folded bindings. SAN matching uses
td-x509's, including ordinary certificate wildcard semantics.

The identity retains its certificate bytes, names, its td-primitives P-256 key
and the inclusive validity intersection of every supplied certificate. The key
is immutable and needs no lock: sessions sign with it at once. Inspection
methods return only public certificate/name data and counts; Debug shows
counts only. Out-of-range inspection returns None. `check_validity` checks
supplied time again, and sessions do so at the points TLS.md names. This handle
has no TLS session or mail-authorization operation, and is not a remote trust
grant.

`restrict_names` cold-constructs an identity with a nonempty subset of already
admitted exact bindings. It applies the same canonicalization/duplicate limits,
refuses widening even to another name present in the certificate SAN, and
shares the existing key and chain. It preserves validity bounds and performs no
new key import, certificate parsing, trust operation or time extension. The new
name vector and small headers belong to the caller's existing generation
budget.

The owned metadata reader precedes td-x509's parsing. It uses checked slice
access, minimal definite lengths, fixed depth, a four-digit calendar and at
most 64 extensions per certificate. Duplicate extension OIDs, malformed OID
encodings, noncanonical known BOOLEAN/named-bit encodings and incomplete
containers are refused. Every SAN GeneralName envelope is checked, including
entries after a matching DNS name; IA5 forms must be nonempty ASCII, IP forms
must have four or sixteen octets, and registered IDs must be canonical OIDs.
Structured non-DNS GeneralName contents remain opaque; this is not full
semantic validation of every X.509 name form.
X.509 v3 is required, as by td-x509; issuer/subject names and serials otherwise
follow its parsing. Dates use whole-second Zulu UTCTime or GeneralizedTime,
1970 through 9999, with ordinary Gregorian leap years and no leap seconds
or fractions. Every supplied certificate, including a supplied root, must be
current.

Require a non-CA P-256 leaf with the exact uncompressed public point of the
loaded key. Issuers must be CAs. Present KeyUsage must permit digitalSignature
for the leaf or keyCertSign for an issuer; a non-CA leaf cannot claim
keyCertSign. Present EKU must include serverAuth; anyExtendedKeyUsage alone
does not satisfy it. Absent usage extensions are allowed.
RSA issuer modulus size is 2048 through 8192 bits; td-primitives validates
actual key/signature mathematics. The issuer algorithms are those of TLS.md's
certificate inventory, which td-x509's `Algorithm` holds, ML-DSA not among
them.

Reject duplicate or misordered certificates, and repeated issuer
subject/key pairs even when their certificate bytes differ. The key
comparison uses validated, reserialized SubjectPublicKeyInfo, so
compressed/uncompressed EC point aliases compare equal. Original
certificate bytes remain unchanged. This prevents a peer's path search
from bypassing an issuer and its constraints through an equivalent anchor
or intermediate. Check every supplied adjacent issuer name and signature,
and the last certificate's self-signature when self-issued. For a chain with
supplied issuers, also validate the path below the last of them, as td-x509
would for a peer that trusts that one: path lengths, name constraints and
usages. Self-issued intermediates count against a path length there. The last
issuer's own dates and usage are checked here; using it for consistency does
not trust it on any network peer.

An omitted issuer is allowed at a non-self-issued chain tail. Its absent
key means the tail's issuer signature cannot be verified locally; that
includes a lone CA-issued leaf. A self-issued tail must also be self-signed
in this subset: a rollover certificate signed by a different same-name
issuer must include that issuer. Issuer and subject are compared as encoded.
A provided self-signed leaf must verify its
own signature.
These checks establish local key/chain/name consistency, not a complete
public or private trust path. Peer verification and explicit/public trust
configuration remain separate. No fallback certificate or old identity is
published on refusal.

`TlsError` and `VerificationFailure` implement TLS.md's fixed categories.
Construction catches Rust unwinds, drops unpublished state and returns
Crypto. Input/format errors return Invalid; a mismatched valid local key
returns KeyMismatch. Missing time returns Clock. Time, name, usage and
signature failures carry the matching fixed verification reason; name
constraints and path lengths use Other. No backend error or input becomes an
error source. Abort/OOM and panic hooks retain the limits above. No secret
erasure, timing or whole-service resource guarantee follows from a returned
Result or a synthetic unwind fixture.

Owned vectors reserve checked bounded capacities. td-mta/RESOURCES.md charges
them to a generation.

### Trust-store admission

`TrustStore::from_pem` constructs an owned explicit private CA store;
`public_roots` selects only td-x509's table of public server roots.
There is no append, merge, OS-store read, network fetch or fallback operation.
An explicit bundle replaces public trust completely. The immutable handle
retains its source and exposes only its count and whether the source is
public; Debug prints those two fields. A private store keeps its certificates
in DER end to end, and no caller input.

Explicit input uses the bounded trust PEM reader: nonempty, at most 128 KiB,
128 certificates and 16 KiB DER per certificate. Every certificate passes the
owned metadata parser and td-x509's reader of an anchor; no best-effort
loader silently skips entries. A malformed later entry, duplicate subject/key
anchor or construction error refuses the whole store. Duplicate detection
uses the same canonical key representation as local identity admission. The local v3/date
syntax/extension-count subset above applies. Input time is not requested:
anchor certificate dates and signatures are not peer-path validation inputs.
Even an expired anchor or damaged self-signature can supply explicitly
trusted name/key material. This is trusted configuration, not a certificate
identity or proof that its issuer signed it.

The initial explicit private bundle is CA-only, with keyCertSign required
when KeyUsage is present. It does not implement leaf-certificate pinning.
Reject any anchor with an EKU, path-length or name-constraints extension in
this initial subset, though td-x509 would hold a path to them. They can still
occur on peer intermediates and are handled by peer path verification. Unknown
critical extensions are refused; other noncritical ones are ignored. A local
self-signed server leaf remains a valid
ServerIdentity, independently of the remote endpoint's trust configuration.

Private anchor keys follow the classical public-key inventory: P-256,
P-384, P-521, Ed25519 or RSA 2048..8192. After exact raw-format checks,
construction validates the key with td-primitives. EC keys require
SEC1 points: uncompressed 04 with 65/97/133 bytes, or compressed 02/03 with
33/49/67 bytes for P-256/P-384/P-521, which td-primitives' `uncompressed`
checks are on the curve; the hybrid form and the
point at infinity are refused. Ed25519 takes 32 bytes, compared and not
decoded here, except a small-order point in any of its fourteen spellings
(td-primitives' `ed25519::is_small_order`): verification is cofactorless,
so such an anchor or issuer would verify a forgery anyone can make. A
mixed-order key is taken, as nobody without its prime-order discrete log
forges for it. A key on no point verifies nothing: as an anchor it is
refused, and what a local issuer signed with it fails as `Signature`. A
peer's leaf or intermediate key does not pass through this admission; td-x509
refuses a small-order one wherever it would check a signature, so a
certificate a CA issued to such
a key verifies nothing. RSA uses the minimal PKCS#1 public encoding
already checked above, which td-primitives' RSA public-key parser must
accept: an odd modulus of 2048 through 8192 bits and an odd exponent of at least 3 and at most 33
bits. These are the keys AWS-LC admitted when it was the backend. Nested SPKI,
trailing bytes and incompatible encodings are Invalid. Local identity
issuers share these checks; the local P-256 leaf remains uncompressed only.
Key validation is not a peer signature proof. The certificate's unused
self/issuer signature need not use an admitted path-signature algorithm.

Public construction lists td-x509's anchors once; what they name is borrowed
from the program's own data. Their constraints and dates of distrust hold,
and they do not pass through the narrow private-CA subset
(td-tls/DESIGN.md, "Roots"). Public trust is allowed only for
outbound server verification: `ServerConfig::new` refuses a handle marked
public. This constructor alone authenticates no peer.

Configured-bundle syntax, constraint, duplicate, key and CA/usage refusals
all return Invalid. Allocation-reserve failures return Capacity;
reserialization failures and caught Rust unwinds return Crypto. No peer
Verification result is produced by trust construction.

Cold construction catches Rust unwinds and drops unpublished state.
Abort/OOM/blocking and unwind-hook limits remain unchanged. Tests use
disjoint generated CAs to prove complete replacement, ownership after input
reuse, atomic refusal, caps, supported key families, constraints and the
public list. All cases also run in the portable artifact.

### TLS over td-tls

td-tls has the handshakes, the records and the policy of versions, suites,
groups and signatures; td-x509 the paths; `td-tls/DESIGN.md` describes both.
This crate keeps what a service needs around them, and TLS.md is its contract:

| Need | From |
| --- | --- |
| no socket, one record at a time | td-tls's shape |
| partial reads and writes, output drained before more input | the session's own buffers: td-tls takes and gives whole records |
| 1 to 16 identities, 512 exact names, a name required (HTTPS) or not (SMTP) | the routing here, inside `Service::identity` |
| a changed name after a retry refused | td-tls |
| an address asked for, or a name with a trailing dot, refused | `Asked`, the name as it was sent, which the routing refuses |
| an identity of eight certificates and 64 KiB, and as much from a peer | `MAX_CHAIN`, with `room_for` it lent, or `room_to_read` on a client |
| a live change of certificate | a session keeps its `ServerConfig` and makes a `Service` of it for each record |
| STARTTLS | a new handshake on the same stream; what was buffered before it is the caller's to refuse |
| a clean close told from a cut | `Connection::is_peer_closed`, which `transport_eof` asks |
| public roots, or private ones in their place | a list of `public_roots` made once, or `Anchors::Certificates` |
| the clock, and one that fails | read here for each call, and `Trust::now` takes it |
| version and peer, for a Received header | `Connection::version`, `Peer::certificates` |
| no failed session used again | handshakes are taken by value; a `Connection` refuses |

**Configurations.** `ClientConfig::new` takes one TrustStore, a shared
ClockHandle and a TlsProtocol, Http1 or Smtp. An explicit private store
replaces the public roots completely. There is no client identity, OS trust
read, system-clock read or network operation. `ServerConfig::new` takes up to
sixteen identities, and shares them and their keys: no key is exported or
parsed again. Http1 goes with RequiredName, and Smtp, with one identity, with
DefaultIdentity or MatchPresentName. It refuses every other combination, empty
and over-long identity lists, names two identities have, and public roots as
the clients' authority. Each constructor asks the clock once, so none is made
without time, and a server's checks every identity by it: one invalid identity
refuses the configuration.
Lookup scans at most 512 names, ASCII case folded, and allocates nothing.
CertificateRequest has no list of authorities, so a large private bundle does
not make a large message.

**Sessions.** `TlsSession` holds one of a client's handshake, a server's or an
open connection, one record's input and the records to send. Every operation
first asks the clock, then runs under `catch_unwind` on state it has taken out
and puts back only on success. An error or an unwind therefore drops the
state, the output and the evidence, and is the session's fixed answer from
then on. The failed operation's caller buffers may have been touched and are
to be discarded with the caller's unsent tail. Abort, allocation failure and
panic hooks are outside this.

Between the choice of an identity and the end of the handshake each operation
checks that identity's dates again; an open connection is not ended by a
certificate's expiry. `handshake` in the status appears only once td-tls has
returned a `Connection`, which it does after the peer's Finished:
VerifiedServerName for a client, Unauthenticated for a server that asks for
nothing, and otherwise the SHA-256 of the client's leaf.

Buffers are bounded by what td-tls says it needs. A client's flight has
`MAX_FLIGHT` and its handshake storage `room_to_read(MAX_CHAIN)`; a server's has
its longest chain's room, its storage that, `MAX_HELLO` or, if it asks for a
certificate, `room_for(MAX_CHAIN)`, whichever is more. All of it goes when the
handshake is done, and an open session keeps at most one record of input and
one of output beyond its data. `queue_plaintext` takes at most 16,384 bytes and
waits until the last are drained; one unread record holds back the next.
Clocks aside, sessions of one configuration share nothing that locks.

What a consumer may meet:

- The facade sends `close_notify` on shutdown. After the handshake a
  TLS 1.2 client with its write side open also queues a
  `no_renegotiation` warning for the first `HelloRequest` in a record
  of its own. A failed session drops any alert td-tls sealed for it.
  The peer sees a closed socket. Only td's log records the cause.
- A peer's KeyUpdate is answered with the next data sent, not by itself, so a
  side that only reads never answers.
- A TLS 1.2 session whose key is worn out by a write closes with that write's
  record: `write_closed`, and the next write fails.
- A server takes the suite its client put first, and the share it sent.
- A signature scheme that does not fit the certificate's key is `Protocol`,
  not `Verification`.
- A server that asks for certificates speaks TLS 1.3 alone, where they are
  encrypted.
- From a peer, a certificate may have 32 KiB, and those after the eighth are
  not read. From a server all may have what the client's storage holds, 82 KiB.
- A signing key has no retirement. It never changes once made and
  td-primitives keeps no state of it, so a signature that fails, or unwinds,
  ends only its own session.

**The clock.** ClockHandle owns one boxed UtcClock behind a mutex. The source
must do bounded, nonblocking work and must not reenter its handle. Each call
takes the source out of its slot, invokes it inside a narrow unwind boundary
and restores it only after a normal return. None maps to Clock, ends the
session that asked, and leaves the source for others. An unwind drops the
source and permanently retires the handle for every configuration that shares
it; later calls fail Crypto, as they do on a poisoned mutex. A session reads
the retirement flag again before it publishes, without waiting for a callback
in progress. The handle's Debug shows no source state or time.

**Tests.** `src/tests/session.rs` has two sessions of this crate at the ends
of pipes of seven bytes: names, dates, clocks, unwinds, closes, bounds and
damaged records. `session_peer.rs` and `signatures.rs` have a scripted peer at
the other end (`scripted_peer.rs`). It speaks both versions in both roles with
every suite, presents a client's certificate, and sends what td-tls does not:
a retry, a ticket nobody asked for, a request for new keys. It is written from
the RFCs apart from td-tls and shares no code with it, and signs with
arithmetic that is not td-primitives' where a test says so
(`independent_signers.rs`). td-mta's process tests and one of td-net's have it at
their other end. Its limits: td wrote both readings of the RFCs, and its key
exchange, AEAD and hashes are td-primitives'. What nobody here wrote is in
OpenSSL's rows of `td-tls-test` and in BoringSSL's suite (td-tls/DESIGN.md,
"Proof"), which do not go through this crate.

A client's session takes 84 KiB when made, and a generation with private roots
2.0 MiB, under td-mta's bound of 8. td-mta/RESOURCES.md owns the budgets, and
has what td-mta's probes measured over this facade.

### Build and backend confinement

The portable build's inputs are pinned: the host Rust kit and its musl target
libraries, the authenticated Debian build root, whose binutils inspect and
split the artifacts, and the checksum-pinned musl source archive, whose notice
the linked libc carries. Nothing in the closure compiles C. PORTABLE.md
specifies the isolated static musl build, its packaging binary, the
clean-runtime smoke with its local TLS cases, and the compiler-resolved API
confinement.
The aarch64 cross-build uses the separately pinned target library and the
build root's Debian aarch64 cross binutils described there. It checks
static ELF architecture and API confinement and runs no ARM code; it is
neither aarch64 nor x86-64 runtime or resource qualification.
td-primitives supplies bulk digests, entropy, comparison, P-256 keys and
signing and certificate key validation, directly and, for TLS, through td-tls
and td-x509. The owned SHA-256 implementation serves allocation-free streaming
digests.
The portable musl artifact follows td-mta/DESIGN.md section 3; it does not
inherit the provenance of td's separate target image graph.

No selected package compiles C or links a system library; the exact
active-graph check refuses one that would. The portable build still names a
decoy as every C compiler and archiver, so a build script that reached for one
fails. Missing declared inputs fail.

The portable build combines rustc's private-dependency check with a resolved
public API graph, including
nested/hidden exports, aliases, signatures, generic bounds and associated
types. Only local and std/core/alloc definitions are allowed. Opaque private
backend fields are allowed; exported macros and unsupported public item kinds
are refused. Conditional compilation using `doc` or `debug_assertions` is
forbidden in the qualified configuration, including macro-generated conditions,
so rustdoc cannot hide a release API. The compiler pass separately covers dyn
trait implementations absent from the graph. PORTABLE.md owns the pinned compiler,
configuration, limits and mutation fixtures. The root-export doctests
remain small consumer checks; they do not establish the whole boundary.

This crate supplies opaque TLS configurations and bounded session progress through
td-owned types and caller buffers. No mail-specific authorization is delegated
to this crate. td-mta owns sockets, scheduling, deadlines, resource leases,
STARTTLS framing/reset, account/gateway policy and durable state. Its transport
adapters call this facade. This crate owns TLS records, handshakes and generic
chain/time/name/client-certificate verification. Verification results distinguish
verified identities from raw peer claims; td-mta applies gateway allowlists
before reporting gateway authorization. There is no ignore-verification escape.

TLS.md records the accepted sets and preference orders for TLS versions,
cipher suites, key-exchange groups, certificate and handshake signatures, and
local/peer key formats. Those lists are td-tls's and td-x509's constants, and
a change to them amends it. Persist standard keys/certificates/digests, never
backend state. Retain non-secret golden key fixtures,
including generated,
accepted and rejected PKCS#8 variants and inconsistent embedded public keys.
Replacement reconstructs contexts after restart and tests key interchange and
rollback in both directions; "td-primitives backend qualification" below holds
those fixtures. Algorithm, trust or format changes need their own explicit
compatibility handling.

## Qualification

The conformance suite is here, and mail integration
fixtures are in td-mta. Test SHA-256 chunk boundaries/known answers, fixed-length
constant-time comparison's functional results, public-point known answers,
key generate/load round-trips, malformed-key rejection, capacity/error mapping
and fault-injected entropy failures. Verify generated ES256 signatures as raw
64-byte r || s, not DER, with an independent test-only verifier qualified by
known valid and invalid vectors. Cross-backend tests compare verification,
never randomized signature bytes. Pin and approve external vectors/tools
before adding them. TLS tests cover the configured policy and malformed/refused
peers. All endpoints are local.

Every backend change must requalify allocations, peak stack and
whole-process RSS on the supported artifact/CPU paths; with no C in the
closure, all heap goes through Rust's allocator, which the allocation probe
counts. td-mta/RESOURCES.md owns the service budgets;
wrapping a library does not establish those bounds. Warm crypto-using workers
before admission. Document and verify secret ownership, wipe-on-release and
its limits, including provider internals and compiler-created copies. Drop or
Vec::clear alone does not prove erasure. An allocator hook
or any other new unsafe surface first requires the normal UNSAFE.md amendment.

A Result wrapper cannot contain an abort. The random source refuses rather
than falls back; there is no weaker randomness or partial-byte fallback, but
OOM and abort still terminate the process. Callers must recover durable state
after process death. Test returned-error
handling separately from process-death recovery and report which fatal paths
were audited/exercised. Do not claim arbitrary provider panic/OOM survival.

The primitives live in `td-primitives` (AGENTS.md principle 2). Cross-component
primitive consolidation has its
design in `td-primitives/DESIGN.md`. Each primitive needs independent
cryptographic and exact-artifact side-channel review, repeated whenever the
reviewed code, compiler, flags or target change, including nonce
generation and entropy/optimization-barrier choices; passing functional tests
alone is insufficient. td-primitives/DESIGN.md states the source-level
claims and what is not claimed. Do not prebuild unused primitive interfaces.

Side-channel review scope. A model-run side-channel review (Claude Opus
5.5) of the secret paths td-crypto uses found no secret-dependent
branch, secret-indexed load or nonce flaw. Those paths are P-256 key
generation and signing with its RFC 6979 nonce; X25519, P-256 and P-384
ECDH; AES-GCM; ChaCha20-Poly1305; HMAC and HKDF; comparison; entropy; and
private-key PEM decoding. It covered their source and the
disassembly of the crypto-cargo gate's host build and of the portable td-mta
artifacts PORTABLE.md's builds produce for x86_64-unknown-linux-musl and
aarch64-unknown-linux-musl: pinned Rust 1.99.1 and LLD 23.1.1, the release
profile, `target-cpu=x86-64` and `generic` respectively, `+crt-static`, frame
pointers and `debuginfo=1`. It measured nothing itself. A separate
dudect-style timing measurement of these paths, the private-key PEM decoder
included (td-primitives/DESIGN.md, "Timing measurement"), found no |t| above
4.5 at a million samples a path on one x86-64 machine, in the x86-64
portable artifact's test executables, which the same pinned toolchain
builds with the same flags but which are not the `td-mta` binary, and both
its positive controls did; aarch64 timing, power, electromagnetic and
microarchitectural leakage remain unmeasured. It assumes data-independent
timing of AESENC, PCLMULQDQ, MUL and UMULH and the conditional moves and
selects, which on aarch64 holds without PSTATE.DIT only by core
implementation. It does not cover td-tls or td-x509, and it holds for that
toolchain, those flags and those targets only. The portable builds of both
targets assert part of it (PORTABLE.md, "Compiled constant-time form"):
the out-of-line bodies of P-256's and P-384's point addition, the bitsliced
AES S-box, `ortho` and `shift_rows`, and GHASH, each kept out of line by
`#[inline(never)]`, must hold no conditional branch and call nothing but
each other and the loop-counting `mont_mul`, and a routine missing from
the symbols fails. Point addition's fourteen Montgomery multiplications
are calls to `mont_mul`, whose body the review found branches only on
slice lengths and which is not gated. The routines that branch only on
loop counters or lengths (the table selection, the X25519 ladder,
ChaCha20's block, `ct::eq`, `mont_mul`) are not gated, nor is any
instruction whose latency depends on its data, so a change to them, or to
the review's other findings, needs the review again.

Cryptographic review scope. Two model-run cryptographic reviews (Claude
Opus 5.5 and Claude Fable 5.1), made independently of each other, read
every td-primitives path td-crypto uses, and td-crypto's own key admission,
at a8d3d3e33: the secret paths the side-channel review lists, and P-256,
P-384, P-521, Ed25519 and RSA PKCS#1 and PSS verification, point
decoding, `bignum`, DER and certificate key admission. Fable built
references of its own for ECDSA verification, ECDH, point decoding, RFC
6979 signing and RSA, and ran 2,344 ECDSA verification rows, 300 RFC 6979
signatures compared byte for byte, 566 ECDH rows, 846 point-decoding rows
and 897 RSA rows, the e = 3 forgery shape among them. Opus built
references for EC public keys, ECDH, decompression, ECDSA and RFC 6979
signing, X25519, Ed25519, RSA, and AES-GCM and ChaCha20-Poly1305 (a
textbook AEAD), and ran 1,029 EC, RSA and Ed25519 vectors, 261 AEAD
cases, 20,000 random robustness inputs and 152,437 single-bit flips.
Everything else was checked against the specifications and the committed
corpora. Key-usage parsing (`certificate.rs`) was read by Fable only;
Opus read only the public-key extraction and `rsa_size`. Neither found a
disagreement or a blocking defect. The repository user accepted these
two model-run reviews as F04's independent cryptographic review; no human
has reviewed this cryptography. Their findings are answered: a
small-order Ed25519 key is refused as an anchor or local issuer, and
later by td-x509 wherever it signs (above);
td-primitives reports which hardware backends a test run reached and can
require all of them; ECDSA signing's nonce retries, and `bignum` at 4, 6
and 9 limbs, have known answers from Python; and td-primitives/DESIGN.md
states the e = 0 bound exactly and records what is not claimed: fault
attacks on deterministic signing, low-s normalisation, a bound on AES-GCM's
AAD, and a device-type check on `/dev/random`. The changes those answers
made to reviewed paths, `canonical_key` and the signing loop, were covered
by two code reviews of their own (Opus and Fable), which reran the
generators and found signing byte for byte unchanged over 5,000 keys.
Not reviewed: td-tls and td-x509; this crate's
session and record layer, and X.509 parsing beyond the public key and key
usage; this crate's own `Sha256` (`sha256.rs`), `BulkSha256`
(`bulk_sha256.rs`) and `der.rs`; whether the TLS identity key signs
anything else (ES256 and ACME key separation), the ACME/JWS consumer of
`sign_es256`, and td-mta's use of the facade; td-primitives code td-crypto
does not use; Ed25519 signing; behaviour on CPUs without AES-NI, SHA-NI or
AVX2; and aarch64 and the portable artifacts, as the review ran on the
x86-64 host build. The reviewers ran no mutation testing of their own.
The review holds for the code it read; a change to a reviewed path needs
it again.

### Clock contention

Sessions share one thing that locks: the clock's source, which the handle
calls for one of them at a time. Every operation asks it, so record work waits
behind other sessions' callbacks. Whether the handle is retired is a flag, read
without that lock; it is set under the lock before the failing call returns. A
key needs no lock, and handshakes on one identity sign at once.

The session contention run (`tls_session::tests::contention::session_contention`,
on demand; TESTING.md says how to run it) measures that through
complete sessions. Four established server sessions time each 16 KiB
record's `receive_record` and `read_plaintext` while two threads complete
TLS 1.3 handshakes, each a signature and several clock callbacks, for four
seconds a phase. In a shared phase every thread uses one identity,
configuration and clock whose callback reads system and monotonic time, as
td-mta's workers share theirs; in a private phase each thread has its own,
so the difference is what sharing costs.

The figures on record are of the facade over Rustls, on a 16-thread x86-64
development host in release; over td-tls the run has not been made. With no
handshakes, shared records took p50 84 to 85 µs and p99 182 to 186 µs, and
private ones p50 23 to 24 µs and p99 28 µs, about 3.5 times as many a phase.
With `ClockHandle::now`'s mutex bypassed every shared phase matched the
private ones, so the serialized callback was the whole of what sharing cost,
and the callback and its mutex are the same over td-tls.

These are not a latency bound. Each established
thread also does its client's work, untimed and through the same shared
clock, so the loop is closed: a stall shows as one long sample and fewer
records, not as queued arrivals, and the percentiles pool four threads. The
run needs six free hardware threads. Its shared records stream about 375
MB/s, far above td-mta's ordinary load; the clock's cost at a service's
rate, with its sockets, workers and other processes, is not measured.
Removing the cost needs callbacks that run concurrently, a change to
`UtcClock`'s contract, which serializes them so an unwinding callback
leaves no state another caller could see.

### td-primitives backend qualification

AWS-LC was this crate's backend until td-primitives replaced it. What it
wrote and checked is kept as fixed known answers in `src/fixtures/`, read by
`backend_tests.rs`, so compatibility with keys and signatures made under it
needs no AWS-LC at test time:

- `aws_lc_keys.txt`: four P-256 keys AWS-LC generated, as its 138-byte PKCS#8
  documents, with their public points and AWS-LC's raw and DER signatures.
  Each loads here in all four accepted shapes to AWS-LC's public point,
  AWS-LC's signatures verify under td-fido's independent verifier and
  td-primitives, and this backend's signatures with the key verify under the
  independent verifier.
- `td_keys.txt`: four keys in this backend's generated shape, from
  td-primitives scalars, with td-primitives' DER signatures. When they were
  written AWS-LC loaded each to the same public point and verified each
  signature, so a key generated here loads under the backend it replaced;
  the test holds that a freshly generated document has that same layout.
- `aws_lc_signatures.txt`: AWS-LC's signatures under each certificate
  algorithm it signs. With td-x509's big-integer rows
  (`td-x509/tests/signature_answers.txt`), td-x509's tests have each taken
  under exactly its own algorithm (PKCS#1 also under the
  identifier without NULL parameters), with an EC key uncompressed or
  compressed but never in another form, refused after a changed message or
  signature byte, and no refused row taken under any: the
  answers AWS-LC gave for the same inputs, but for the signature under the
  small-order Ed25519 identity key, which AWS-LC took and td-x509 refuses.
- `certificate_paths.txt`: twenty AWS-LC-signed paths, a P-256 leaf under a
  root for each algorithm it signs with and each EC root's key in both point
  forms, which td-x509's tests and this crate's trust stores verify, and which
  fail with a changed leaf signature; and `ml_dsa_path.txt`, an ML-DSA-44 path
  AWS-LC accepted, which td-x509 refuses.

The loader test holds the scalar and embedded-point checks pkcs8 parsing
leaves to it: scalars 0, n, n + 1 and all ones are Invalid in every shape, 1
and n - 1 load, and another key's embedded point is Invalid, as AWS-LC
refused them.

`tests/signatures.rs` runs this crate's own sessions, as a client in either
version and as a server requiring client certificates in TLS 1.3, against the
scripted peer ("TLS over td-tls"), whose
handshake signatures come from arithmetic (`independent_signers.rs`) sharing no
code with td-primitives: RSA PKCS#1 v1.5 and PSS, ECDSA on each admitted curve,
Ed25519, SHA-384 and SHA-512. Its keys are `src/fixtures/handshake_keys.txt`,
written by `handshake_keys.py`. As client, this crate completes every
admitted scheme under each version and suite kind that allows it; as
server, it takes every admitted client-proof scheme. Both roles refuse a
corrupted signature, a scheme the key does not fit, and the wrong hash, padding
or PSS salt length. TLS 1.2's curve rule is TLS.md's
and is pinned as stated. Only the signing is independent: key exchange,
AEAD and transcript hash are td-primitives', and
the certificates are td-primitives' P-256 signatures. The hashes and
Ed25519 have known answers there; the ECDSA and RSA encoders have none of
their own, so their correctness rests on td-primitives' verifiers, which
are anchored on AWS-LC's answers, accepting them.

Certificate key admission has
known answers built with Python's big integers
(`src/fixtures/canonical_keys.py`): valid, off-curve, out-of-range,
non-residue, hybrid, infinity and truncated EC points in both forms, with
compressed and uncompressed aliases comparing equal, RSA keys at and
past each modulus and exponent bound, and Ed25519's eight small-order
points and six other spellings of them, refused, beside a prime-order, a
mixed-order and an undecodable key, taken.

The same tests run on the portable musl artifact as named smoke cases
(PORTABLE.md); its aarch64 cross-build compiles them but runs none.
Allocation, stack and RSS evidence is in td-mta/RESOURCES.md and
PORTABLE.md. The model-run cryptographic and side-channel reviews are
scoped above; the TLS service's resource qualification remains open
(TLS.md, "Open qualification").

### Exact issued DNS identifiers

`ServerIdentity::check_exact_dns_names` checks that the leaf SAN contains
exactly the identity's admitted bindings, once each, using ASCII case folding.
It refuses wildcards, additional DNS names and non-DNS GeneralNames. The
existing bounded DER/SAN reader supplies the bytes; no alternate certificate
parser is introduced. Ordinary externally provisioned identities retain their
existing wildcard/name-coverage semantics unless the caller requests this
additional check. ACME publication requires it before selecting a generation.
This checks identifiers, not public-root trust; the issuer response still needs
an authenticated configured CA transport.
