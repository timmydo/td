# td-tpm: the shared TPM 2.0 client

td-tpm is td's shared TPM 2.0 client. AGENTS.md principle 2 puts code
two crates need in one sibling crate, so td-secret's credential stores
and td-protector, the disk protector of `td-install/ENCRYPTION.md`,
run over this crate instead of each carrying a copy.
td-boot's selector PCR 11 measurement reads, extends and reads back
through `read_pcr` and `extend_pcr`; the client's unit tests and
td-boot's pin those exact command bytes. It is pure `std`, depends on
one sibling crate, `td-fido = { path = "../td-fido" }`, for the P-256,
AES and HMAC-SHA256 of its salted sessions, compiles the engine's
SHA-256 as shared source, and forbids `unsafe`; it adds no syscall
surface to `UNSAFE.md`. The device is opened through safe file I/O.

## API boundary

The crate owns the protocol and nothing a consumer persists or decides:

- **Transport.** `Transport` exchanges one complete command for one
  reply. `Device` opens `/dev/tpmrm0` without following links and
  refuses anything but a character device; the kernel resource manager
  owns the connection lifetime. `Device::open_io` is the same open
  keeping the OS error kind, which td-boot reports. Tests substitute
  scripted transports.
- **Commands.** `Client::call` marshals one command with at most one
  session: an empty password session or a policy session with a fresh
  32-byte caller nonce from `/dev/urandom`. A command in a salted
  session takes its own path ("Salted and PIN-authorized sessions"). A
  command is sized and checked against `MAX_PACKET` before its
  parameters are copied. Buffers
  that carry secrets (the sealed sensitive area, the Create parameters,
  `call`'s command and reply buffers, and the Unseal reply parameters)
  are allocated once at their final size, so no reallocation leaves a
  copy, and are zeroed on every return path with `zero`, which keeps the
  stores observable through `black_box` so they are not elided before
  the buffer is freed. This is best effort in safe Rust. The payload
  `unseal_object` returns is the caller's to zero. `zero` is public, as
  is `equal`, which compares two fixed-length secrets with no early exit
  at the first difference (best effort, as `zero` is), so td-boot,
  td-protector and td-secret share one copy of what they use. A refused
  command is
  an error naming its code and response code; there is no retry or
  fallback.
- **Handles.** Returned handles are owned by the client until `flush`,
  until Unseal consumes a policy session, or until drop, which flushes
  every handle still owned. A flush the TPM does not confirm leaves the
  handle owned, so drop tries again.
- **Storage primary.** `storage_primary` creates the deterministic ECC
  P-256 restricted decryption primary under an empty-authorization owner
  hierarchy, optionally personalized by a 32-byte `unique.x`. The
  returned template, point extents, creation ticket and Name are
  checked. `bound_storage_primary` retires the unpersonalized primary
  and refuses a personalized one with the same Name.
- **PCR policy.** `PcrSelection` is one SHA-256 bank selecting one to
  eight of PCRs 0 through 15, marshaled as TPML_PCR_SELECTION with a
  three-byte bitmap. That range, with at most eight selected, is the
  client's bound on the selection it marshals and the PCR_Read reply it
  accepts; which PCRs to use remains consumer policy. `policy_digest` is
  PolicyPCR over the selection and composite digest, then
  PolicyCommandCode(Unseal), from the zero digest. `policy_session`
  builds that policy in a trial or real session and refuses a TPM
  PolicyGetDigest that differs from the local digest.
- **Seal and unseal.** `seal_object` creates a keyed-hash object with
  `SEALED_ATTRIBUTES` (fixedTPM, fixedParent, adminWithPolicy, noDA;
  userWithAuth clear), the policy digest as its sole authorization, and
  a 1 to 128-byte payload. The caller's payload buffer is zeroed as soon
  as it is marshaled. `unseal_object` validates the stored public area's
  format, loads the object under the same primary, checks its Name,
  unseals in a real policy session and returns the payload for the
  caller to zero. Whether the object's authPolicy is the session's
  policy is the TPM's to answer (Unseal's `TPM_RC_POLICY_FAIL`), not a
  local check, so that its `UnsealError` can carry, as a `Refusal`, the
  command and response code of the TPM refusal that ended the unseal,
  when one did; a consumer types its refusals from that
  (td-protector/DESIGN.md "Unseal outcomes").
  `load_and_flush` loads a public and private pair under that primary,
  checks the Name and flushes the object and the primary, so the TPM
  verifies the private area without an unseal; the public area's format
  is the caller's to check. `load` is its Load alone, under a parent
  the caller created, the handle owned until `flush` or drop, for a
  caller that must tell which command failed: td-protector's chain
  check (td-protector/DESIGN.md "PIN and tpm-pin policy").
  `last_refusal` is the `Refusal` of the last command the client sent
  if the TPM refused it, and `None` after a command it answered, a
  transport error or a malformed reply; every command, a flush included,
  resets it, so a caller reads it straight after the failed call.
