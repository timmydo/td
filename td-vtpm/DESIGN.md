# td-vtpm: td's own TPM 2.0

td-vtpm is td's own software TPM 2.0, in place of swtpm, which td
cannot build: swtpm and libtpms need OpenSSL, GLib, json-glib and
GnuTLS, none of which td builds, and no td test runs on swtpm. td-vtpm
implements the commands firmware and a guest kernel send at boot and
td's objects, sessions, policies, lockout hierarchy, signatures and
contexts (below). td-vmm presents it to UEFI guests (`td-vmm/DESIGN.md`,
"UEFI boot"),
`native-install-encrypted` installs onto it and `native-boot-encrypted`
boots the installed selector against it (td-install/DESIGN.md),
td-secret's direct-boot guests and full system guest
(`native-secret`, `native-secret-system`, td-secret/DESIGN.md) seal,
measure and recover through it, and the TPM oracles of td-tpm,
td-protector and td-secret run against it in process
(td-tpm/DESIGN.md).
It implements only the part of TPM 2.0 (TCG TPM 2.0 Library, Parts 1
to 3) that td, its firmware and its kernel use, and answers anything
else as unimplemented.

It is `std`, because td-primitives, its cryptography, is; it forbids
`unsafe` and adds no syscall surface to `UNSAFE.md`. Its one
dependency is `td-primitives = { path = "../td-primitives" }`: SHA-256,
HMAC-SHA256, P-256 and AES-128-CFB. A `Tpm` holds fixed arrays and a
caller supplies every buffer it writes, and td-primitives' HMAC, ECDH
and ECDSA allocate nothing beneath it. The one allocation on its paths
is AES's: td-primitives boxes a key schedule so that a cipher moves
without copying its round keys, and changing that would reach TLS's
ciphers, so each parameter encryption, private-area wrap and unwrap
allocates one schedule and frees it.

## Trust posture

td-vtpm is a guest device, not a hardware root of trust. Its seeds,
authorization values and keys are bytes in the host process and in
the state the caller persists; whoever holds that state holds the
TPM. A guest's measured boot and sealed secrets are only as private
as the host account that runs td-vmm. That is the posture swtpm had
in the same role. It is the right one for a test oracle and a VM
TPM, and nothing in td treats td-vtpm as evidence about the host.

## API

- `Tpm::manufacture(env)` makes a new TPM: fresh endorsement, storage
  and platform seeds from the caller's entropy, empty authorization
  values and default dictionary-attack parameters. A fresh TPM is how
  a test asks for "another TPM": nothing it seals opens elsewhere.
- `Tpm::execute(env, locality, command, response)` runs one complete
  command and writes one complete response into the caller's
  `[u8; RESPONSE_MAX]`, returning its length. It never fails: a
  malformed or unsupported command gets a TPM error response.
- `Environment` supplies the TPM's random bytes and a monotonic
  millisecond clock. td-vmm takes both from the host; tests pass a
  deterministic source.
- `Tpm::save` writes the TPM's non-volatile state into a caller
  buffer, and `Tpm::restore` rebuilds a TPM from it. `nv_changed`
  says whether a command changed that state since the last save, so a
  caller persists after exactly those commands.
- `Tpm::reset` is the platform's `_TPM_Init`: a power cycle in place,
  for a caller that keeps one `Tpm` across reboots. The volatile state
  goes, the non-volatile state stays, and the next command must be
  `Startup`. td-vmm instead starts a new process for each boot and
  restores the TPM from its state file, which is the same cycle.

A power cut is the caller dropping the `Tpm` without `Shutdown`, or
resetting it: the next `Startup` sees a non-orderly shutdown.

## On the host

