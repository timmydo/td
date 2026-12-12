# td-vtpm: td's own TPM 2.0

td-vtpm is td's own software TPM 2.0. It is to replace swtpm, which
td cannot build: swtpm and libtpms need OpenSSL, GLib, json-glib and
GnuTLS, none of which td builds, so every swtpm test runs on a host
tool from outside td's graph. Today td-vtpm implements the commands
firmware and a guest kernel send at boot (below), and td-vmm presents
it to UEFI guests (`td-vmm/DESIGN.md`, "UEFI boot"). td's TPM tests
running against it, in process and in guests, in place of swtpm,
follow once its objects and sessions exist. It implements only the
part of TPM 2.0 (TCG TPM 2.0 Library, Parts 1 to 3) that td, its
firmware and its kernel use, and answers anything else as
unimplemented.

It is `std`, because td-primitives, its cryptography, is; it forbids
`unsafe` and adds no syscall surface to `UNSAFE.md`. Its one
dependency is `td-primitives = { path = "../td-primitives" }`: SHA-256,
HMAC-SHA256, P-256 and AES-128-CFB. It allocates nothing: a `Tpm`
holds fixed arrays, and a caller supplies every buffer it writes.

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

## Persistent state

`save` writes, in order: the magic `TDVTPM`, a 16-bit format version
(1), the 16-bit length of the body, the body, and SHA-256 over
everything before it. `restore` refuses a wrong magic, an unknown
version, a length that disagrees with the input, a body that does not
parse exactly, or a digest that does not match, so a torn or
corrupted file is refused rather than half-read. The caller makes
writes atomic (td-vmm writes a temporary file, syncs it and renames
it over the old one); the digest guards what reaches the disk anyway.
There is one version. A later field is a new version, and `restore`
refuses an older one rather than migrating it: the state is a test
or VM fixture, and a caller that changes versions starts a fresh TPM.

The body holds the three primary seeds, the owner, endorsement and
lockout authorization values, the dictionary-attack counter and
parameters, whether a failed lockout authorization has disabled the
next, whether the last shutdown was orderly, whether a DA-protected
entity was authorized since `Startup`, and what an orderly
`Shutdown(STATE)` saved: the PCR values a Resume keeps, the PCR
update counter, the platform authorization, the `shEnable`,
`ehEnable` and `phEnableNV` enables, and the null seed. `restore`
refuses an enable bit outside those four.

## Commands

| Code | Command | Notes |
|---|---|---|
| 0x144 | Startup | `CLEAR` or `STATE`; nothing else runs before it |
| 0x145 | Shutdown | `CLEAR` or `STATE`; marks the shutdown orderly |
| 0x143 | SelfTest | Always passes |
| 0x142 | IncrementalSelfTest | Nothing left to test |
| 0x17c | GetTestResult | Empty data, success |
| 0x17b | GetRandom | Up to 32 bytes from the caller's entropy |
| 0x17a | GetCapability | Algorithms, handles, commands, PCR banks, properties, ECC curves |
| 0x17e | PCR_Read | SHA-256 bank only, at most 8 digests a response |
| 0x182 | PCR_Extend | SHA-256 digests; others refused |
| 0x121 | HierarchyControl | Platform authorization sets or clears any enable; setting `phEnable`, already set, changes nothing. Owner authorization only clears `shEnable`, endorsement authorization only clears `ehEnable`; anything else answers `TPM_RC_AUTH_TYPE` |
| 0x129 | HierarchyChangeAuth | At most 32 bytes, trailing zeros removed |

This is the set firmware and a Linux kernel without
`CONFIG_TCG_TPM2_HMAC` issue at boot, and that td-boot's PCR 11 and
td-protector's PCR 12 extensions need. Only the password session
authorizes them. The commands below, with HMAC, policy and trial
sessions, are the rest of td's use (td-tpm, td-protector and td-secret,
and the FIDO guest tests' signer). They are specified here and not yet
implemented; until each is, it answers like any unknown command:

