# Acceptance evidence

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

Use disposable virtual disks and a software TPM: the installation and
boot oracles run on td-vmm with td's own TPM (td-vtpm). No test touches
an operator's disk or enrolls their hardware.

For the device-bound tier, install under UEFI firmware that measures into
that software TPM; each oracle's firmware must attach it. Require a real
encrypted read/write roundtrip and reboot persistence with no interaction,
and a first-boot transition interrupted between its keyslot, token, test
and destroy steps (td-protector "Transitions") that completes on the
next boot. A changed selector image,
initramfs or load option and a cleared or different TPM must refuse release
and reach the recovery flow, where the recovery key opens the volume and a
confirmed reseal restores unattended boot. An unseal after the PCR 12 cap
and the live medium booted on the installed machine must both refuse
release. Install without a TPM and show the unencrypted disclosure in the
consented plan. Record ciphertext/header checks and the absence of the
volume key, protector secrets and recovery key from the ESP, logs, scratch
artifacts and command lines.

The encrypted-installation oracle, `td-recipe-eval
native-install-encrypted /absolute/path/to/td-vmm`, is an integration-tier
step. It boots on KVM through td-vmm, whose TPM is td's own (td-vtpm),
fresh for each leg; no host TPM or emulator is involved. Its guest drives
the service, with that TPM, a display device and the PS/2 keyboard
attached so that its plans are device-bound, onto a
disposable disk whose two table ranges hold a valid GPT the host seeded,
as both of its peers: it fetches the recovery key once, requires a
second ask refused as sent and an acknowledgement naming another review
refused as stale with the phase continuing, and acknowledges the key. Reaching the
phase is the evidence of verifying boot's checks, the token read back
from the header td-luks wrote through td's reader and the TPM's
verification of the sealed object among them; in the phase both of the
disk's table ranges, which held the seeded table when the service
started, must read zero. After completion it opens the volume with the
recovery key, where a mistyped key fails, and requires the published
deployment and the settings inside; the host independently parses both
LUKS2 header copies and, through td-engine's GPT reader, the table,
whose volume partition must be whole 4 KiB encryption sectors, and
checks the ciphertext (no Btrfs superblock or staged plaintext in the
data segment, which starts zeroed, so it claims no erasure). The
recovery key must appear nowhere on the whole disk (ESP, header and
ciphertext alike, read after the clean page cache is dropped), nowhere
in the opened volume's plaintext, on the console or in any
`/proc/*/cmdline` sampled while the service ran, and the service leaves
no workspace. The protector secret never leaves td-install, so the
oracle cannot look for it; it requires instead that every sampled
td-luks command line is exactly one of td-install's documented
argument lists, that its environment is empty, and that `format` and
`add-key` were among those sampled, the two invocations the host
requires to have been seen. Sampling may still miss a short-lived
process, so it is not proof that no other process carried a secret. It
derives the destination's partition devices from the kernel's block
inventory, never from `/dev/vda` literals. A leg cut off in the
recovery-key phase leaves both table ranges zero; its storage-choice
legs follow below. The installed system is not booted: its release is
the boot oracle's.

The boot oracle, `td-recipe-eval native-boot-encrypted
/absolute/path/to/td-vmm`, is the integration tier's step after
`native-install-encrypted`. Its legs are the device-bound requirements
above, except the no-TPM disclosure, which `native-boot-live` proves by
installing (`native-install-encrypted`'s no-TPM leg reviews and
withdraws); `native-boot-live`, which attaches no TPM, also keeps proving
the live selector's skip. A fresh TPM state file, which td-vmm
manufactures as a new TPM, stands in for a cleared or different TPM: a
cleared TPM's new storage primary seed has the same effect on these
policies, since no protector sealed under the old primary loads. There
is no test-only selector build: the oracle boots the selector td ships.
The unseal after the cap is the deployment initramfs's defence-in-depth
attempt ("Boot and authority boundaries").