`host::Simulator` is one TPM for the in-process oracles of td-tpm,
td-protector and td-secret, which take td-vtpm as a dev-dependency, as
td-firstboot and td-portal do because they compile td-secret's oracles
by `#[path]`.
`Simulator::manufacture` opens `/dev/urandom` for its entropy, makes a
new TPM and sends `Startup(CLEAR)`; its clock starts at zero and moves
only by `advance`, so a lockout test passes time without waiting.
`execute` runs one command at locality 0 into the caller's
`[u8; RESPONSE_MAX]`. A failed entropy read is sticky: that command and
every later call answer `HostError::Entropy`, since the TPM may have
drawn the zeros put in its place. `shutdown` sends `Shutdown(CLEAR)`;
`restart` is a power cycle through `save` and `restore`, then
`Startup(CLEAR)`, so every restart round-trips the persistent state
format, and it is orderly only after `shutdown`. Errors are
`HostError` values, never a panic, and the simulator adds no
allocation of its own (the TPM beneath it boxes AES key schedules). It
is not shared: a test that wants
several handles on one TPM, or a transport that owns one, holds it in
its own `Rc<RefCell<_>>`. Each caller's `td_tpm::Transport` over it is
its own few lines, since td-vtpm does not depend on td-tpm and td-tpm
takes td-vtpm only for its tests.

## Persistent state

`save` writes, in order: the magic `TDVTPM`, a 16-bit format version
(2), the 16-bit length of the body, the body, and SHA-256 over
everything before it. `restore` refuses a wrong magic, an unknown
version, a length that disagrees with the input, a body that does not
parse exactly, or a digest that does not match, so a torn or
corrupted file is refused rather than half-read. The caller makes
writes atomic (td-vmm writes a temporary file, syncs it and renames
it over the old one); the digest guards what reaches the disk anyway.
A later field is a new version, and `restore` refuses an older one
rather than migrating it: the state is a test or VM fixture, and a
caller that changes versions starts a fresh TPM. Version 1, before
the owner and endorsement proofs, the lockout authPolicy and
`disableClear`, is refused like any other: td-vmm answers a state
file of it with "refused TPM state", and its caller passes a fresh
path for a new TPM.

The body holds the three primary seeds, the owner and endorsement
proofs, the owner, endorsement and lockout authorization values, the
dictionary-attack counter and parameters, whether a failed lockout
authorization has disabled the next, whether the last shutdown was
orderly, whether a DA-protected entity was authorized since
`Startup`, `disableClear`, the lockout hierarchy's authPolicy if one
is set, and what an orderly `Shutdown(STATE)` saved: the PCR values a
Resume keeps, the PCR update counter, the platform authorization, the
`shEnable`, `ehEnable` and `phEnableNV` enables, and the null seed.
`restore` refuses an enable bit outside those four.

## Commands

