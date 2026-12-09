# Device-bound default

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

The device-bound tier has a narrower scope. It protects storage read away
from its machine: a removed drive or a copied disk image. Erasing the LUKS2
header and keyslots makes what the installed system wrote unreadable on a
disposed disk; it does not erase what the disk held before installation
("Device-bound formatting"). On the same machine it
binds release to td's selector image, its initramfs and its load options;
code that runs before the selector, including option ROMs and firmware
drivers, is not covered. It does **not** protect a lost or stolen machine:
whoever powers it on reaches the automatic-login desktop exactly as on an
unencrypted install, or, where login keys are enrolled, its lock
screen. No installer text, document or claim may
describe it, alone or combined with login keys, as lost-laptop
protection: with login keys the volume key is still released with no user
action, so a locked machine holds it in RAM while exposing its devices and
every surface reachable before unlock.

TPM possession here releases storage and nothing else. It is device binding
in the sense of AGENTS.md principle 7, not authentication: the session is
still admitted by the existing, disclosed automatic login (or, where
keys are enrolled, by the login-key tier), and this tier neither changes nor
strengthens either. Root on the booted system holds the volume key and can
change any protector, so this tier makes no authorization claim about
protector changes. Its own protector changes happen only in the selector,
as described below, and never through root's administrative path on the
booted system (`applications/privilege-separation.md#elevation`).

The installer generates the volume key on the machine and formats the
volume with a **first-boot protector** and a **recovery key**. Neither the
volume key, a protector secret nor the recovery key may enter a recipe,
store output, log, argv, environment variable, kernel command line or
persistent temporary file. Keyslots for these high-entropy secrets use
PBKDF2 at minimal cost, not memory-hard Argon2.

Every protector is a random secret sealed by the TPM, with dictionary-attack
exemption, under a PolicyPCR over the SHA-256 bank. Every policy requires
PCR 12 at its reset value of zero. Sealed protector blobs live in td-typed
LUKS2 tokens, each naming its keyslot. Only td's bounded Rust reader parses
them before the cap; td-luks writes them only after it, through LUKS2's
own crash-safe header commits, and the ESP never changes. The selector
releases in this order, and no step may move earlier:

1. td's bounded Rust reader loads the sealed blobs from the header copy
   selected by checksum and sequence number, refusing disagreeing copies
   or an invalid selected JSON area. td-luks uses the same reader and
   refuses an unsupported profile without falling back to another copy.
   Before changing a header, the transition confirms td-luks's metadata
   against the view it planned from (td-protector "Transitions").
2. The selector tries every td token, up to a fixed bound, device-bound
   tokens first.
3. Only when the first-boot protector alone releases, it seals the
   device-bound protector described below to the observed PCR 4 and PCR 9
   values and a literal-zero PCR 12, then unseals that new protector once
   to verify it.
4. Whether or not any unseal succeeded, it extends PCR 12 with a fixed td
   release-cap event and requires an exact readback, as the PCR 11
   measurement does. A PCR 12 already non-zero (td-protector's
   `AlreadyClosed`) means nothing could release; the installed selector
   enters the recovery flow, which then offers no reseal and runs no
   plan. A TPM with no SHA-256 PCR bank allocated (`NoSha256Bank`) can
   meet no protector's SHA-256 PolicyPCR, and its banks change only by a
   platform-authorized allocation effective at the next reset, so when
   nothing released and no protector was sealed this boot the installed
   selector enters recovery for it as it does for `AlreadyClosed`, with
   no reseal and no plan. A release or seal this boot shows the bank
   existed, so the cap reporting none then is a contradiction that halts
   as an uncertain cap does. The first PCR 12 read, which cannot move
   it, is tried once more when it fails; the extension and the readback
   never are.
   An uncertain or mismatched extension zeroes every released secret,
   refuses boot and halts on the console, so that only a platform reset
   leaves it: exiting init would panic, and `panic=-1` would reboot into
   the same refusal without end. A TPM that fails every command
   therefore stops the selector until it is disabled in firmware, when
   the no-device rule below applies.
5. Only after the cap does td-luks parse the header and the selector
   run td-protector's transition plan, which owns the commit order and
   what is superseded or orphaned ("Transitions"). No destroy precedes a
   verified add or a verified released keyslot. After step 3 the new
   protector's keyslot and token are committed and tested before the
   first-boot keyslot and token are destroyed. When a device-bound
   protector released, its keyslot is first tested with its secret, and
   only then are a leftover first-boot or superseded keyslot and token
   and any orphan removed. Then the selector opens the volume.

When the cap runs, it closes release until the next platform reset on
every later path, including refusal, recovery and `kexec`. No other td
component extends PCR 12. The installed selector caps PCR 12 when its
volume is encrypted; on an unencrypted volume it makes no TPM contact,
so the residual below for a not-yet-booted disk's first-boot protector
applies. The live selector's cap is MEDIA.md's ("Live boot"): it caps
whenever a TPM device is present, proceeds when PCR 12 is already closed
or the TPM has no SHA-256 bank, and skips the cap without a device.