It installs as `native-install-encrypted`'s installed leg does, with one
difference: after the guest's checks it writes the recovery key's
digits to td-vmm's COM2 (`/dev/ttyS1`), which exists only when the host
attaches its private side file and is never the console. The host
requires that file to hold exactly the 48 digits, so nothing else,
firmware output included, reached it; it keeps the key in memory and
deletes the file. Every later boot runs the same firmware code from a
fresh copy of the variable template. Unless a leg says otherwise, it
runs under the installed machine's TPM state with only the installed
disk, or a copy of it, attached. The exceptions are these: the live leg
attaches its medium over USB; the fresh-TPM leg runs under a new TPM
state; the header-state and inspection guests boot a fixture ISO beside
the disk; and the inspection guests attach no TPM. The installed
system's boots attach no sound device.

- **First boot.** It must print the first-boot token's release, the cap,
  the six transition commits in plan order, and the volume opened with
  keyslot 2 as the `td-selector` mapping. After the selection, the
  deployment initramfs's post-cap check must report a policy refusal of
  the device-bound token, and the system must acknowledge boot success.
  The account's serial shell writes a file into its home.
- **Second boot.** It releases the device-bound token with no
  interaction and tests keyslot 2. The shell reads the file back from
  the same home.
- **Host check after the second boot.** The host parses both header
  copies: keyslots 0 and 2, and one device-bound token, 1, on keyslot 2.
  The data segment must hold neither a plaintext marker nor the file's
  contents.
- **Interrupted transition.** Four legs boot copies of the disk as
  installed. td-vmm cuts power itself (`--cut-at`) at the newline of
  the console line reporting the keyslot, token, test or destroy commit
  (steps 2 to 5), before the guest runs on. The header is read as
  td-luks and td's reader read it: the newer checksum-valid copy, with a
  torn copy or one a write behind reported. Each cut must leave exactly
  its own commit's state (the token and test commits leave the same
  header); a later state means the cut was not exact and fails the leg
  at once. The next boot must finish a transition and bring the system
  up with one device-bound token on a keyslot other than 0.
- **Live medium.** The production live medium boots on the installed
  machine, with the same TPM state and the installed disk attached
  read-only. It must cap PCR 12 before booting its own deployment, with
  no release line, and the live system then reports its health; the
  disk must come back byte for byte unchanged.
- **Constructed header states.** A guest booted with the recovery key in
  its initramfs uses td-luks on the converged volume to build three
  states:
  - an orphan keyslot 1;
  - a superseded device-bound token 2 (the same sealed object) on its
    own keyslot 3;
  - a first-boot token 0 whose keyslot td-luks then killed, leaving
    it naming none.
  The next boot must release tokens 1 and 2, test keyslot 2, retire
  exactly those three states in any order and converge, and bring the
  system up.
- **Changed chain and fresh TPM.** These legs boot copies of the
  converged disk:
  - `\EFI\BOOT\BOOTX64.EFI` with its PE time stamp moved, found
    through the ESP's FAT;
  - `\EFI\BOOT\INITRD` with one cpio mtime digit moved;
  - a firmware boot entry carrying a load option, which the selector
    kernel's printed command line must show (and every other leg's
    must not);
  - a fresh TPM state.
  Each must refuse the device-bound token (by policy, or at load for the
  fresh TPM), close the cap, release nothing and reach the recovery
  flow. The host answers its secret-line prompts over the serial
  console, three key prompts in turn:
  - an entry the recovery-key codec refuses, which prompts again;
  - a well-formed wrong key (one group's value moved and its Damm check
    digit made again), which keyslot 0 refuses, prompting again;
  - the recovery key, which opens keyslot 0.
  The console must never show the key. Then comes the reseal warning
  and question. The selector-image leg declines: the system boots once
  through keyslot 0 with the header unchanged. The other three confirm:
  - the reseal's commits run;
  - it reports its new keyslot;
  - the header holds keyslot 0 and one new device-bound protector;
  - the deployment initramfs refuses that protector after the cap;
  - the system boots;
  - the next boot of the same changed chain or TPM releases the new
    protector with no interaction.