| Code | Command | Notes |
|---|---|---|
| 0x144 | Startup | `CLEAR` or `STATE`; nothing else runs before it |
| 0x145 | Shutdown | `CLEAR` or `STATE`; marks the shutdown orderly |
| 0x143 | SelfTest | Always passes |
| 0x142 | IncrementalSelfTest | Nothing left to test |
| 0x17c | GetTestResult | Empty data, success |
| 0x17b | GetRandom | Up to 32 bytes from the caller's entropy |
| 0x17a | GetCapability | The algorithms it implements; handles: PCRs, permanent handles, loaded objects, and loaded or saved sessions; commands; the PCR bank; properties, with live session and object counts; the P-256 curve |
| 0x17e | PCR_Read | SHA-256 bank only, at most 8 digests a response |
| 0x182 | PCR_Extend | SHA-256 digests; others refused |
| 0x121 | HierarchyControl | Platform authorization sets or clears any enable; setting `phEnable`, already set, changes nothing. Owner authorization only clears `shEnable`, endorsement authorization only clears `ehEnable`; anything else answers `TPM_RC_AUTH_TYPE`. Clearing a hierarchy's enable flushes its loaded objects, as the reference's `ObjectFlushHierarchy` does |
| 0x129 | HierarchyChangeAuth | At most 32 bytes, trailing zeros removed |
| 0x131 | CreatePrimary | An ECC P-256 storage key (restricted decryption, AES-128-CFB) or ECDSA signing key in any hierarchy, derived as "Primary keys" says |
| 0x153 | Create | Keyed-hash sealed data of 1 to 128 bytes under a storage key |
| 0x157 | Load | A sealed object under the storage key that created it |
| 0x15e | Unseal | |
| 0x165 | FlushContext | A loaded object, or a session loaded or saved |
| 0x176 | StartAuthSession | HMAC, policy and trial sessions, unbound, unsalted or salted by ECDH on a loaded storage key; AES-128-CFB or no parameter encryption; SHA-256 |
| 0x17f | PolicyPCR | |
| 0x16b | PolicyAuthValue | |
| 0x16c | PolicyCommandCode | |
| 0x189 | PolicyGetDigest | |
| 0x126 | Clear | Under the lockout or platform authorization; "Lockout hierarchy" says what it resets |
| 0x127 | ClearControl | The lockout authorization only disables `Clear`; the platform's also enables it |
| 0x12e | SetPrimaryPolicy | The lockout hierarchy's authPolicy: a SHA-256 digest, or empty with `TPM_ALG_NULL` |
| 0x139 | DictionaryAttackLockReset | The failure count to zero |
| 0x13a | DictionaryAttackParameters | Keeps the failure count, as the reference implementation does after its errata |
| 0x15d | Sign | ECDSA with SHA-256 by an unrestricted key, over the digest sent |
| 0x167 | LoadExternal | A P-256 signing key's public area alone, into the null hierarchy |
| 0x177 | VerifySignature | ECDSA with SHA-256 |
| 0x161 | ContextLoad | An object's context into a free slot; a saved session's, once |
| 0x162 | ContextSave | A loaded object, which stays loaded, or a loaded session, which is then saved |

This is the set firmware and a Linux kernel without
`CONFIG_TCG_TPM2_HMAC` issue at boot, td-boot's PCR 11 and
td-protector's PCR 12 extensions, td-tpm's PCR-policy and
PIN-authorized seals, the lockout hierarchy td-tpm takes, the FIDO
guest tests' signer and td-secret's ES256 verifier, and the kernel's
resource manager, which swaps every object and session through
ContextSave and ContextLoad around each command.

Every other command code answers `TPM_RC_COMMAND_CODE` (0x143). An
error response is the tag 0x8001, the length 10 and the response
code, with no body, whatever the command's tag was.

## Behaviour

**Startup and shutdown.** Before `Startup` every command answers
`TPM_RC_INITIALIZE`. `Startup(CLEAR)` after anything but
`Shutdown(STATE)` is a TPM Reset: every PCR takes its initial value,
the platform authorization is cleared, all four enables are set, and
the null seed is drawn anew. After `Shutdown(STATE)` it is a TPM
Restart, the same but keeping the null seed. `Startup(STATE)` after
`Shutdown(STATE)` is a TPM Resume: it restores what that shutdown
saved and sets `phEnable`; with nothing saved it answers
`TPM_RC_VALUE`. `Shutdown` records an orderly shutdown in the
persistent state. Any command but another `Shutdown` after it cancels
that record, as the TPM did not stop there. TPMA_STARTUP_CLEAR's
`orderly` reports how the previous power cycle ended. Loaded objects
and sessions are volatile: `reset` and `restore` start without them.

**PCRs.** There is one bank, SHA-256, with 24 PCRs. Their localities
follow the PC Client Platform TPM Profile: PCRs 0 to 16 and 23 extend
from any locality, 17 to 19 from localities 2 to 4, 20 from 1 to 4,
and 21 and 22 from 2. At a reset PCRs 0 to 16 and 23 are
zero and 17 to 22 are all ones. A resume keeps PCRs 0 to 15. Every
extend advances the update counter. A selection, or an extend's digest
list, holds at most one entry, as there is one bank, and names SHA-256;
another hash answers `TPM_RC_HASH`.