Without a TPM device (`/dev/tpmrm0` absent) nothing can release or be
capped. An installed selector booting a td LUKS2 volume waits for the
device up to td-boot's TPM wait, a constant of 10 seconds
(`selector_release::TPM_WAIT`) that the implementer may tune and a test
pins, whatever the header holds: a header corrupted or stripped of its
td tokens by someone who can write the disk must not shorten the wait
and so widen the late-TPM residual below. If the device appears, the
release order runs. If it does not, the selector skips the cap, its
console says that PCR 12 stays open to a TPM exposed later, and it
enters the recovery flow, which offers no reseal. These are the paths the
cap does not close, and their residuals are disclosed. A TPM that the kernel
exposes only after that wait, by a late driver probe, sees PCR 12 still
zero, so on that boot root can release the disk's first-boot and
device-bound protectors; the deployment initramfs's check ("Boot and
authority boundaries") catches it only when the TPM is visible by then.
A not-yet-booted encrypted disk's first-boot protector likewise remains
releasable to root on the same machine while it runs an unencrypted td
install, or a live session whose selector found no TPM device that the
kernel exposes later; its device-bound protectors are not, since neither
boot measures that disk's selector initramfs into PCR 9.

The first-boot protector's policy names PCR 12 alone. PCR 4 holds the
firmware's measurement of the selector EFI image (`EFI/BOOT/BOOTX64.EFI`),
whose built-in command line names its initrd. PCR 9 holds the EFI stub's
measurements of any firmware load options and of the prepared selector
initramfs (`EFI/BOOT/INITRD`). The selector refuses to seal while either
PCR is unmeasured and enters recovery instead. An interrupted first boot
keeps the first-boot keyslot and repeats the transition, discarding any
orphan (td-protector "Transitions"); td-luks leaves a token whose
keyslot was destroyed naming no keyslot, and td's reader reports it
without releasing it. Until the installed selector's first boot,
release is not bound to the boot chain: any OS that leaves PCR 12 at zero,
other than td's live medium, can unseal the first-boot protector. The first
boot also adopts that boot's load options, so a one-time firmware boot-menu
entry can send later ordinary boots to recovery. The review discloses both.

The policy is exact PolicyPCR without PolicyAuthorize, so it never names a
predicted value. A change to the selector image, its initramfs or its load
options, a cleared or replaced TPM, or a firmware change that alters PCR 4
or PCR 9 refuses release. Firmware code and configuration PCRs are excluded
so that most firmware updates are intended to keep releasing.