| Code | Command | td's use |
|---|---|---|
| 0x131 | CreatePrimary | ECC P-256 restricted decryption storage key in the owner hierarchy; an ECC signing key in the null or owner hierarchy for the FIDO guest tests |
| 0x153 | Create | Keyed-hash sealed objects of 1 to 128 bytes |
| 0x157 | Load | |
| 0x15e | Unseal | |
| 0x167 | LoadExternal | ECC P-256 ECDSA public key in the null hierarchy |
| 0x177 | VerifySignature | ECDSA with SHA-256 |
| 0x15d | Sign | ECDSA with SHA-256, for the FIDO guest tests |
| 0x173 | ReadPublic | |
| 0x176 | StartAuthSession | HMAC, policy and trial sessions, unbound, unsalted or salted by ECDH on a storage key, AES-128-CFB parameter encryption |
| 0x17f | PolicyPCR | |
| 0x16b | PolicyAuthValue | |
| 0x16c | PolicyCommandCode | |
| 0x189 | PolicyGetDigest | |
| 0x165 | FlushContext | |
| 0x162, 0x161 | ContextSave, ContextLoad | The kernel's resource manager swaps every object and session through these |
| 0x12e | SetPrimaryPolicy | |
| 0x13a | DictionaryAttackParameters | |
| 0x139 | DictionaryAttackLockReset | |
| 0x126 | Clear | |
| 0x127 | ClearControl | |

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
`orderly` reports how the previous power cycle ended.

**PCRs.** There is one bank, SHA-256, with 24 PCRs. Their localities
follow the PC Client Platform TPM Profile: PCRs 0 to 16 and 23 extend
from any locality, 17 to 19 from localities 2 to 4, 20 from 1 to 4,
and 21 and 22 from 2. At a reset PCRs 0 to 16 and 23 are
zero and 17 to 22 are all ones. A resume keeps PCRs 0 to 15. Every
extend advances the update counter. A selection, or an extend's digest
list, holds at most one entry, as there is one bank, and names SHA-256;
another hash answers `TPM_RC_HASH`.

**Authorization.** A command's authorized handles take sessions in
order. The password session (`TPM_RS_PW`) carries an empty nonce, any
attributes and the authorization value itself, which is compared after
removing trailing zeros; its response is an empty nonce, attributes
0x01 and an empty HMAC. A hierarchy whose enable is clear answers
`TPM_RC_HIERARCHY` for its handle. A PCR's authorization value is
empty. As in the reference implementation, every permanent handle but
the lockout hierarchy is exempt from dictionary-attack protection: a
wrong owner, endorsement or platform value answers `TPM_RC_BAD_AUTH`
and counts nothing, and a wrong lockout value answers
`TPM_RC_AUTH_FAIL`.

**Dictionary attack.** The counter, its limit and the two recovery
times default to the reference implementation's 0, 3, 1000 and 1000
seconds. A failed authorization of a DA-protected entity counts one
failure; at the limit the TPM is in lockout and answers
`TPM_RC_LOCKOUT` for DA-protected entities. One failure heals each
`recoveryTime` of TPM time. Objects are the only DA-protected entities
besides the lockout hierarchy, so counting and healing arrive with them.
A failed lockout authorization answers `TPM_RC_LOCKOUT` to the next
until `lockoutRecovery` has passed since the failure or, after a power
cycle, since `Startup`; a zero `lockoutRecovery` waits for the next
`Startup`. As the reference implementation does with `USE_DA_USED`,
the first authorization check of a DA-protected entity in a power
cycle records that use in the persistent state, and only `Startup`
clears the record. `Startup` after a non-orderly shutdown with the
record set counts one failure, so a power cut cannot hide a failure
that had not reached the state; as in the reference's `DAStartup`, it
counts nothing when `recoveryTime` is zero or the counter is already
at its limit. Until
objects exist nothing records a use, so nothing counts. libtpms, which
td's swtpm oracles in td-tpm, td-protector and td-secret ran on, is
the reference implementation, so those oracles' expectations carry
over.

**Primary keys.** A primary key is derived, not stored. Its private
part comes from KDFa(SHA-256) keyed with the hierarchy's seed over the
label of its type and the SHA-256 of the public template, with the
creation's sensitive data folded in, so the same template and unique
field always give the same key, as TPM 2.0 Part 1 requires, and
`Clear` changes every storage key by changing the storage seed. It is
not byte-compatible with any other TPM's keys, which nothing in td
needs.

**Capacity.** Commands and responses are at most 4096 bytes. With
objects and sessions, three transient objects and three sessions are
loaded at once, and 64 sessions may be active, loaded or saved.

## Tests

Each command has unit tests over exact bytes, including the response
codes td handles specially. The persistent state round-trips, and a
flipped bit, a short file, an unknown version, a wrong magic and an
unknown enable bit are each refused. Resume, Restart and Reset are
tested for their PCRs, enables, null seed and `orderly` report. Once sessions exist, td-tpm's
`tests/session_vectors.txt` is the oracle for the salted session,
parameter encryption and HMAC bytes, and td-tpm's, td-protector's and
td-secret's emulator tests run against td-vtpm in place of swtpm.