**Objects.** A public area is SHA-256 throughout. An ECC object is a
P-256 key with no KDF: either a storage key (restricted and decrypt,
not sign, AES-128-CFB, no scheme) or a signing key (sign, neither
restricted nor decrypt, no cipher, ECDSA with SHA-256 or no scheme).
A keyed-hash object is sealed data: no scheme and none of sign,
decrypt or restricted. Any other type, hash, curve, cipher, scheme,
reserved attribute or combination answers the matching format-one code
for the public parameter. A Name is the SHA-256 algorithm identifier
and the digest of the public area; a qualified Name hashes the
parent's qualified Name, or a primary's hierarchy handle, with the
object's Name. `Create` takes sealed data whose `sensitiveDataOrigin`
is clear, draws a 32-byte seedValue and sets `unique` to SHA-256 of
seedValue and data. Its private area is this TPM's own: an HMAC-SHA256
over the encrypted sensitive area and the object's Name, then that
area (the authorization value, seedValue and data) under AES-128-CFB.
KDFa over the parent's protection seed gives the cipher's key and IV
("STORAGE", over the Name) and the HMAC's key ("INTEGRITY"). `Load`
verifies the HMAC before anything else, and then that `unique` matches
the data; a private area another parent wrapped, or any changed byte,
answers `TPM_RC_INTEGRITY` for the private parameter (0x1df), as
swtpm does. Creation data names no PCRs, the locality, the parent and
outsideInfo of at most 64 bytes; the creation ticket's digest is an
HMAC over the ticket tag, the Name and the creation hash, keyed with
the hierarchy's proof: the owner's and the endorsement's are drawn at
manufacture and again by `Clear`, and the platform's and the null
hierarchy's are KDFa of their seeds, so the null proof changes at each
TPM Reset. Three objects are loaded at once.

**Sessions.** `StartAuthSession` takes a 16- to 32-byte caller nonce
and answers a 32-byte TPM nonce. Bound sessions are not implemented:
the bind handle must be `TPM_RH_NULL`. With `tpmKey` `TPM_RH_NULL`
the salt must be empty and the sessionKey is empty. With a loaded ECC
decryption key the salt is the caller's ephemeral point (two TPM2Bs);
Z is the key's scalar times that point, the salt is KDFe(Z, "SECRET",
the ephemeral x as sent, the key's x), and the sessionKey is
KDFa(salt, "ATH", nonceTPM, nonceCaller). An HMAC session answers to
0x02 handles and a policy or trial session to 0x03 handles; eight are
tracked and three loaded. `PolicyPCR` in a policy session compares a
non-empty `pcrDigest` with the selected PCRs' current digest
(`TPM_RC_VALUE` for the parameter, 0x1c4) and records the PCR update
counter; a later `PolicyPCR` once the counter has moved answers
`TPM_RC_PCR_CHANGED`, as an earlier one no longer holds. A trial
session takes the digest as given, or the current one when it is
empty. Each assertion extends the policy digest as Part 3
specifies: `PolicyPCR` with its selection as sent and the digest,
`PolicyAuthValue` with its code, `PolicyCommandCode` with its code and
the command's. A second, different `PolicyCommandCode` answers
`TPM_RC_VALUE`.