- **Inspection.** A guest booted with the recovery key and every
  console the host kept, the installation's included, takes the volume
  key with `volume-key DEVICE FILE` into RAM. It requires the volume
  key (raw and hexadecimal) and the recovery key nowhere: not on the
  whole disk (read after the clean page cache is dropped), not in the
  read-only opened volume's plaintext, and not in those consoles. The
  volume key never leaves that guest's RAM. The interrupted,
  header-state and changed legs run the same guest, without the
  consoles, over each disk copy they booted,
  before deleting it.

Every console is captured whole. In the installed system's boots and
the wizard's live session, td-vmm writes each console byte as it is
transmitted to a log file the host created, under a byte ceiling that
fails the boot rather than truncating it, and at the boot's end the
host copies the log to a private file it creates exclusively. In the
boots of a fixture medium (installation, reinstall, header states,
inspection) and of the live medium on the installed machine, the host
writes every byte td-vmm sent on its console socket, those after the
marker included until td-vmm's output closes, to a private file it
creates exclusively; a console over the capture's ceiling fails the
boot. The host reads, removes and scans each file as raw bytes. Those
writes and the ceilings make the capture whole; the boot loop's bounded
text tail serves only diagnostics and the leg's line checks, and
requiring the capture to hold that tail is a sanity guard rather than
proof. The final inspection guest's own console is checked only for the
recovery key, since the volume key never leaves that guest's RAM for
the host to look for.
Each capture is checked for the recovery key before the host keeps it:
its digits alone, and its groups joined by hyphens or by spaces. Each
medium that carried the key is deleted when its boot ends, and the
host zeroes the buffers it built that medium from. The ISO writer's own
copies and the host's process memory are not otherwise cleared.

The oracle can search only for keys it holds: the recovery key, and the
volume key it takes inside the inspection guest. The protector secrets
never leave td-boot inside the selector, so it cannot search for them
on the disk or in any console, as the encrypted-installation oracle
cannot for td-install's. And it builds no test-only selector, so it
cannot sample the selector's td-luks command lines as
`native-install-encrypted` samples td-install's: neither the protector's
`open` and transition commands nor the recovery flow's `td-luks open`
with the recovery key. Instead, td-protector's td-luks runner tests pin
that each argument list is spelled exactly, that a child gets no
environment, and that no key appears in argv.

The evidence for "Keyboard console" and "Activation" extends both
oracles. `native-boot-live`, which attaches no TPM, keeps proving the live
selector's skip, and its review must name unencrypted storage for want
of a TPM, with the keyboard console found (`disclosure=no-tpm`); its
consent prompt must show exactly `UNENCRYPTED STORAGE, AUTOMATIC LOGIN`
among its rows, and it installs and boots. It is the evidence that a
machine without a TPM installs unencrypted with that disclosure in the
plan consented to; `native-install-encrypted`'s no-TPM leg only reviews
and withdraws. td-init's tests drive the two-line order through scripted
lines (the first to complete is read, a partial entry on the other is
discarded, a skipped line, no line, end of input on either, a line whose
prompt write would block or is short finished on `POLLOUT` while the
other reads, a hard write error dropping a line, one terminal under two
names saved and restored once), and the keyboard-console probe's tests
run over fixture sysfs trees (a bound and an unbound fbcon, a dummy
console alone, key bitmaps with and without each needed bit, interior
zero words, over-long and malformed attributes).

