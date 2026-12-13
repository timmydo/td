# Re-encrypting upgrade

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

A device-bound volume becomes protected in two phases: a running-system
phase that gathers what needs the person's tokens and writes no secret,
and an upgrade boot of the selector that rotates the volume key. The
rotation is required ("Device-bound default").

**Phase 1** is `td-install storage-operation`'s `upgrade`, under
td-authd's physical consent. It requires a converged device-bound header
(keyslot 0 and one device-bound protector), no reencryption in progress,
an acknowledged `current`, and an enrolled login state (TOKEN-LOGIN.md).
The person chooses the shape, TPM primary being the default, and how
many new FIDO2 keys phase 1 enrolls: zero to two fido2-recovery keys for
the TPM shape, one or two fido2-primary keys for the FIDO2 shape, the
recovery key meeting the FIDO2 shape's minimum; more keys, and the other
role, come by token addition once the volume is protected ("Protector
management"). The FIDO2-primary choice discloses both trade-offs: an
altered selector can take the volume from a single presentation of the
key, while a firmware TPM's guess counter rolls back with its flash
("Lockout"). The TPM shape is taken only when a TPM with a SHA-256 bank
is present and its `TPM_PT_PERMANENT`, read without authorization, shows
`lockoutAuthSet` clear, since a device-bound volume holds no lockout
token that could prove a set one; otherwise the operation ends before
consent saying why, and the person may choose the FIDO2 shape
(td-authd/DESIGN.md amendment 10, kind `27`). Each FIDO2 credential is
created, proved, repeated and probed ("FIDO2 protectors") through the
compositor's PIN field; its exclusions are the operation's own earlier
keys, since a converged header's only fido2 tokens are a crashed phase
1's orphans, which its commit round removes. The worker then writes,
each a key-less header commit: the removal of any pending token a
crashed phase 1 left; the selector update in its direct form, so the
selector that reads what follows understands it; each fido2 token with
empty `keyslots`, a pending token; and last the `td-upgrade` token, a
token type of its own holding only the shape and `from`, the SHA-256 of
the data segment's digest and salt as they are now (td-protector,
"Protected roles"). A pending fido2 token is pending only beside a
`td-upgrade` token; without one it is an orphan the next plan removes,
so a crash inside phase 1 leaves a device-bound volume that, once
the selector was written, boots through recovery and its confirmed
reseal, and the person runs phase 1 again. Before consenting, the review
discloses the upgrade boot's duration (about one read and one write of
the whole volume, two writes with journal resilience), that it needs
mains power, that the machine is not usable during it, that the recovery
key is needed at that boot and stays the recovery protector, and that
the tokens and the new PIN are asked for then. `storage-operation`'s
`upgrade-cancel` removes the `td-upgrade` token while the header is in
state U0, then the pending tokens it leaves as orphans, so a cancelled
volume is device-bound as before phase 1 but for the selector it wrote,
which carries the measurement policy ("Verified account handoff").
td-authd's amendment 10, the storage worker (DESIGN.md, "Storage
operation worker") and the compositor's storage screen fix both
operations' wire, steps and screens.

**The upgrade boot** is the selector's flow while the header carries a
`td-upgrade` token. Its state is read from the header alone:

| State | Header |
| --- | --- |
| U0 | device-bound token and keyslot, keyslot 0, pending tokens, `td-upgrade`; digest equals `from` |
| U1 | no device-bound token or keyslot; digest equals `from`; no reencryption |
| U2 | td-luks's online-reencryption requirement present |
| U3 | digest differs from `from`; no requirement; no `recovery-key` marker |
| U4 | marker present; some pending token or the tpm-pin token (TPM shape) or the lockout token (TPM shape) missing |
| U5 | marker, every fido2 token with a keyslot, and in the TPM shape the tpm-pin and lockout tokens |