- **PCR read and extend.** `read_pcrs` returns the selected values in
  ascending order after checking the bank, bitmap and count; it does not
  judge the values. `read_pcr` reads one. `read_pcrs_typed` and
  `read_pcr_typed` return a `PcrReadError` that separates
  `NoSha256Bank`, the answer of a TPM with no SHA-256 bank allocated
  (the selection returned with no PCR selected, as the reference
  implementation filters an unallocated bank, or no selection, and no
  values), from every other failure. `extend_pcr` extends one with
  a SHA-256 event digest and accepts only the exact empty
  password-session reply. Both take a `u8` index and refuse one outside
  the `PcrSelection` range.

## Salted and PIN-authorized sessions

These serve `td-install/ENCRYPTION.md`'s tpm-pin protector ("PIN and
dictionary-attack policy" there); nothing in production calls them
before the protected tier's activation. They are bytes over the same
safe file I/O, `session.rs` and `auth.rs`; TPM 2.0 Part 1 specifies
each derivation.

- **Salted sessions.** A session is salted to the unpersonalized
  storage primary: td-tpm draws an ephemeral P-256 scalar from
  `/dev/random`, which blocks until the kernel's generator is
  initialized, as early boot needs (the scalar hides the salt, so unlike
  a nonce it is a secret), and sends its public point as
  TPM2_StartAuthSession's `encryptedSalt`, with the primary as tpmKey
  and `TPM_RH_NULL` as bind. The salt is KDFe with SHA-256 over Z, the
  x-coordinate of the ECDH point td-fido's `SecretScalar::agree`
  computes, the label `SECRET` with its zero octet, the ephemeral x as
  PartyUInfo and the primary's x, as CreatePrimary's checked outPublic
  returned it, as PartyVInfo. The session key is KDFa (HMAC-SHA256) over
  the salt with `ATH`, nonceTPM then nonceCaller. The session's
  symmetric definition is AES-128 in CFB mode and its hash SHA-256;
  td-fido's `fido_aes` carries AES-128 and CFB beside its AES-256-CBC.
  A started session's handle must be the class its kind takes, 2 for
  an HMAC session and 3 for a policy or trial session; another is
  refused and stays owned for drop's flush.