**Authorization.** A command's authorized handles take sessions in
order, and a further session must set `decrypt` or `encrypt`, or it
answers `TPM_RC_ATTRIBUTES` for that session. td-vtpm keeps no audit
digest, so `audit`, `auditExclusive` and `auditReset` answer the same,
as do the reserved bits. The password session
(`TPM_RS_PW`) carries an empty nonce and the authorization value
itself, which is compared after removing trailing zeros; its response
is an empty nonce, attributes 0x01 and an empty HMAC. An HMAC session's
HMAC, and a policy session's after `PolicyAuthValue`, is HMAC-SHA256
keyed with the sessionKey and the entity's trimmed authorization value
over cpHash (SHA-256 of the command code, every handle's Name and the
parameters as sent), nonceCaller, the session's nonceTPM and the
attributes. In the first session, when it authorizes a handle, the
nonceTPM of a decrypt session other than it and of an encrypt session
other than it and the decrypt session go between the nonces and the
attributes (Part 1's nonceDecrypt and nonceEncrypt); no response HMAC
includes them. With no sessionKey and no authorization value the HMAC
key is empty: the command may carry an empty HMAC, and the response
then carries one too, or the HMAC under the empty key, and the
response then carries that, as libtpms's ComputeCommandHMAC and
ComputeResponseHMAC decide by the caller's HMAC. A session that
authorizes no handle is keyed by its sessionKey alone.
A policy session without `PolicyAuthValue` is keyed by its sessionKey
alone too, and its failure, like that of a session that authorizes
nothing, answers `TPM_RC_BAD_AUTH` and counts nothing: it says nothing
of the authorization value (the reference's `IncrementLockout`, where
`includeAuth` is clear). A policy session then needs a non-empty
entity policy (`TPM_RC_AUTH_UNAVAILABLE`, 0x12f), its digest equal to it
(`TPM_RC_POLICY_FAIL`, 0x99d for the first session), any recorded
command code equal to this command's (`TPM_RC_POLICY_CC`) and the PCR
update counter unchanged since `PolicyPCR` (`TPM_RC_PCR_CHANGED`),
all checked before the HMAC, so a policy failure costs no attempt. An
object without `userWithAuth` takes only a policy session; a password
or HMAC session answers `TPM_RC_AUTH_UNAVAILABLE`. A trial session
authorizes nothing (`TPM_RC_AUTH_TYPE`). A session with `decrypt`
set decrypts the command's first parameter, a TPM2B, with AES-128-CFB
under KDFa(sessionKey and authorization value, "CFB", nonceCaller,
nonceTPM); one with `encrypt` set encrypts the response's first
parameter likewise with the new nonceTPM first. Each needs a session
started with AES-128-CFB, a command whose parameter is a TPM2B, and at
most one session of each. The response gives each session a new
nonceTPM, echoes its attributes and gives an HMAC over rpHash (SHA-256
of the response code, the command code and the parameters as sent,
encrypted where they were), keyed as the command's was but with the
entity's authorization value after the command; an empty key gives an
empty HMAC. A session whose `continueSession` is
clear ends with a successful command; one kept starts its policy over.
A hierarchy whose enable is clear answers `TPM_RC_HIERARCHY` for its
handle. A PCR's authorization value is empty. As in the reference
implementation, every permanent handle but the lockout hierarchy is
exempt from dictionary-attack protection: a wrong owner, endorsement
or platform value answers `TPM_RC_BAD_AUTH` and counts nothing, and a
wrong lockout value answers `TPM_RC_AUTH_FAIL`. So does a wrong value
for an object with `noDA` set (`TPM_RC_BAD_AUTH`, 0x9a2).

**Dictionary attack.** The counter, its limit and the two recovery
times default to the reference implementation's 0, 3, 1000 and 1000
seconds. A failed authorization of a DA-protected entity, an object
without `noDA`, counts one failure and answers `TPM_RC_AUTH_FAIL`
(0x98e for the first session); at the limit the TPM is in lockout and
answers `TPM_RC_LOCKOUT` (0x921) for DA-protected entities before
checking anything. One failure heals each `recoveryTime` of TPM time
since the first failure counted or the last heal. A zero
`recoveryTime` turns the counter off: a failure still answers
`TPM_RC_AUTH_FAIL` but counts nothing, and a count already held clears
at the next command (the reference's `DASelfHeal`). TPM time runs only
while the TPM does: `Startup` restarts both the healing and the
lockout-recovery timer, as the reference's `DAStartup` does, so a
state restored under a clock far ahead of the one it was saved under
neither heals nor recovers early. A failed lockout
authorization answers `TPM_RC_LOCKOUT` to the next until
`lockoutRecovery` has passed since the failure or, after a power
cycle, since `Startup`; a zero `lockoutRecovery` waits for the next
`Startup`. As the reference implementation does with `USE_DA_USED`,
the first authorization check of a DA-protected entity in a power
cycle records that use in the persistent state, and only `Startup`
clears the record. `Startup` after a non-orderly shutdown with the
record set counts one failure, so a power cut cannot hide a failure
that had not reached the state; as in the reference's `DAStartup`, it
counts nothing when `recoveryTime` is zero or the counter is already
at its limit. libtpms is the reference implementation: the oracle
expectations of td-tpm, td-protector and td-secret were written against
it under swtpm, so those expectations carry over, with one exception.
A sealed object's private area is td-vtpm's own layout ("Objects"),
which derives its IV rather than storing one: 140 bytes for a tpm-pin
object where libtpms writes 158, and td-protector's oracle pins td-vtpm's
size. No oracle in the tree now runs against libtpms itself.

**Signatures.** `LoadExternal` takes an empty private area, a P-256
signing key's public area with its point, and `TPM_RH_NULL`; another
hierarchy answers `TPM_RC_HIERARCHY` for it (0x3c5), a key that does
not sign `TPM_RC_KEY` for the public area (0x2dc), and a point off the
curve `TPM_RC_ECC_POINT` for it (0x2e7), as libtpms's
`CryptValidateKeys` refuses it at load. `VerifySignature` takes a
32-byte digest and an ECDSA signature with SHA-256 by a loaded key
that signs, or answers `TPM_RC_ATTRIBUTES` for the handle (0x182); one
that does not verify answers `TPM_RC_SIGNATURE` for the signature
(0x2db). Its ticket is `TPM_ST_VERIFIED` with the key's hierarchy and,
for the null hierarchy, no digest; otherwise an HMAC-SHA256 over the
tag, the digest and the key's Name, keyed with the hierarchy's proof.
`Sign` signs a 32-byte digest with a loaded private key that signs (a
public-only one answers `TPM_RC_KEY`, 0x19c), under its ECDSA scheme
when the command names none (`TPM_RC_SCHEME`, 0x2d2, when the key has
none either), with RFC 6979's deterministic nonce (td-primitives'
`sign_digest`), so a digest always signs to the same two integers. Its
hash-check ticket must carry `TPM_ST_HASHCHECK` (`TPM_RC_TAG`, 0x3d7)
and a hierarchy; an unrestricted key needs no ticket, but one with a
digest must be the HMAC of the tag and the digest under that
hierarchy's proof (`TPM_RC_TICKET`, 0x3e1), as in libtpms. No command
here issues one.

**Contexts.** `Startup` draws a context key and restarts the context
sequence, so no saved context outlives a power cycle. KDFa keyed with
the context key over the context's hierarchy's proof gives a base key,
and KDFa over that, the sequence number, the saved handle and the
hierarchy gives each context's cipher key and IV ("CONTEXT") and HMAC
key ("INTEGRITY"). The proof makes `Clear` void owner and endorsement
contexts, as the reference's new `shProof` and `ehProof` do, and the
null hierarchy's changes at each TPM Reset. An object's context is its
hierarchy and saved handle 0x80000000 and a blob, an HMAC-SHA256 over
the AES-128-CFB-encrypted object; the object stays loaded. A session's
state stays in the TPM: `ContextSave` marks it saved under the
sequence number, and its blob is an HMAC over that number and its
handle in the null hierarchy, which a session context must name.
`ContextLoad` puts an object into a free slot under a new handle,
refusing a blob whose HMAC or contents do not verify, or whose
hierarchy differs from the object's, with `TPM_RC_INTEGRITY` (0x1df);
after that check a disabled hierarchy answers `TPM_RC_HIERARCHY` for
the context (0x1c5), in libtpms's order. It makes a saved session
loaded again at its own handle only for the sequence number it was
saved under, so a session context loads once; a fourth loaded object
or session answers `TPM_RC_OBJECT_MEMORY` or `TPM_RC_SESSION_MEMORY`.
A saved session can be flushed. A session not loaded, or ended by a
clear `continueSession`, answers `TPM_RC_REFERENCE_H0` (0x910) for
its handle. Neither command takes a TPM2B, so neither can have an
encrypting session, and a session that encrypts nothing is refused:
no session in their authorization area can be the one saved or
flushed.

**Lockout hierarchy.** The lockout authorization admits the
dictionary-attack commands and, with the platform's, `Clear` and
`ClearControl`. Its authPolicy, which `SetPrimaryPolicy` sets and
empties, admits a policy session instead; with no authPolicy a policy
session answers `TPM_RC_AUTH_UNAVAILABLE` (0x12f), and either refusal
costs the lockout authorization nothing. `Clear` answers
`TPM_RC_DISABLED` (0x120) while `disableClear` is set. Otherwise it
draws a new storage seed, so every storage key changes and nothing
sealed under the old one loads; draws new owner and endorsement
proofs, so no ticket of either hierarchy verifies, as the reference's
new `shProof` and `ehProof` do; empties the owner, endorsement and
lockout authorization values and the lockout authPolicy; ends a
disabled lockout authorization; restores the dictionary-attack
defaults with a zero count; sets `shEnable` and `ehEnable`; and
flushes the loaded objects of the storage and endorsement
hierarchies. The endorsement seed is kept. `ClearControl(NO)` under
the lockout authorization answers a bare `TPM_RC_AUTH_FAIL` (0x08e,
no session number) and counts nothing, as libtpms's `ClearControl`
does. `SetPrimaryPolicy` keeps only the lockout hierarchy's policy;
another hierarchy answers `TPM_RC_VALUE` for its handle (0x184) before
any authorization.
TPMA_PERMANENT reports `disableClear` beside the three
authorizations-set bits and `inLockout`.

**Primary keys.** A primary key is derived, not stored. Its private
scalar is the first KDFa(SHA-256) output, keyed with the hierarchy's
seed over the label "td-vtpm primary", the SHA-256 of the public
template and the sensitive-create area together, its authorization
value trimmed as the object keeps it, and a counter, that
lies in [1, n - 1]; its protection seed is KDFa over "td-vtpm storage"
and the same digest. The same template, unique field and
authorization, with or without trailing zeros, always give the same
key and Name, as TPM 2.0 Part 1
requires, a different unique field personalizes it, and a new
hierarchy seed changes every key in the hierarchy. It is not
byte-compatible with any other TPM's keys, which nothing in td needs.
The null hierarchy's seed changes at each TPM Reset.

**Capacity.** Commands and responses are at most 4096 bytes. Three
transient objects and three sessions are loaded at once, and eight
sessions are tracked, loaded or saved; another answers
`TPM_RC_OBJECT_MEMORY` or `TPM_RC_SESSION_MEMORY`.

## Tests

Each command has unit tests over exact bytes, including the response
codes td handles specially. The persistent state round-trips, and a
flipped bit, a short file, a newer version, version 1, a wrong magic
and an unknown enable bit are each refused. Resume, Restart and Reset
are tested for their PCRs, enables, null seed and `orderly` report.
td-tpm's `tests/session_vectors.txt`, from an independent Python model
of the TPM side, is replayed (`src/tests/vectors.rs`), after the few KDF
answers NIST and the TCG publish (td-tpm/DESIGN.md): the salt and both
sessionKeys, CFB both ways, and the trial policy digest are the
model's; `Unseal` in the salted policy session with the vector's
object and nonces answers the model's reply byte for byte; and
`Create` in the salted HMAC session decrypts the sensitive area and
answers with an HMAC the model's key verifies. HierarchyChangeAuth,
SetPrimaryPolicy, DictionaryAttackParameters,
DictionaryAttackLockReset and Clear, each the first command in the
vector's salted HMAC session on the lockout hierarchy, answer the
model's replies byte for byte, the first keyed with the new value and
Clear's with the empty one it leaves.

`src/tests/execute.rs` drives every object, session, policy and
dictionary-attack command through `execute` with a client
(`src/tests/client.rs`) written from Part 1 over td-primitives rather
than td-vtpm's session code, which checks every response HMAC it
receives. It holds: primaries are deterministic and ignore trailing
zeros in their authorization value; `Create`, `Load`, `Unseal` and
`FlushContext` round-trip, and a flushed handle answers
`TPM_RC_REFERENCE_H0`; a changed private area and another parent each
answer 0x1df; a fourth object and a fourth session answer
`TPM_RC_OBJECT_MEMORY` and `TPM_RC_SESSION_MEMORY`; an ECDH-salted
HMAC session authorizes and encrypts the reply; the counter counts
(0x98e), locks out (0x921), exempts noDA objects and hierarchies
(0x9a2) and heals; a zero `recoveryTime` counts nothing; lockout
survives `reset` and `restore` under a far later clock; a policy
session answers 0x12f, 0x99d, `TPM_RC_POLICY_CC` and
`TPM_RC_PCR_CHANGED` where each applies and authorizes when its
`PolicyPCR` and `PolicyCommandCode` hold; a policy without
`PolicyAuthValue` fails uncounted and with it a wrong value counts;
the first session's HMAC needs the separate decrypt and encrypt
sessions' nonces; audit bits and idle extra sessions are refused; with
an empty key and value an empty HMAC gets an empty one back and the
empty key's HMAC gets that key's back; disabling a hierarchy flushes
its objects; and `GetCapability` reports loaded handles and counts.

`src/tests/lockout.rs` holds the lockout hierarchy the same way:
`ClearControl(YES)` makes `Clear` answer 0x120, the lockout
authorization cannot undo it (0x08e) and the platform's can, and a
value other than YES or NO answers 0x1c4; `Clear` empties the values
and the lockout policy, restores the DA defaults, flushes owner and
endorsement objects but not the platform's, and voids endorsement
tickets though the endorsement primary comes back the same; a platform
`Clear` ends a disabled lockout authorization; a lockout policy
answers 0x12f until set and then admits a policy session, whose
restarted policy answers 0x99d; `SetPrimaryPolicy` refuses another
hierarchy (0x184), a wrong size (0x1d5) and another hash (0x2c3); and
`DictionaryAttackParameters` keeps the count, which
`DictionaryAttackLockReset` clears.

A null-hierarchy signer's `Sign` output verifies and repeats for the
same digest, and its public area through `LoadExternal` verifies that
signature and refuses a changed one (`src/tests/signatures.rs`).
Through the client, `Sign` refuses a key with no scheme under
`TPM_ALG_NULL` (0x2d2), a wrong ticket tag (0x3d7), a ticket naming no
hierarchy (0x3c4), a forged ticket digest (0x3e1) and a public-only
key (0x19c), and accepts a ticket the null proof keyed;
`LoadExternal` refuses another hierarchy (0x3c5), a storage key
(0x2dc) and a point off the curve (0x2e7); and `VerifySignature` by a
storage key answers 0x182.

Objects and policy sessions swap out and back as the resource manager
swaps them, a context loads once, a changed blob is refused, and
nothing saved survives a new `Startup` (`src/tests/contexts.rs`).
Through the client: an ended session has no context (0x910); an
ECDH-salted HMAC session swaps out, answers 0x918 while saved, and
works again once loaded; loads answer 0x902 and 0x903 when full; a
changed sequence, handle or hierarchy answers 0x1df, and a handle that
is neither 0x1cb; an object sealed under another hierarchy's keys
answers 0x1df; `Startup` draws a new context key, shown with an owner
object whose proof survives it; `Clear` voids owner and endorsement
contexts but not a null one; and a disabled hierarchy answers 0x1c5.

td-tpm's twelve oracle tests run against this TPM in process through
td-tpm's client with every `cargo test` there.
