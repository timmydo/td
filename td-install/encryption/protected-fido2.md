# FIDO2 protectors

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

A disk credential is created on TOKEN-LOGIN.md's token profile ("Token
profile": PORTABLE.md's creation codec, ES256, `rk=false`, hmac-secret,
a configured client PIN, `alwaysUv` not true, no built-in UV requested,
signed backup flags and enterprise attestation refused, and getInfo's
versions including `FIDO_2_1`) with relying party `td.invalid` and the
labels `td disk` for the relying party's name and the user's name and
display name. CTAP 2.0's hmac-secret holds one secret per credential, so
an assertion without the PIN returns the same output as one with it,
and a stolen key would open the disk without its PIN; CTAP 2.1 keeps the
two apart. The profile therefore requires `FIDO_2_1`, and creation's
probe adds one assertion with presence and no PIN, which must return
a verified, device-bound output different from the repeat's, or the key
is refused as unable to require its PIN; it follows the identify probe,
which has already selected the credential without UV, so NO_CREDENTIALS
is refused like any other status. A key reporting only `FIDO_2_1_PRE`
is refused as lacking `FIDO_2_1`. Its creation excludes
every credential the header's fido2 tokens and the operation already
name; it is proved, repeated and probed as TOKEN-LOGIN.md's new key is,
each with its PIN and touch, the repeat reproducing the proof's output
exactly. A credential ID longer than 255 bytes is refused as soon as
makeCredential returns it, before the proof's PIN or any later one,
which bounds the header ("Re-encrypting upgrade"); a header token's
longer ID is refused before any token I/O. Login, notebook
and application-store credentials are separate credentials on the same
relying party: each domain has its own client-data domain and salt, and
one physical key may hold any of them.

A fido2 token carries the credential ID, a random 32-byte hmac-secret
salt, the credential's P-256 public key and its role. Its keyslot
passphrase is 32 bytes of HKDF-SHA256 with the hmac-secret output for
that salt as input keying material, an empty salt, and an info string
of `td/disk-protector/fido2/v1`, a zero byte, the volume's 16-byte UUID
and the u32-length-prefixed credential ID; it reaches td-luks as a
key file, never argv.

Every assertion's client-data hash is SHA-256 over
`td/disk-protector/operation/v1`, a zero byte, a phase byte, the
u32-length-prefixed canonical description of what it authorizes, and
32 fresh kernel-random bytes. The phases are unlock 1, create 2, prove
3, repeat 4, probe 5 and authorize 6, the last for "Protector
management". td verifies the relying-party hash, UP and UV set, and
the signature over the authenticator data and that hash under the
token's public key with td-fido's software P-256, so FIDO2 release
needs no TPM; then it decrypts the hmac-secret output. The signature
binds the assertion to this operation; the keyslot test after the cap
proves the output. The silent identify that precedes an assertion, and
creation's identify probe, carry the hash of their operation's phase
(unlock or authorize; probe), each over its own fresh random bytes.

td-fido's `fido_disk` implements these flows over one connected key,
each step on its own session under the operation's absolute deadline,
the same device rediscovered before each later session: `release`
(identify among at most four header tokens, then the verified PIN
assertion, then the passphrase) and `create` (creation and proof,
repeat, the identify probe over the excluded credentials then the new
one, and the no-PIN probe). Its caller owns the header, the description
and the keyslot. One creation fits three PINs, four touches and four
sessions into its one two-minute deadline, which the console must leave
room for.

The selector's FIDO2 client is td-boot's `fido-worker` verb, which
td-boot starts from `/proc/self/exe` as td-secret starts its
`hid-worker`, under td-secret's root admission ("USB token transport":
at most 256 fixed `/dev/hidrawN` names, a root-owned mode-0600
character device, USB HID bus metadata and the FIDO report descriptor
read from sysfs) with its two-minute absolute deadline and independent
watchdog. devtmpfs creates the nodes and the kernel already builds USB,
xHCI, EHCI, HID, hidraw and USB HID in, so the selector loads no module
and needs no new binary under D6. UHID is never on the boot path.
td-boot links td-fido and dispatches `fido-worker <index> <inode>
<rdev>` to td-fido's root worker; its `fido.rs` runs `fido_disk` over
root-admitted devices under one deadline fixed when the operation
begins, with `/dev/random` for its salts, hashes and the PIN protocol's
ephemeral scalar. The selector builds one `fido::Client` per Enter at
the prompt (`selector_release::SecurityKeys`), so each attempt has its
own two minutes. The root worker takes `/run/td-fido/operation.lock`
and reads `/proc/self/exe`, so the selector's initramfs needs `/run`
(root:root 0755) and `/proc` mounted first; system-x86-64's tests pin
them against td-fido's lock and the worker's path. The release over the
real worker transport is 8h's evidence: the host's virtual FIDO2
authenticator, which td-vmm presents as a USB HID FIDO device on its
xHCI, releases a protected header through the shipped selector's worker
in `native-boot-protected`, since no other
oracle writes a protected header or attaches a CTAP 2.1 key to the
guest. The CTAP code td-secret, td-boot, td-tpm and td-protector share
(report framing, CBOR, the CTAP codecs, the PIN protocols, hmac-secret,
P-256, AES, HMAC-SHA256 and hidraw admission) lives in one std-only
sibling crate, `td-fido`, which forbids `unsafe` (AGENTS.md principle
2); what needs `unsafe` stays in td-secret. td-protector takes
td-fido's HMAC-SHA256. td-fido/DESIGN.md, "Consumers", records the
admitted dependents, including those outside disk protection.

**Threat and limits.** FIDO2 release binds no measurement, and the
salt is public in the header. Presenting a token and typing its PIN
into an altered boot chain gives the volume away at once: whatever runs
reads the salt, asks the token for the output under that PIN, and
derives the passphrase. Because a TPM-primary machine's ordinary boots
and td's own selector updates ask only for the PIN ("Changed boot
chains and updates"), a request for a token or the recovery key there
is exceptional, and the warning above precedes it; the owner should
present one only knowing why the chain changed. A FIDO2-primary volume
presents its token at every boot and so does not withstand a boot chain
altered between boots; it suits a machine without a usable TPM, and its
enrollment screen says so. A lost token is revoked by removing its
keyslot ("Protector management"); an old header copy still holds it.