When release fails, the selector enters a recovery flow on its console.
It never falls back to plaintext, retries with weaker policy, or skips
the volume. That console is the serial console, which the selector's
built-in command line makes `/dev/console` (DESIGN.md "Full-system
volume consumers"), and beside it the screen's virtual terminal
("Keyboard console"): the same prompt on both, read from whichever
completes an entry first. The selector reads the recovery key through
td-init's secret-line applet with echo off, so its digits are never
echoed; a console server or BMC recorder on the serial line may still
log what is typed, which the review discloses. The applet, not the
selector, prints the prompt, and only after echo is off: it turns echo
off with `TCSETS` and then discards pending input with `TCFLSH`
(`unsafe/td-init.md`), so anything typed before the prompt is discarded rather
than kept or joined to the entry. It reads one whole canonical record:
an entry is bounded at 256 bytes, and a longer record, or one holding a
newline before its end, is refused whole, consuming nothing after it; a
record ended by `^D` rather than a newline ends input and is refused.
Each entry is tried on keyslot 0 alone, and a wrong one prompts again,
without a limit: a 128-bit key needs no retry bound. End of input
refuses boot and halts instead ("Selector release"). After the cap, a
correct recovery key opens the volume; when this boot's own cap closed
PCR 12 and a reseal can run ("Selector release"), the selector then
offers, with an explicit console confirmation, to seal a device-bound
protector to the observed PCR 4 and PCR 9 values and a literal-zero PCR
12, commit its keyslot and token, and only then destroy every other td
keyslot and token, a surviving first-boot one included (td-protector
"Transitions"). Its release is first proven on the next boot, and the
recovery keyslot remains, so a failure returns to recovery. Recovery
without that confirmation boots once and runs no plan, leaving the
header, orphans included, unchanged. Nothing reseals automatically,
because that would adopt a changed boot chain without its owner's
decision. The live medium can open the volume with the recovery key for
data access.

The recovery key is 128 random bits read from `/dev/random`, encoded in
grouped decimal digits with a check digit per group so that entry does not
depend on the keyboard layout ([td-protector](../../td-protector/DESIGN.md)
"Recovery key" owns the encoding). Its keyslot passphrase is the 48 digits
without separators, so stock cryptsetup opens the volume with it from any
medium when given the 48 digits alone; only td's own entry tolerates
separators between groups. The installer displays it once on its completion
screen, as its groups and as a QR code of the 48 digits a phone can keep
(INSTALLER.md "User flow and authority"), asks the person to say it was
kept, and stores no copy. Completion waits for that acknowledgement, and
so does the disk's partition table: until it the disk carries none, so
firmware boots nothing from it. If the installer is lost before it, the
installation is withdrawn like any failure after layout (DESIGN.md
"Device-bound formatting"), because recovery cannot be declined in this
tier. The acknowledgement is the person's word, not a proof: nothing
checks that the key was written down or scanned correctly, and the
review and the key's own page say plainly that it is the only way back.

Scanning the code hands the 48 digits to the phone: its scanner may keep
a history, and the phone or its cloud backup may copy them, under
custody td does not govern. Anyone who keeps the key can open the disk
with this computer's TPM or without it, so whoever holds that phone or
account holds what the key opens. A code on the screen is also readable
by any camera in view, from farther than the digits beside it are; the
page shows both only during the recovery-key phase. Writing the digits
down keeps the key off networked devices.

No routine flow asks for any part of the recovery key to be typed. It
is typed only in recovery, when nothing else releases the volume: the
installer shows it and takes an acknowledgement, and the device-bound
and unencrypted tiers never ask for it otherwise. Where a protected-tier
operation below still names the recovery key as its only proof (the TPM
shape's management requests without a fido2-recovery token, and
td-login/TOKEN-LOGIN.md's disk proof on such a machine), that is an open
item against this rule, not a routine flow: the increment that offers
such an operation as routine must give it a proof that is not typed, an
enrolled security key's assertion among them, or present it where it is
offered as a recovery operation. Neither is implemented yet.

The installer seals the first-boot protector on the live medium under
td-protector's first-boot policy. Sealing reads no PCR, and TPM2_Create
does not evaluate the policy, so the seal does not depend on PCR 12's
value at that moment. The installer never unseals that protector. On a
machine with a TPM device that has a SHA-256 bank, the only one the
installer seals on, the live selector has already capped PCR 12
(MEDIA.md "Live boot"); the encrypted-installation oracle ("Acceptance
evidence") boots its own test initramfs, not the live selector. After
sealing and before declaring success, the installer verifies that the
recovery keyslot and the first-boot keyslot each open the volume
(`test`), the latter with the secret it still holds. It then reads the
token back from the header through td's reader and runs td-protector's
`verify_first_boot_object` on it: the sealed object's public authPolicy
equals the PCR-12-at-zero policy computed in a trial session, and the
TPM loads the sealed object under the storage primary. The first-boot
protector's first TPM release is therefore on the installed first boot,
and the recovery key the person said was kept covers its failure. The
review discloses that the recovery key is the only way back if the TPM,
firmware measurements or boot chain change.

On a device-bound volume a changed selector, including one written by
td's selector update ("Selector update"), reaches recovery and its
confirmed reseal.

TPM bus interposition is an invasive hardware attack, outside Scope; this
tier's unseal sessions need not be salted or encrypted. The protector
formats and policies are disk-specific: td-protector
([td-protector/DESIGN.md](../../td-protector/DESIGN.md)) carries the
policies, protector secret and release cap that the installer and
selector share. It runs over the td-tpm client crate shared with
td-secret, but not over td-secret's application-secret formats.

Without a usable TPM 2.0, the installer offers no device-bound volume and no
passphrase substitute. A usable TPM has a SHA-256 PCR bank, and the live
boot shows PCR 4 and PCR 9 measured. The review discloses that storage will
be unencrypted, and installation proceeds only under that disclosed plan.
The service chooses for itself, with no operand: device-bound only when
this probe passes and the live system shows a keyboard console,
unencrypted with the disclosure otherwise, and it refuses neither
("Activation"). Where it would choose device-bound, the person may
choose unencrypted storage instead on the review; nothing can ask for
device-bound storage where the probes failed.

Upgrading to the protected tier re-encrypts the volume to a fresh volume
key, drops the device-bound protector and keeps the recovery key as the
recovery protector, its keyslot rewrapped ("Re-encrypting upgrade").
The rotation is required, not a precaution: the device-bound volume key
was released to TPM possession alone on every boot, so anyone who held
the machine and its TPM before the upgrade could have taken it, and no
new protector would protect a key already taken. Re-encryption defeats
retained copies of the old key and header for what the volume holds
afterwards, not old ciphertext an SSD keeps in stale flash pages; it
does not remove persistence left by anyone who was root on the
device-bound system, which with automatic login and physical update
installation (`I`, which installs a locally built system) is anyone at
the keyboard. Such prior compromise is outside Scope, so a
protected-tier claim on an upgraded volume is no stronger than the
device-bound system's integrity before the upgrade.