1. **Before the cap.** An upgrading header whose upgrade view td's
   reader cannot read halts the boot, in any state. In U0, the selector
   first requires mains power: a `/sys/class/power_supply` entry of type
   `Mains` online, or no `Battery` entry, among the supplies the kernel
   has registered by then, so a battery whose driver registers later
   counts as none. An entry of `Device` scope powers a peripheral, such as
   a wireless mouse, and is not among them. Without it the console says the upgrade waits for
   mains power, and the boot runs the device-bound release order with
   nothing upgraded. Before U5 the first prompt is the recovery key's,
   asked before anything else is gathered and tested only after the cap.
   In U0 an empty entry there asks whether to cancel, exactly `cancel`
   confirms and any other answer returns to the prompt: confirmed, the
   boot runs the device-bound release order, and once it opened the
   volume the cancellation's plan removes the `td-upgrade` token, then
   the pending tokens it leaves as orphans; a failed removal stops that
   plan, and the boot goes on. Neither this boot nor a no-mains one
   offers a reseal, since the header was upgrading when read; a
   cancelled volume's next recovery offers it. A header td-protector's
   upgrade checks refuse, as one a foreign token joined after phase 1,
   is not upgraded; while it still holds U0's device-bound token and
   keyslot, unreencrypted, and no protected token but `td-upgrade` and
   the pending ones, the console names the refusal and asks the
   cancellation's question alone, exactly `cancel` confirming as above
   and any other answer halting the boot, since the cancellation's
   removals lose nothing. After U0 nothing cancels, and the prompt says
   so. The selector then gathers what the state still needs: for each
   pending fido2 token in turn, its key alone, asked by an empty entry
   at the token's own prompt, its PIN and a touch, the assertion in the
   unlock phase over the volume's unlock description, since unlocking is
   what its keyslot will do, verified under the token's public key and
   the passphrase derived; and in the TPM shape without a tpm-pin token,
   the new PIN twice (the pre-cap rule in "Lockout" applying), a fresh
   secret sealed to the observed PCR 4 and PCR 9 (and PCR 7 when
   measured on) and a literal-zero PCR 12, and one Unseal verifying it.
   At that prompt exactly `drop` instead removes its token from the
   upgrade, refused when it would leave the FIDO2 shape without a
   fido2-primary token, so a key lost or broken since phase 1 does not
   hold the upgrade; keys come back by token addition once the volume is
   protected. Any other entry, and a key that releases nothing, asks
   again; the key's PIN prompt takes no word, and end of input at any
   prompt halts the boot. A seal or verifying Unseal that fails
   otherwise, a TPM in lockout included, is taken as a TPM unusable for
   td (step 3), the console naming the failure, so no TPM fault holds
   the upgrade. In U5 it gathers nothing and runs the protected release
   instead.
