# PIN and dictionary-attack policy

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

The TPM PIN is 6 to 63 bytes, each printable ASCII from 0x20 to 0x7e,
space included, taken exactly as typed. Both paths that read it go by
key position on the US layout: the selector's consoles under the
kernel's built-in keymap ("Keyboard console") and the compositor's PIN
field under its `us` keymap (td-compositor/DESIGN.md, "The PIN field"),
so the same keys give the same PIN whatever their caps show; the
enrollment and change screens say so, and that a PIN of digits alone
avoids the question. td-protector's PIN codec refuses any other entry
before the TPM sees it, so a malformed entry costs no attempt. A FIDO2
PIN is the token's own, under TOKEN-LOGIN.md's 4-to-63-byte
printable-ASCII profile; td never sets, changes or resets one.

A tpm-pin object's authValue is HMAC-SHA256 keyed with its 32-byte salt
over `td/disk-protector/pin/v1`, one zero byte and the PIN. The salt is
random per sealed object and public in its token, so two objects sealed
under one PIN have unrelated authValues; it slows no guess, which the
TPM's lockout bounds.

**Bus.** Every command a PIN or td's lockout authorization authorizes,
and every Unseal, runs in a session salted to td's storage primary:
td-tpm encrypts the session salt to the primary's ECC P-256 key (an
ephemeral ECDH key and KDFe), so the session key is unknown to anyone
recording the bus. With AES-128 in CFB mode, a command that sends a
secret sets the session's decrypt attribute, so Create's sensitive
area (a new authValue and the protector secret) and a new authorization
cross it encrypted, and Unseal sets encrypt alone, so its response, the
protector secret, does. The command HMAC is keyed with that session key
and the authValue, so a recording gives no offline test of the PIN.
The primary's Name is recorded in each tpm-pin and lockout token when
it is first written and must match at every later use, a re-seal for a
PIN change or an update included: td-tpm refuses another primary
before it salts a session to it, so no secret is encrypted to it. That
is trust on first use, anchored at the lockout take: the tpm-pin tokens
are unauthenticated header data, so a re-seal's required Name is only
as good as the header, and a first seal, with no tpm-pin token left,
requires none and salts its session to whatever primary answers. After
the cap, before its keyslot is added, every seal, a first one included,
therefore requires its primary's Name to be the one a lockout token on
the header records under a tag that verifies under the volume key
("Lockout"); with no such token, or under another Name, the sealed
object gets no keyslot and the boot continues by the method that
released it. The upgrade boot is the one exception ("Re-encrypting
upgrade"): its first seal gets a keyslot before the take that anchors
it, in the same boot, and the take runs only when the storage
primary's Name is the one the new tpm-pin token records. What is
defended: no keyslot is added for an object sealed to a primary other
than the one td took the lockout on, the upgrade's seal and take
sharing one, and an interposer that appears after the take is refused as
a changed TPM. What is not: an interposer present at the take, and the
new PIN of a first seal, whose authValue such a session discloses
("Threat and limits"). td-tpm takes P-256 and AES from td-fido by path
("FIDO2 protectors"); the kernel's own TPM bus protection
(`TCG_TPM2_HMAC`) stays off as pinned.

**Lockout.** The TPM's dictionary-attack lockout is the only guess
limit: td keeps no counter of its own, and the TPM keeps its counter in
non-volatile state. td sets maxTries 32, recoveryTime 600 seconds and
lockoutRecovery 86400 seconds, and holds the lockout hierarchy's
authorization, without which these bound nothing: anyone who boots
another system on the machine could reset the counter
(TPM2_DictionaryAttackLockReset) after each lockout and return to the
genuine prompt. td keeps it as a `lockout` token, encrypted under the
volume key:

- The authorization `L` is 32 bytes from `/dev/random`. A write draws a
  fresh 32-byte nonce and derives 64 bytes, `k_enc` then `k_mac`, by
  HKDF-SHA256 with the volume key as input keying material, an empty
  salt and the info `td/disk-protector/lockout/v1`, a zero byte, the
  volume's 16-byte UUID and the nonce. The token holds the nonce, `L`
  XORed with `k_enc`, the storage primary's Name, and a tag,
  HMAC-SHA256 under `k_mac` over the nonce, that ciphertext and the
  Name; td-protector verifies the tag in constant time before it uses
  `L`. td reads it only in the selector, after the cap, with the volume
  key in hand; td's code on the running system and in the deployment
  initramfs never decrypts it, though root on the running system,
  which can read the volume key from the device-mapper table, could.
- **Taking it** runs after the cap and only after the released
  keyslot's test passed, so a boot that has proven nothing never changes
  TPM state irreversibly; the lockout hierarchy binds no PCR. With
  `TPM_PT_PERMANENT`'s `lockoutAuthSet` clear, td takes it under an `L`
  it keeps on the header first. A lockout token whose tag verifies
  under this volume key and whose Name is this TPM's primary is kept
  and its `L` reused. A TPM clear changes the primary, so the TPM then
  holds that `L`, the empty authorization (a crash before the change),
  or a foreign value: another system can set one while the
  authorization is empty, or, after a take interrupted before its
  policy step, through a lockoutPolicy it set. Under a forged clear
  `lockoutAuthSet`, reusing the token's `L` is never worse than drawing
  a fresh one, and it keeps the only copy of an `L` the TPM may hold.
  Without such a token td imports one with a fresh `L`, replacing a
  lockout token whose tag fails, which proves nothing. A token whose tag
  verifies but names another primary is the anchor of every seal
  ("Bus") and no boot replaces it: td takes nothing on that TPM, a
  cleared, replaced or intercepted one, and says so; protector
  management's TPM re-enrollment ("Protector management") retires it
  under fresh authentication, so that a later boot's take writes a
  token for the new primary. A fresh token is
  imported unproven (`"proven":"0"`, td-protector/DESIGN.md "Tokens");
  a reused one keeps its mark. td then sends TPM2_HierarchyChangeAuth for
  `TPM_RH_LOCKOUT` from the empty authorization to `L`;
  TPM2_SetPrimaryPolicy for `TPM_RH_LOCKOUT` with an empty authPolicy
  under `L`, since the change leaves any lockoutPolicy another system
  set able to authorize the hierarchy without `L`;
  TPM2_DictionaryAttackParameters with the three values under `L`; and
  TPM2_DictionaryAttackLockReset under `L`, whose success proves
  possession and marks the token proven. A crash before the change
  leaves a token the next take reuses; one after it leaves the token
  holding the `L` the TPM now has, and the next boot's proof empties
  the policy. `lockoutAuthSet` is read without authorization, so an
  interposer can show it clear while the TPM holds `L`: the change from
  the empty authorization is then refused, spending the lockout
  hierarchy's one attempt, and the reused token still holds `L`. A
  refusal is unauthenticated too: an interposer can forward the change,
  let the TPM take `L` and return a forged `TPM_RC_AUTH_FAIL`. A
  refused change therefore keeps its token, and an unproven one stays
  for exactly one proof at the next boot, which removes it if refused
  too: a forged refusal costs one boot's attempt instead of `L`, and a
  genuine one costs one attempt more before td stops trying.
- **Proving it**, with `lockoutAuthSet` set, needs a token whose tag
  verifies under this volume key and whose Name is this TPM's primary:
  td sends TPM2_SetPrimaryPolicy with an empty authPolicy under `L`,
  completing a take a crash or a forged refusal interrupted. Its
  success, whose response HMAC is keyed with `L`, proves possession and
  marks an unproven token proven. TPM2_DictionaryAttackParameters with
  the three values under `L` follows, which also repairs them; its
  refusal, which an interposer can forge after that success, keeps the
  proven token and ends this boot's lockout steps. A SetPrimaryPolicy
  refused as a wrong authorization (`TPM_RC_AUTH_FAIL`) removes an
  unproven token and keeps a proven one. One refused with
  `TPM_RC_LOCKOUT`, a lockout hierarchy itself locked out, checked
  nothing: either token stays, and the boot takes no lockout step.
  Anything else is a TPM td cannot prove:
  `lockoutAuthSet` set without a token (another system, such as a
  Windows installation, provisioned it), a tag that fails, another
  primary, or a refused proof. td never matches parameters instead. It
  refuses the TPM-primary shape on such a TPM, naming the reason, and
  sends nothing further to its lockout hierarchy that boot; a refused
  proof costs that hierarchy's one attempt, which the TPM's own
  lockoutRecovery bounds. The FIDO2 shape and the recovery key remain,
  and a TPM clear from firmware makes the TPM eligible again. A second
  td installation on the same TPM, another disk or a reinstallation,
  therefore finds the lockout taken by the first and is refused the
  TPM shape until the TPM is cleared; the screens say so.
- Before it seals a new tpm-pin object, before the cap, the selector
  reads `TPM_PT_PERMANENT`, which needs no authorization: with
  `lockoutAuthSet` set and no lockout token it asks no new PIN and seals
  nothing. Otherwise it seals and verifies before the cap, and a take or
  proof that then fails after the cap discards the object before its
  import.
- **Counter.** After any release in the TPM-primary shape whose
  keyslot test passed, a non-zero `TPM_PT_LOCKOUT_COUNTER`, read before
  a take's own reset, is printed (`td: the TPM counted N wrong PINs
  since its last reset`), a sign of guessing when the owner made no
  mistakes. After a fido2 or recovery-key release, td then resets the
  counter under `L`, so a person locked out recovers with a token or the
  recovery key; a PIN release leaves it to decay.
- **Clearing.** A TPM clear requested from the running system
  ("Protector management") is TPM2_Clear under `L`, run by the selector
  after a release. A TPM on which TPM2_ClearControl disabled it refuses
  with `TPM_RC_DISABLED`, which the selector names.

A wrong PIN fails with `TPM_RC_AUTH_FAIL` on Unseal's session (0x98e), a
locked-out TPM with `TPM_RC_LOCKOUT` (0x921). The TPM compares a policy
session's digest with the object's authPolicy before it checks the
session's HMAC, so a changed chain and a closed cap are refused without
consuming an attempt; td-tpm's oracle pins that order against td-vtpm,
which checks a policy before its HMAC as libtpms does
(td-vtpm/DESIGN.md, "Authorization"). Disclosed: after 32 wrong PINs
one attempt returns every ten minutes the TPM is powered; a TPM may
count a power loss without an
orderly shutdown as a failure, which shows as fewer attempts; and a
firmware TPM (AMD fTPM, Intel PTT) keeps its counter in the platform's
SPI flash, so someone who can rewrite that flash can roll the counter
back and take 32 more guesses each time. A discrete TPM resists that
attack, and the enrollment screen says which kind the machine has.