- **Default wizard.** `native-boot-encrypted` has a leg that boots the
  production live medium as optical media with td's TPM, a display
  device and the PS/2 keyboard attached, and drives td-setup with
  physical keys as `native-boot-live` does. The default wizard from
  USB media is a known gap: td-vmm's live wizard driver attaches the
  medium as optical media, and `native-install` covers installation
  from USB media. The review must name
  device-bound storage, its
  evidence line the disclosure set its page shows
  (`disclosure=device-bound`; td-setup's review tests pin each set's
  text), and td-authd's consent summary the same storage. It first opens
  the prompt and presses Escape on it with the target unwritten, and
  requires the screen closed and td-setup back at its settings with the
  target still unwritten: Escape before commit declines. It then reviews
  again and consents, and after Enter presses nothing: the compositor's
  returning notice must show in the attention screen's notice row, pixel
  for pixel, with no installed notice before it, and the screen must
  then close by itself within 30 seconds (td-compositor/DESIGN.md
  "Physical installation confirmation"). The completion page must then
  show the key. The host learns the key only from that page's pixels, by
  td-vmm's screen socket, never from a console or an evidence line. Its
  reference glyphs are the ten digits drawn by td-ui's own rasterizer
  (`Face` over the `jetbrains-mono-nerd-font` recipe's face, in the
  style and cell size the page draws the key in), as `native-boot-live`
  draws the status bar's expected text (`update::BarText`); each
  digit cell must match exactly one of them, the row found by its seven
  hyphen cells at either scale td-setup may draw; the QR code beside it
  is black and white, never the key row's ink. It then says the key is
  kept with physical keys, typing nothing of it. A misread fails closed:
  a cell matching no digit, or more than one, fails the leg at once, and
  a key read wrong but well formed fails the leg's last step, which
  retires the disk through the inspection guest, opening the volume with
  the key read. The installed disk then boots through
  firmware twice with nothing typed, as "First boot" and "Second boot"
  require.
- **Storage choice without the operand.** `native-install-encrypted`'s
  guest drives the service with no operand. With td's TPM, fresh for each
  leg, and a display device attached its plans are device-bound and its
  legs run as above. Its no-TPM leg requires an unencrypted review naming
  the missing TPM. Two legs with the TPM require an unencrypted review
  naming the missing keyboard console, and install unencrypted: one with
  no display device (no `--screen`, so td-vmm presents no VBE framebuffer,
  OVMF has no GOP and simpledrm none to bind), so that no framebuffer
  console binds, and one with a display device but no keyboard (no
  `--keyboard`, so the i8042 ports read 0xff and Linux finds no
  controller, though the FADT still declares one, as it does on every
  td-vmm machine) with no USB or virtio keyboard attached. The guest
  records every review's storage and probe findings on the console, and
  the host requires exactly the expected one; it then reads an
  unencrypted leg's image itself: the installer's GPT, and a Btrfs volume
  with the reviewed identity and no LUKS2 header. The no-TPM leg
  withdraws its review and leaves its disk unchanged. Each leg's TPM
  state is removed with its disk.
- **Recovery on the VT.** Every installed boot has td-vmm's display
  device and PS/2 keyboard. The changed-initramfs leg answers its three
  secret-line prompts and the reseal question on the VT, as scan codes
  through td-vmm's keyboard socket, typing nothing on the serial line. Its serial
  capture must hold the entry line and every prompt, which shows the
  serial line was offered each, and never the key. The other
  changed-chain legs answer on the serial line with the VT idle.
- **Prefix.** Every `native-boot-encrypted` leg passes with `console=tty0`
  in the built-in prefix, its serial capture and typing unchanged.
For the protected tier, require a real encrypted read/write roundtrip and
reboot persistence; wrong PIN, missing token and changed boot measurements
must refuse release. Verify PIN retry limits across process restart, a
different TPM, primary-token loss, and recovery with the original TPM
unavailable. Exercise both primary methods, interrupted
formatting/enrollment, key replacement, update, failed-candidate rollback,
and the complete selector-to-session path with one interaction. Record
ciphertext/header checks and absence of plaintext secrets in scratch
artifacts. Prove that recovery cannot silently log in, lock cannot be
bypassed, and injected input or a replayed approval cannot authorize an
operation. Hardware FIDO2 interoperability evidence is required in addition
to mocks.

Increment 8's evidence, by sub-increment:

- **8h.** `td-recipe-eval native-boot-protected
  /absolute/path/to/td-vmm`, a step of `check integration` like
  `native-boot-encrypted`. Each machine's TPM is td-vmm's `--tpm` on
  its own td-vtpm state file (td-vmm/DESIGN.md, td-vtpm/DESIGN.md).
  Its FIDO2 tokens are host-side virtual authenticators that td-vmm
  presents as USB HID FIDO devices on its xHCI, one per socket the host
  serves, so the shipped selector and the running system see them as
  hardware keys behind xHCI; their CTAP state machine is the virtual
  authenticator (td-secret/DESIGN.md, "Virtual authenticator", then
  td-fido's), with its test-only ES256 signer and persistent state,
  which the host evaluator compiles as a host check source. Because the
  host holds each virtual credential's secrets, it can compute every
  hmac-secret output and derived passphrase, and it searches for them
  as it searches for the recovery key. It installs device-bound as
  `native-boot-encrypted` does, seeds an enrolled login record as
  `login-desktop` does, attaches a display, and runs these legs:
  - **Upgrade, TPM primary.** Phase 1 through its own path
    ("Re-encrypting upgrade", Phase 1: td-authd's physical consent,
    which the host answers on the attached display as the other consent
    oracles do; no root login exists,
    `applications/privilege-separation.md#elevation`) with token A as
    recovery; the upgrade boot with A, the PIN twice and the recovery
    key; reencryption's progress, with journal resilience on the virtual
    disk, which states no atomic write unit; then the host parses both
    header copies (tpm-pin, fido2, recovery-key and lockout tokens and
    their keyslots, no device-bound token, no `td-upgrade` token),
    requires the recovery key still to open the volume, and requires
    every data-segment sector to differ from its copy taken before the
    upgrade. The inspection guest takes the new volume key, which must
    differ from the old one it took before.
  - **Interrupted upgrade.** Copies of the disk cut at each row of the
    upgrade's crash table, inside reencryption at three points; each
    next boot converges to the same header shape and the system boots,
    the U5 copy with the PIN alone.
  - **PIN boot and one interaction.** The PIN alone releases; the first
    frame, read as the compositor's state through td-ctl rather than
    from pixels, is the session, not the lock surface;
    `Super+l` then locks. The record copied back into `/run/td-admit`
    by root within 300 seconds after consumption, followed by a restart
    of the paired pair, leaves the lock surface.
  - **Wrong PIN and lockout.** Wrong PINs lower the console's count; 32
    lock the TPM out; the lockout persists across a td-vmm restart on
    the same td-vtpm state file; token A then releases as recovery, the
    first frame is the lock surface, and the console reports the count
    and resets it, so the next boot takes the PIN.
  - **Predicted update.** `selector-update` from an acknowledged
    deployment; the next boot asks for the PIN, pre-seals and commits;
    the boot after it asks for the PIN alone and retires the old
    object. A staged `INITRD.NEW` built from another template with the
    correct appended archive is deleted after the cap and the next boot
    asks for the PIN on the old chain.
  - **Changed chain, fresh TPM, no TPM.** A changed `INITRD`, a changed
    `BOOTX64.EFI` and a load option each print the warning before any
    prompt and ask no PIN; token A releases, the reseal is confirmed
    with a new PIN and verified before the cap, and the next boot takes
    that PIN. The recovery key does the same. A fresh td-vtpm state, a
    new storage primary, prints the warning and the TPM line; token A
    releases, no reseal is offered and no lockout taken, naming the
    other primary, and the header is unchanged; TPM re-enrollment,
    requested under token A on the running system, is confirmed at the
    next boot by token A, which retires the stale tokens and takes the
    new TPM's lockout; the boot after, by token A, offers the reseal,
    and the next boot takes that PIN. With no TPM attached token A
    releases and the console says the cap was skipped.
  - **TPM td cannot prove.** On the same td-vtpm state, whose lockout td
    took, the inspection guest removes the header's lockout token; on a
    changed chain the reseal is refused by the pre-cap rule before any
    new PIN, naming the reason, and token A and the recovery key still
    boot. On a fresh td-vtpm state whose lockout authorization the host
    set to a value of its own before the boot, running td-tpm's command
    against td-vtpm in process, TPM re-enrollment is refused, naming the
    reason.
  - **Tokens.** An unenrolled token C is refused as not enrolled; two
    keys at once and none are refused; a no-PIN assertion opens nothing.
  - **FIDO2 primary.** A second installation upgraded with A as primary
    and B as recovery: A's boot is admitted and B's is not.
  - **Recovery on an unenrolled login state** (the disk proof). With
    the protected marker present, root removes the login record; a
    recovery-key boot starts locked; the next PIN boot's first frame is
    the session, where a key is enrolled with the recovery key typed as
    the disk proof, and a second attempt without a proof is refused.
  - **Management.** The recovery key, authorizing, adds token B; B,
    authorizing, adds C and removes A; A is then refused and the header
    holds no keyslot for it; a PIN change requested on the running
    system takes effect at the next boot, the old PIN refused after it;
    a TPM clear requested and confirmed leaves the next boot asking for
    a token; a removal below the minimum is refused.
  - **Rollback.** A pending deployment that fails its attempts falls
    back to `previous` with no new PIN or token asked.
  - **Inspection.** Neither PIN, any derived passphrase or hmac-secret
    output, the lockout authorization, the old or new volume key nor the
    recovery key appears on the whole disk, the ESP, the opened volume's
    plaintext, any console or any sampled `/proc/*/cmdline`, and the
    TPM traffic td-vmm recorded between the guest and td-vtpm carries no
    protector secret in clear; the record appears on no disk.
  The oracle needs from td-vmm, before it lands, the USB HID FIDO device
  on its xHCI, served from a host socket, and a record of the TPM
  command and response traffic; each is specified in td-vmm/DESIGN.md
  when it is built. td-vtpm must answer every command these legs issue;
  a command td-vtpm/DESIGN.md's table lacks is added to td-vtpm first,
  not stood in for.
  The hardware evidence follows on a discrete TPM 2.0 machine (not the
  T430s, whose TPM is 1.2), a firmware-TPM machine, and a machine whose
  TPM a Windows installation provisioned (refused until cleared, then
  admitted), with two FIDO2 keys of different vendors reporting
  `FIDO_2_1` with hmac-secret and a client PIN, and one CTAP 2.0-only
  key, which must be refused: an upgrade, PIN boots, a predicted
  update, a wrong PIN's count, each key's boot and the first frame,
  recorded in that commit's message before item 9 lands, with each
  machine's TPM event log added to td-boot's prediction tests. The
  single-sector ESP commit stays a disclosed assumption on SATA and eMMC
  devices unless that evidence includes a power-cut series on one.
- **8i.** Legs of `native-boot-protected` under td-vmm running a
  pinned OVMF Secure Boot build with SMM: enrollment's first step
  as a predicted staged update that writes the first `config` tag and
  boots with the PIN alone, then its second from setup mode with KEK
  and db left populated, replaced whole and read back;
  refusal with a missing, stale or unverifiable PCR 2 handoff and
  refusal with an option ROM in PCR 2's log (an option ROM td-vmm
  exposes on a PCI device); the sealed image booting with Secure Boot
  on after a reseal naming PCR 7; an unsigned image refused by firmware
  with no td line on the console; a replaced `TDCONFIG` booting the
  genuine selector, which warns, releases nothing to the PIN, and after
  a token release halts before selecting; a boot entry whose load
  options name `initrd=` an initramfs whose `/init` writes a marker to
  the console, which never appears while the built-in `/init`'s line
  does; Secure Boot turned off refusing the tpm-pin protector; a staged
  signed update predicted and released with the PIN alone; and a PIN
  change after which the db key signs only under the new PIN.
  These legs need, before they land: from td-vmm, SMM and a PCI
  device's option ROM; the Secure Boot OVMF build pinned under
  TRUST.md, "Guest firmware for hardware integration tests"; and from
  td-vtpm, the commands 8i adds to td-tpm (RSA signing keys, TPM2_Sign
  with them, PolicyOR and TPM2_ObjectChangeAuth), none of which
  td-vtpm/DESIGN.md's table has.