2. **The cap.**
3. **After the cap**, every step authorized by the recovery key, tested
   first on the recovery keyslot: keyslot 0 in U0 and U1; in U2 by its
   open naming no keyslot, since td-luks then holds a keyslot for
   each volume key; in U3 the one normal keyslot bound to the current segment that no
   token names, after authenticated cleanup of obsolete slots; from U4 the keyslot the marker
   names. A key that fails that test or open with td-luks's
   wrong-passphrase status asks for the recovery key again, without
   limit, keeping what was gathered, and any other failure fails the
   boot as a failed open does; that prompt no longer cancels, since the
   cap closed the device-bound order's unseal. The steps run in order
   from the state found, each a commit the console reports:
   - U0 to U1: kill the device-bound keyslots, then remove the
     first-boot and device-bound tokens; a token naming a killed
     keyslot is an orphan the step removes.
   - U1 to U3: run authenticated `kill-unbound` before the recovery-slot
     test, removing obsolete slots and free resilience bytes even when
     no unbound slot remains. Open `td-selector`, then run `td-luks
     reencrypt SLOT checksum|journal DEVICE td-selector`, with the
     recovery key on standard input. Choose checksum only when the
     disk's `queue/atomic_write_unit_max_bytes` is at least 4096,
     otherwise journal. The tool emits bounded JSON progress; the
     selector reports increasing whole percentages.
     In U2, open with no explicit keyslot to authenticate both keys and
     recover a dirty hotzone. Reread and confirm the header: if opening
     completed its final hotzone, continue at U3; otherwise run
     `reencrypt-resume DEVICE td-selector` before any handoff. A battery resumption warns and
     continues. The tool validates the mapping against the partition and
     removes its helper devices before td-boot's discovery walk admits
     the final mapping. Only then does the selector take the new volume
     key for the lockout and handoff.
   - U3 to U4: repeat `kill-unbound`, including its metadata sync and
     free-area wipe, then test the unique unnamed bound recovery slot,
     open `td-selector`, take the volume key and import the recovery-key
     marker. A cut after the final metadata commit but before cleanup
     remains U3 and repeats these steps safely.
   - U4 to U5: kill any `luks2` keyslot no token names but the marked
     one, an add an earlier attempt left, and remove each pending token
     dropped before the cap; then for each pending fido2 token add its
     keyslot, test it, and only then replace the token with one naming
     it (`token-replace`); in the TPM shape add the
     tpm-pin keyslot, test it and import its token, then take the
     lockout ("Lockout") if the storage primary's Name is the one that
     token records ("Bus"). When the TPM has become unusable for td
     since phase 1 (absent, without a SHA-256 bank, with a lockout
     authorization td cannot prove, or creating a tpm-pin object over
     the token's bounds, refused at its seal before the cap), the
     console says so and U4 ends without a tpm-pin or lockout token: the
     volume completes as a TPM-primary volume with no tpm-pin protector,
     as after a TPM clear, whose boots ask for a token or the recovery
     key. A primary whose Name differs from the one the tpm-pin token
     records, a primary that changed between the seal and the take,
     ends U4 the same way: its keyslot is killed and its token removed,
     since "Bus" gives an unanchored object no keyslot, and no lockout
     token is written. A TPM that becomes unusable after the tpm-pin
     token's import and before the take, and a take that fails before
     its token's import, end U4 with that protector but no lockout
     token. A take that fails after its import
     keeps its token, as the take's rules do, so the header reads U5 and
     the next boot's proof decides. Once the TPM is eligible
     again, the first such boot offers no reseal and takes the lockout,
     writing the lockout token; the boot after offers the reseal,
     anchored to it ("Protected release").
   - U5 to protected: remove the `td-upgrade` token.

   The selector keeps the mapping it opened, takes the volume key with
   the recovery key and hands off with an admission record of method 0.
   A boot that finds U5, which a crash just before the last step leaves,
   releases as a protected boot, with the PIN or a primary token, its
   record following that release's method; once the mapping opened
   and the volume key was taken it first removes the `td-upgrade`
   token, confirmed against td-luks's metadata, and the protected
   plan then reads the header again, so the upgrade's end needs no
   recovery key. A removal that fails leaves no protected plan this
   boot, and the next boot finds U5 again. That boot offers no reseal,
   since the header was upgrading when read; the next one offers it.

| Interrupted | Next boot |
| --- | --- |
| Phase 1, before `td-upgrade` | the ordinary device-bound release before the selector's write, recovery and reseal after it; orphan pending tokens removed; phase 1 again |
| Upgrade boot, before the first commit | U0 again, cancel still offered |
| U0 to U1, between kill and removal | U1 after the orphan's removal |
| U1, U2 | authenticated cleanup then start, or resume with both volume keys |
| U3 | cleanup, bound recovery-slot test, then marker import |
| U4, after an add before its token | that keyslot killed as an orphan, the add repeated; a lost tpm-pin secret means the PIN is asked again before the cap |
| U4, inside the lockout take | the take's own crash rule ("Lockout") |
| U5 | protected release; `td-upgrade` removed |

Both resilience modes keep their metadata in the keyslots area
(checksum resilience a SHA-256 of each 4096-byte block of the hotzone,
journal resilience the hotzone's data), so the upgrade needs no free
space on the volume ("Device-bound formatting"); checksum resilience
relies on whole atomic writes of the 4096-byte sector, which only a
device stating such a unit provides, and journal resilience writes the
data twice. The header's 12 KiB JSON area must hold the largest state
the upgrade or a protected volume reaches: four fido2 tokens at the
255-byte credential bound, the `td-upgrade` token, the marker, two
tpm-pin tokens, the lockout, Secure Boot, config and update-retry
tokens, a request, their keyslots, and in U2 td-luks's reencryption
keyslot, segments and second digest. The codec tests and the planner
tests build each worst case with td-luks on a header file, the U2
metadata through its reencryption library, and require at least 1 KiB
to spare. The largest protected header measures 10510 bytes and the
largest U2 9882 (td-protector/DESIGN.md, "Protected roles"), with a
tpm-pin token's sealed areas bounded at 128 and 256 bytes rather than
the device-bound token's 256 and 512, at which the protected header
would leave under 1 KiB. A smaller credential bound or fewer tokens
would refuse real keys or shapes; the tpm-pin object is td's own. Its
public area is exactly 78 bytes, which td-protector's chain check
enforces (a SHA-256 keyed-hash object with a 32-byte authPolicy and
unique). Its private area follows the TCG reference layout every
commercial TPM derives from: an integrity HMAC (2 + 32 bytes), an IV
(2 + 16) and the encrypted sensitive area (106: its size, type, a
32-byte authValue, a 32-byte seed and the 32-byte secret), 158 bytes,
which libtpms writes (no oracle in the tree runs against libtpms now,
so that figure is no longer measured); td-vtpm, which derives its IV,
writes 140.
A TPM whose object exceeds either bound is refused at the seal, before
the cap and before any keyslot is added or header written, and is a
TPM unusable for td: the FIDO2 shape
and the recovery key remain, as for one without a SHA-256 bank, and
tests pin that ordering. If a later measurement leaves less than 1 KiB,
a bound or the token counts shrink in that commit, amending this
section. The planner bounds each plan's resulting JSON size, from the
header's own and td-luks's measured growth, and refuses a plan whose
header could outgrow the area, before writing (td-protector/DESIGN.md,
"Upgrade plans").

**Threat and limits.** Rotation makes the old volume key, and any copy
of it taken while the volume was device-bound, useless for what is
written afterwards and for the logical blocks reencryption rewrites. It
does not reach old ciphertext an SSD keeps in stale flash pages after
remapping: someone holding the old key and the flash itself may still
read data as it was before the upgrade. The recovery key opens the new
key as before. The upgrade inherits whatever the device-bound system's
root left behind (Scope). The FIDO2 shape cannot drop its last new
key: if every one is lost after the boot that left U0, the upgrade
cannot complete, each boot asks for them again, and the volume opens
only with its recovery key outside td. A cancellation at the upgrade
boot's console needs only what opens a device-bound volume, less than
`upgrade-cancel`'s consent: it returns the volume to the device-bound
state that already opens it and loses the owner's pending keys,
nothing else. A TPM fault at the upgrade boot, an interposer's or a
dictionary-attack lockout included, completes the volume without the
TPM PIN: it costs that protector, not confidentiality. After a
transient fault or a lockout the next two boots' take and reseal
restore it; a TPM whose lockout authorization another system set
needs a clear from firmware first; and a protector kept without its
lockout token still releases with the PIN, the first eligible boot
taking the lockout.

td-luks commits the final ordinary header before retiring old keyslots.
It removes the reencryption requirement and special slot atomically,
retains the old digest with no segments, then syncs metadata and wipes
and syncs free resilience space before wiping old keyslots. Thus every
in-progress header retains both keys, and every final header is usable
by the new key. U3 repeats cleanup after a cut. This avoids the late
teardown window of stock cryptsetup 2.8.8, which can wipe old slots while
still requiring both keys to resume. The implementation and pinned
interoperability evidence are in td-luks/DESIGN.md; physical power-loss
and mounted-filesystem interruption coverage remain bounded there.