- **Session commands.** A command in a salted session carries one
  authorization: a fresh 32-byte nonceCaller from `/dev/urandom`, the
  attributes, and the HMAC, HMAC-SHA256 keyed with the session key
  followed by the authValue with its trailing zero octets removed
  (`trim_auth`, as the TPM stores an authValue), over cpHash (the
  command code, the handles' Names, and the parameter area as sent),
  nonceCaller, nonceTPM and the attributes. With `decrypt` the data of
  the first command parameter, a TPM2B, is encrypted with AES-128-CFB
  under the key and IV KDFa derives from that same session value with
  `CFB`, nonceCaller then nonceTPM; with `encrypt` the first response
  parameter's, nonceTPM then nonceCaller. The reply's HMAC, over rpHash
  (success, the command code and the parameter area as received), the
  new nonceTPM, nonceCaller and the echoed attributes, is compared with
  `equal` before anything in the reply is trusted or decrypted, and the
  new nonceTPM replaces the old. Every session command td sends clears
  continueSession, so the TPM ends the session with the command; td
  stops owning it only once a success reply has verified, so a refused,
  malformed or unverified reply leaves it owned for drop's flush. The session key,
  salt and derived keys are zeroed on drop or once used; the authValue
  stays the caller's to zero, borrowed for the command.
- **PolicyAuthValue.** `auth_policy_digest` and `PcrPolicy::auth_digest`
  are PolicyPCR, then PolicyAuthValue, then PolicyCommandCode(Unseal),
  from the zero digest: the tpm-pin policy. `policy_digest` is
  unchanged. The device-only PIN profile extends the zero digest with
  PolicyAuthValue and PolicyCommandCode(Unseal). Its fixedTPM, fixedParent
  object counts wrong PINs against the TPM's lockout hierarchy. The caller
  supplies a primary Name from trusted lockout provisioning and checks
  the lockout parameters. An unprovisioned hierarchy gives no guess bound. Its PIN remains valid across boot measurements.
  `seal_device_pin` and `unseal_device_pin` select this profile explicitly.
  Unseal checks the public object's attributes and policy before using the
  PIN, and checks the original primary Name before starting a salted session.
- **Sealing with an authValue.** `seal_with_auth` seals a 1 to 128-byte
  payload under `auth_digest` beneath the unpersonalized storage
  primary, with an authValue of at most 32 bytes (`MAX_AUTH_VALUE`, the
  nameAlg's digest size) that is not empty once trimmed, trimmed, as
  TPM2B_SENSITIVE_CREATE's userAuth, and the consumer's attributes,
  `SEALED_ATTRIBUTES` or `DA_SEALED_ATTRIBUTES` (noDA clear, so a wrong
  authValue counts against the TPM's lockout). Anything else is
  refused, and the payload zeroed, before any TPM I/O. A trial session
  first checks the TPM's own PolicyGetDigest. It creates the primary
  and, given the Name a consumer recorded (`expected_primary`, which a
  re-seal under an existing token passes), refuses another before any
  session is salted to it, so a primary that appeared after enrollment
  never receives the new authValue and payload to test PINs against
  offline; a first seal passes none and records the Name returned. The
  Create runs in an HMAC session salted to the primary, authorizing the
  primary (whose authValue is empty) with `decrypt`, so the authValue
  and payload cross the bus encrypted; the
  payload buffer is zeroed as it is marshaled, as `seal_object` does. It
  returns the sealed pair and the primary's Name, `AuthSealed`, for the
  consumer to record. The authValue path is its own method rather than a
  new `seal_object` signature, so the PCR-only path and its consumers
  are unchanged.
- **Unsealing with an authValue.** `unseal_with_auth` takes the policy,
  the recorded primary Name, the authValue and the pair. Before any I/O
  it refuses an authValue over 32 bytes or empty once trimmed, and a
  public area outside the
  two sealed formats (`validate_auth_sealed_public` checks one against a
  policy for a consumer). It creates the primary and refuses one whose
  Name is not the recorded one before Load, so no authValue is ever used
  under another primary; loads the object; starts a policy session
  salted to the primary; runs PolicyPCR, PolicyAuthValue and
  PolicyCommandCode(Unseal), checked against PolicyGetDigest; and sends
  Unseal with `encrypt` alone, since Unseal has no command parameter, so
  the payload crosses the bus encrypted. The caller zeroes the payload.
- **Typed authorization refusals.** `Refusal::authorization` and
  `UnsealError::authorization` name `TPM_RC_AUTH_FAIL` on session 1
  (`RC_AUTH_FAIL`, 0x98e; td sends one session), a wrong authValue the
  TPM counted, as `AuthRefusal::AuthFail`, and `TPM_RC_LOCKOUT`
  (`RC_LOCKOUT`, 0x921) as `AuthRefusal::Lockout`. Every other code is
  none, `TPM_RC_BAD_AUTH` (0x9a2) included, which a noDA object's wrong
  authValue returns uncounted. The TPM compares a policy session's
  digest with the object's authPolicy before it checks the HMAC, so a
  session that reaches Unseal over another chain is `TPM_RC_POLICY_FAIL`
  (0x99d) and costs no attempt. An error response carries no session
  HMAC, so an interposer can forge either kind: a typed refusal is
  grounds to stop, never proof the PIN was wrong or the TPM locked.
- **Dictionary-attack state.** `dictionary_attack` reads
  TPM2_GetCapability of `TPM_CAP_TPM_PROPERTIES` twice, for
  `TPM_PT_PERMANENT` alone and for the four from
  `TPM_PT_LOCKOUT_COUNTER` (`TPM_PT_MAX_AUTH_FAIL`,
  `TPM_PT_LOCKOUT_INTERVAL`, `TPM_PT_LOCKOUT_RECOVERY`), each reply
  holding exactly the properties asked for, in order, whatever its
  moreData; it returns TPMA_PERMANENT's lockoutAuthSet and inLockout and
  the four values. It needs no authorization, and its replies carry no
  HMAC: what it reports can deny service or mislead a display, never
  prove the TPM's state.

## Lockout hierarchy

`td-install/ENCRYPTION.md`'s lockout commands ("Lockout" there),
`lockout.rs`: library code nothing in production calls before the
protected tier's activation, bytes over the same safe file I/O in the
sessions above. Which values, Names and sequences they serve is
td-protector's (take, proof, reset and clear, td-protector/DESIGN.md
"Protected roles").

- **The authorization.** `LockoutAuth` holds 32 bytes in one heap
  allocation, zeroed on drop and never printed. `generate` reads them
  from `/dev/random`, as the salted session's scalar is read;
  `from_bytes` takes a value a consumer decrypted, copying it and
  zeroing the caller's array, refused or not; `bytes` lends it to the
  lockout token's encryption. One empty once trimmed is refused, since
  the hierarchy would then be authorized by nothing.
- **Commands.** Each takes the storage primary's Name the consumer
  recorded, creates the unpersonalized primary and refuses another Name
  (`LockoutError::OtherPrimary`) before any session is salted to it, so
  no new authorization crosses to a primary td did not record; then sends
  one command authorizing `TPM_RH_LOCKOUT` (whose Name is its handle) in
  an HMAC session salted to that primary, keyed with the lockout
  authorization. `take_lockout` first reads `dictionary_attack` and,
  with lockoutAuthSet set, is `LockoutError::AlreadySet`, sending nothing
  to the lockout hierarchy, so a take never guesses; otherwise it sends
  TPM2_HierarchyChangeAuth from the empty authorization with `decrypt`,
  so the new value, trimmed as the TPM stores it, crosses the bus
  encrypted, and then `clear_lockout_policy` under the new value. The
  take is complete only when both succeed. HierarchyChangeAuth changes
  the authValue alone: a lockoutPolicy another system set beside an
  empty lockoutAuth would still authorize LockReset, the parameters and
  Clear by a policy session, without the value td holds.
  `clear_lockout_policy` sends TPM2_SetPrimaryPolicy of `TPM_RH_LOCKOUT`
  with an empty authPolicy and `TPM_ALG_NULL`, after which only the
  authorization does; it is idempotent, and td's proof sends it again,
  so a take interrupted between its two commands is repaired by the
  next proof. td does not read `TPM_CAP_AUTH_POLICIES` to decide: that
  read is unauthenticated, and emptying the policy under the
  authorization, its reply verified, costs one command.
  `set_dictionary_attack` sends TPM2_DictionaryAttackParameters with a
  `DaParameters` (newMaxTries, newRecoveryTime, lockoutRecovery, which
  the consumer chooses), `reset_lockout` TPM2_DictionaryAttackLockReset
  and `clear` TPM2_Clear, each under a `LockoutAuth` and with no
  parameter to encrypt. The TPM keys a reply's HMAC with the
  authorization the hierarchy holds once the command has run, so
  HierarchyChangeAuth's reply verifies under the new value and Clear's
  under the empty one; td-tpm's session vectors fix both replies byte
  for byte from an independent Python model, and td-vtpm answers them.
  After each command every handle it left owned is flushed, best
  effort: the primary, a session the TPM did not end, and a session
  whose StartAuthSession reply was refused after the TPM had started
  it. A successful Clear flushed the primary itself.
- **Refusals.** A refusal of the lockout command itself with
  `TPM_RC_AUTH_FAIL` or `TPM_RC_LOCKOUT` is
  `LockoutError::Authorization` with the command and its `AuthRefusal`:
  a wrong value, after which the TPM refuses the lockout authorization
  until lockoutRecovery has passed (zero: until the TPM's next reset),
  and that refusal. Nothing is retried: one call sends one command, so
  one wrong value costs the hierarchy's one attempt and no more. The
  same codes from another command, such as CreatePrimary under an owner
  authorization another system set, are `LockoutError::Failed` with
  that refusal, as is every other failure but one: Clear refused with
  `TPM_RC_DISABLED` (0x120), which TPM2_ClearControl causes and only the
  platform hierarchy or firmware undoes, is `LockoutError::ClearDisabled`,
  so a clear screen can name the reason. As with Unseal's, an error
  response carries no HMAC: a typed refusal is grounds to stop, never
  proof, and lockoutAuthSet is read without authorization.

## Planned: protected-tier commands

Nothing here is current. `td-install/ENCRYPTION.md`'s firmware
authentication ("Firmware authentication") adds, still as bytes over
the same safe file I/O, in the sessions above, and
with no syscall surface:

- **Signing keys.** Creating an RSA-2048 signing key under the
  storage primary with a policy and an authValue, transient or kept by
  the caller; TPM2_Sign with RSASSA over a caller's SHA-256 digest;
  PolicyOR; and TPM2_ObjectChangeAuth, which returns a new private area
  under a new authValue.

Which PCRs, PINs, parameters, Names and keys these serve stays the
consumer's.

## What belongs to consumers

Envelope formats, what a payload contains, which PCRs a policy selects,
whether an unmeasured or nonzero PCR is acceptable, the order of release
and capping steps, and every recovery decision belong to the consumer
and its normative document. td-secret's `TDTPM001` and `TDBOUND1`
envelopes, its owner-UID payload prefix and its all-zero PCR refusal are
specified in `td-secret/DESIGN.md`; the disk protector's policies,
secret and PCR 12 cap in `td-protector/DESIGN.md`, and its tokens and
recovery flow in `td-install/ENCRYPTION.md`.

One consumer policy lives here by exception: `device_pin`, td's shared
device-PIN admission, which both consumers must apply identically and
none may own alone. It holds the dictionary-attack parameters td sets
(`DA_PARAMETERS`, 32 tries, 600 s, 86400 s) and
`DictionaryAttack::holds_td_policy`, which refuses a TPM whose lockout
auth is unset, which is in lockout or out of tries, or whose limits are
weaker; the admitted storage primary at
`/run/td-admit/td-passkey-primary`, read without following links as
root's private, single-link, exactly 34-byte SHA-256 Name, its errors
typed and carrying no I/O detail; and the 6–63 byte printable PIN codec
whose authValue is HMAC-SHA256 over a caller's domain, a zero byte and
the PIN, keyed by a 32-byte salt. td-protector applies it to the volume
PIN in its domain `td/disk-protector/pin/v1`, and td-secret to a notebook key
of this computer's TPM in `td-secret/portable/tpm-pin/v1`
(td-install/ENCRYPTION.md, "Passkey storage primary"); both share
the TPM's one counter. The PIN and authValue are zeroed on drop. The
admission's open pins O_NOFOLLOW per architecture, as td-fs does, and
fails to compile elsewhere; it then requires a regular file by its
descriptor's metadata. Unlike td-fs's `open_real_file`, it does not pin
the inode between a path check and the open: the open itself refuses a
link, and root alone writes the directory. The `OTHER_PRIMARY` and
`CHANGED_POLICY` messages are public so a consumer can tell them from a
TPM that could not be reached.

The sessions of `seal_object`, `unseal_object` and `load_and_flush`
are neither salted nor parameter-encrypted: physical TPM-bus
interposition is outside every current consumer's boundary. The
protected tier's PIN path salts its sessions (above, and
`td-install/ENCRYPTION.md`, "PIN and dictionary-attack policy").

## Bounds

Commands and replies are at most 4096 bytes (`MAX_PACKET`); a reply's
size field must equal its length. Every reply field is read through a
bounded reader that refuses truncation and trailing bytes. Sealed
payloads hold 1 to 128 bytes, TPM2B_SENSITIVE_DATA's guaranteed
capacity. Production code returns errors; it does not panic.

## Evidence

Unit tests pin the policy digest literal, selection marshalling, the
single-PCR read and extend command bytes, malformed and refused replies,
an absent SHA-256 bank typed apart from another bank or a malformed reply,
handle ownership across failed flushes, primary personalization,
payload and public-area bounds before any TPM I/O, and, against a
scripted TPM that evaluates the policy itself, seal then unseal through
the public API (including a policy over a PCR value supplied by the
caller rather than read), an Unseal refused for a mismatched session
policy, `unseal_object`'s refusal carried for PolicyPCR, Unseal and
Load, none for a public area outside the format (refused before any
I/O) or a transport error, `load_and_flush` leaving no handle and
refusing a private area the TPM will not load, `load` owning its handle
and `last_refusal` naming a refused Load until the next command and
nothing after a transport error, and extend then read. td-secret's tests pin
the complete seal and unseal command stream against a scripted TPM and
its persisted envelope bytes, and its in-process td-vtpm and td-vmm guest
oracles exercise this client against a TPM.

The salted and PIN-authorized sessions' unit tests pin, against
independent vectors (`tests/session_vectors.txt`, printed by
`tests/session_vectors.py`, a stdlib-only host fixture tool with integer
P-256 and a table-free AES-128 it checks against FIPS 197 and SP 800-38A
before printing), the salted session's ECDH point, KDFe salt, session
key and StartAuthSession bytes for an HMAC and a policy session;
AES-128-CFB parameter encryption both ways, each with its own KDFa key;
the whole Create command in the salted HMAC session, its sensitive area
encrypted, and its reply; the whole Unseal command with the authValue
and its encrypted reply, a reply changed at any byte, under another
authValue or with other attributes refused; the PolicyAuthValue digest
literal and command bytes; authValue trimming; GetCapability's two
commands and its exact-properties check; and, against a scripted TPM,
the typed `TPM_RC_AUTH_FAIL` and `TPM_RC_LOCKOUT` replies at Unseal,
another primary's Name refused before Load at unseal and before any
salted session at seal, an authValue empty once trimmed refused before
I/O, each session kind's handle class, and a session left owned after a
forged or malformed success reply. td-fido's tests pin AES-128
against FIPS 197 and CFB against SP 800-38A.

Where a published answer exists, `tests/published_vectors.txt` holds it,
and td-vtpm's tests read the same rows. KDFe is SP 800-56C's one-step
SHA-256 KDF with the label, a zero octet and the two parties' values as
its FixedInfo. Three rows of NIST's CAVP file `KASTestVectorsECC2014.zip`
(SHA-256
`293f25702327dedec32205612ee4000ae5f404f9de645564e8d3ed9ebf64dfaf`), whose
FixedInfo has a zero octet to split at, hold the P-256 ECDH and the first
128 bits of the KDF. KDFa has the TCG reference code's one self-test
answer, of 160 bits. No published vector is known for a salted session, a
session HMAC, cpHash and rpHash, or parameter encryption under a KDFa key:
for those the evidence is the Python model above.

The lockout commands' unit tests pin, against the session vectors, the
whole TPM2_HierarchyChangeAuth command with its newAuth encrypted (the
new value absent from it), TPM2_SetPrimaryPolicy with the empty
authPolicy and `TPM_ALG_NULL`, TPM2_DictionaryAttackParameters with
td's three values, TPM2_DictionaryAttackLockReset and TPM2_Clear, each
reply verifying under the authorization the hierarchy then holds and
refused under the one before or another; `LockoutAuth`'s refusal of an
empty value and zeroing of its source; and, against a scripted TPM,
`AlreadySet` sending only GetCapability, a refused change sending no
SetPrimaryPolicy, another primary's Name refused with no session
started, each command's `TPM_RC_AUTH_FAIL` and `TPM_RC_LOCKOUT` typed
after exactly one attempt with every handle flushed, another code
untyped, a well-formed success whose HMAC does not verify untyped with
its session and primary flushed, Clear's `TPM_RC_DISABLED` typed and
another command's not, and an authorization code from a command before
the lockout one not typed as the lockout's.

Oracles against td's own TPM, td-vtpm, run in process through the
client's `Transport` with every `cargo test` (`src/tests/emulator.rs`;
td-vtpm is a dev-dependency), over td-vtpm's host simulator
(td-vtpm/DESIGN.md, "On the host"). Each starts a newly manufactured
TPM, so no two share one; a restart is an orderly Shutdown, the TPM
rebuilt from its saved state, and Startup; the host's entropy and a
clock the test advances drive it, so the lockout tests pass time
without waiting.
td-secret's recipe, which compiles these tests with rustc and stages
no td-vtpm, leaves the module out with `--cfg td_tpm_no_vtpm`.

What these oracles show is that td-tpm agrees with td-vtpm. That is
evidence about a real TPM only as far as td-vtpm is faithful to one:
td-vtpm follows the reference implementation, libtpms, wherever td
relies on a behaviour (td-vtpm/DESIGN.md says where and how); and the
session formulas and five replies match an independent Python model
byte for byte (`tests/session_vectors.txt`). td-protector's and
td-secret's oracles run against td-vtpm the same way, and td-secret's
guests run against it under td-vmm.

td-tpm's oracles seal and unseal with the right PIN in a salted
session; refuse a wrong PIN with 0x98e and raise the counter, which an
orderly restart keeps, while a noDA object's wrong PIN is 0x9a2 and
uncounted; lock out after 32 wrong PINs with 0x921, refusing the right
PIN too, a lockout that outlasts a restart until `reset_lockout` under
the lockout authorization ends it and the right PIN unseals; refuse a
changed PCR 4 and a closed PCR 12 at PolicyPCR and, in a session over
the PCRs as they read, at Unseal's policy check, without the counter
moving; refuse a fresh TPM state at Load; refuse another primary's Name before Load; re-seal under
the recorded primary's Name; and refuse, under a fresh TPM, a re-seal
recording the first TPM's primary before its Create is sent. For the
lockout hierarchy they take it from the empty authorization, refuse a
take under another primary's Name with nothing sent and a second take
with only GetCapability sent, and keep the authorization and the
parameters across a restart; set td's parameters and others, read back
by `dictionary_attack` and taking effect at the PIN; refuse a wrong
value at LockReset and at DictionaryAttackParameters with 0x98e, then
the right one with 0x921 until a lockoutRecovery of four seconds has
passed to the millisecond, the PIN counter untouched, and accept it at
its end; take a TPM
whose lockoutPolicy another system set beside the empty lockoutAuth
(the zero digest, set by a raw TPM2_SetPrimaryPolicy that stands for
that system), after which a policy session that LockReset and the
parameters accepted before is refused with `TPM_RC_AUTH_UNAVAILABLE`
(0x12f); repair a take stopped after its HierarchyChangeAuth, the
foreign policy still authorizing until `clear_lockout_policy`; and
clear the TPM, emptying the lockout authorization and changing the
primary, so the old object no longer loads and the TPM can be taken
again, and once TPM2_ClearControl has disabled Clear, refuse it as
`ClearDisabled`. Every command td sends to the lockout hierarchy in
them goes through the client; only the foreign policy and the policy
sessions that use it, and ClearControl, are the test's own.
