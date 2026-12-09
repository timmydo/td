# Protected tier

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

This part's code is built but not active: no production path enrolls a
protected volume until item 9 (`td-install/encryption/increments.md`)
activates it. It specifies the protected tier that "Authentication and
recovery" and "Boot and authority boundaries" require, over the
device-bound tier's volume format, release order, PCR 12 cap and
volatile handoff, which it keeps. td-protector carries its policies,
token formats and planner (td-protector/DESIGN.md, "Protected roles
(planned)"), and td-tpm the commands it adds (td-tpm/DESIGN.md,
"Salted and PIN-authorized sessions", "Lockout hierarchy" and
"Planned: protected-tier commands"). The storage operations here that
run on the booted system are refused by td-authd until item 9; root can
run their worker directly, which is how the oracles reach them. The
selector's half is reachable before item 9: the installed selector
parses protected headers, and anyone who can write the disk can forge
one. The selector's code therefore fails closed on a forged header: it
releases only through a protector it verified, writes an admission
record only after such a release, and kills a keyslot or removes a
token only by the planner's rules.

## Protectors and shapes

A protected volume's protectors are keyslots of four kinds:

- **tpm-pin**: a 32-byte `/dev/random` secret sealed by the TPM under
  exact PolicyPCR over the SHA-256 bank (PCR 4 and PCR 9 at their
  expected values, PCR 7 too when the measured boot shows Secure Boot
  enabled, "Firmware authentication", and PCR 12 at its literal reset
  value of zero), then PolicyAuthValue, then
  PolicyCommandCode(Unseal). Its authValue derives from a PIN ("PIN and
  dictionary-attack policy"), and its noDA attribute is clear, so a
  wrong PIN counts against the TPM's lockout.
- **fido2-primary** and **fido2-recovery**: a passphrase derived from an
  enrolled FIDO2 credential's hmac-secret output under user
  verification ("FIDO2 protectors"). No TPM takes part.
- **recovery key**: the device-bound tier's 48-digit recovery key, kept
  through the upgrade and rewrapped by its reencryption, its keyslot
  named by a `recovery-key` marker token.

Every td token names the account it admits, the primary account at UID
1000, the one principal td-login/TOKEN-LOGIN.md's tier has. A volume
has one of two shapes, and this is the one place their minimums are
stated:

- **TPM primary**: one tpm-pin protector, the recovery key, and zero to
  four fido2-recovery tokens.
- **FIDO2 primary**: one to three fido2-primary and zero to three
  fido2-recovery tokens, at most four FIDO2 tokens, and either at least
  two FIDO2 tokens or the recovery key, so that one lost token is never
  the last way in (AGENTS.md principle 7).

The recovery key is removable only in the FIDO2 shape while two FIDO2
tokens remain ("Protector management"). The enrollment screens recommend
a FIDO2 recovery token beside the recovery key, and say that td asks for
separate keys but cannot prove distinct hardware; exclusion lists keep
the credentials distinct. Anyone holding an enrolled token and its PIN,
or the recovery key, holds full authority over the volume's protectors,
as an enrolled login key does over the login record. A release by a
primary protector (tpm-pin, fido2-primary) admits one session ("Verified
account handoff"); a release by a fido2-recovery token or the recovery
key unlocks storage and admits none.
