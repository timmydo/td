# Selector update

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

`td-install storage-operation`'s `selector-update` replaces the ESP's
`EFI/BOOT/BOOTX64.EFI` and `EFI/BOOT/INITRD` with the running
deployment's kernel and a selector prepared from the running root's
stock template (`/lib/td-boot/selector-initramfs.cpio`) by
`prepare-selector`'s rules, with the volume UUID of `td.volume=`; on a
protected
volume, and for the upgrade, the prepared selector also carries
`etc/td/boot-measurement` (DESIGN.md "Selector deployment measurement
prerequisite"). Under Secure Boot the pair is the signed image and
`TDCONFIG` instead ("Firmware authentication"). It runs only from a
`current` deployment that was acknowledged, with no pending attempt, so
the kernel and template come from a deployment known to boot; both are
read from the verified deployment through the held volume and checked
against its manifest.

td's bounded FAT32 code, the std-only sibling crate `td-fat` that
td-install and td-boot share (td-fat/DESIGN.md), admits the held disk's
ESP, the td layout's first GPT partition, only when its `EFI/BOOT`
directory's first sector holds every entry the update touches, as td's
layout writes them, and its free clusters hold the new files beside the
old ones; otherwise nothing is written. Clusters allocated in the FATs
but reachable from no directory entry, an earlier interrupted update's,
are freed first. Each commit is one write of that directory sector, synced,
after the new data is written and chained in both FATs and synced; the
old chains are freed after it. Every entry a commit changes lies in the
sector's first 512 bytes (td-fat/DESIGN.md), so the commit assumes the
device writes one 512-byte unit whole on power loss, whatever sector
size the volume claims. NVMe's AWUPF covers at least one
block; SATA and eMMC devices state no such unit, so the assumption is
unproven there, and evidence for a device class is a power-cut series
on it (a virtual disk cannot provide one) or its documented atomic
write unit. The review discloses it.

The update takes one of two forms:

- **Direct**, on a device-bound volume, during the upgrade, and on a
  FIDO2-primary volume, where release binds nothing td could predict:
  the running system writes the new pair and commits it, both entries'
  first cluster and size in the one sector write. The next boot of a
  device-bound volume reaches recovery and its confirmed reseal.
- **Staged**, on a TPM-primary volume, in three phases:
  1. **Stage.** The running system writes the new pair as
     `BOOTX64.NEW` and `INITRD.NEW` and adds both entries in one sector
     write, after removing any earlier staged entries. The consent
     screen says the next boot asks for the PIN and completes the
     update.
  2. **Pre-seal**, at the next boot, before the cap, by the installed
     selector after a PIN release. It reads each staged file once with
     `td-fat`, computing in that one pass the digests every later step
     uses: `BOOTX64.NEW`'s SHA-256 and Authenticode SHA-256 and
     `INITRD.NEW`'s SHA-256. It checks nothing yet: before the
     cap it can read no deployment. It predicts the new chain's PCR 4
     and PCR 9 from the event log ("Prediction" below) and seals the
     secret this boot released, with the PIN typed this boot under a
     fresh salt, to the predicted values and a literal-zero PCR 12. The
     object, which would share the released keyslot, stays in RAM: it is
     inert until the commit imports it, and it cannot be verified, since
     its chain is not running.
  3. **Commit**, in the same boot after the cap and before any import.
     With the volume open, the selector checks the staged pair
     against the volume's `current` deployment, whose manifest it
     verifies as it does to boot it: `BOOTX64.NEW`'s SHA-256 must equal
     that manifest's `bzImage`; and, after it hashes `root.erofs` once
     against the manifest, attaches it with td-init's `losetup` applet
     (`unsafe/td-init.md`) and mounts it read-only, `INITRD.NEW` must be that
     root's `/lib/td-boot/selector-initramfs.cpio` followed by exactly
     the archive `prepare-selector` appends with this selector's own
     volume UUID and measurement policy (the same
     `engine/src/cpio.rs` writer): the SHA-256 of those bytes must equal
     the digest the pre-seal took, so what was predicted is what was
     checked. Only then does it import the predicted object as a
     second tpm-pin token naming the same keyslot, and commit: one
     sector write points `BOOTX64.EFI` and `INITRD` at the first
     clusters and sizes the pre-seal read and hashed, never at entries
     it reads again, and deletes the staged entries; then the old chains
     are freed.

  Any check failure (another kernel, another template, another
  appended archive, a deployment that is not `current`) discards the
  object and deletes the staged update in one sector write, with a
  console line naming the check; an older selector therefore never
  installs. Nor does a staged update across the removal of deployment
  signing (DESIGN.md §6): a selector that carried a deployment key
  rebuilds its appendix with it, a keyless one without, so a pair staged
  for the other does not match and is deleted. A failed prediction with
  every such check passed keeps the staged update and retries the pre-seal at the next
  PIN boot, recording the retry in an `update-retry` token that binds
  the staged pair's digests under a tag HKDF-SHA256 derives from the
  volume key (info `td/disk-protector/update-retry/v1`, a zero byte and
  the volume UUID), so it cannot be forged on the ESP or the header.
  When the retry's prediction fails again, its authenticity checks pass
  and that token verifies for the same pair, the console offers to
  complete the update anyway, saying that the machine restarts at once
  and the next boot will show the chain warning once and ask for a
  security key or the recovery key, which is expected; exactly `update`
  commits without a predicted object and reboots immediately, so the
  warning boot happens while the owner is present, and any other answer
  deletes the staged update. The commit and the deletion remove the
  retry token. Someone with firmware access can still force the two
  prediction failures (a one-time boot entry that fails and returns logs
  a refused event), which costs the owner one token or recovery-key boot
  they are present for. The boot after a commit releases with the
  predicted object and the PIN, and its plan retires the other tpm-pin
  token; its keyslot stays, named by the one that released. A
  misprediction fails the chain check, shows the warning, and needs a
  token or the recovery key and a reseal, which retires both objects.

  **Prediction.** The selector mounts securityfs and reads the TCG
  event log as Linux presents it, the firmware's crypto-agile log with
  the final-events table appended, at most 1 MiB.
  It requires the Spec ID event to come first, at version 2, and to
  list SHA-256 with a 32-byte digest, every later event to carry digests
  only of listed algorithms, SHA-256's among them, and the log to end at
  an event's end. It takes each event's SHA-256 digest, skips
  `EV_NO_ACTION` events, which extend nothing, and replays PCR 4, PCR 7
  and PCR 9 from zero. PCR 9 then takes td's own extensions, which
  follow ExitBootServices and so are in no firmware log: under Secure
  Boot the configuration event ("Firmware authentication"), whose digest
  the selector recorded when it extended it; until Secure Boot
  enrollment exists td extends nothing there. Each replay must equal
  the PCR as read. It refuses a log whose events may not recur at the
  next boot: an `EV_EFI_ACTION` "Returning from EFI Application from
  Boot Option" in any PCR (a boot attempt that failed or returned), more
  than one `EV_EFI_BOOT_SERVICES_APPLICATION` in PCR 4 (a boot menu,
  shell or one-time boot entry that ran before the selector), or any
  PCR 4 event but the calling action "Calling EFI Application from Boot
  Option", the separator and that one application, each of the three
  exactly once. It requires that application's digest to be the
  Authenticode SHA-256 of the running `BOOTX64.EFI`, computed as EDK2
  measures an image (the PE/COFF hash, then the bytes after the last
  section but the certificate table), and exactly one PCR 9 event, the
  EFI stub's `EV_EVENT_TAG` "Linux initrd", to be the running `INITRD`'s
  SHA-256; nonempty load options would add the stub's second PCR 9
  event and are refused. These refusals also catch ordinary machines:
  EDK2 logs the returning action and a second calling action when an
  earlier boot option fails (a network entry first, or a stale one), and
  AMI firmware's automatic entries carry optional data the stub measures
  as load options. On such a machine every staged update fails its
  prediction and completes only through the retry's `update`. The remedy
  is td's own boot entry first in `BootOrder` with empty optional data;
  td-install writes no boot entry today (it boots the removable-media
  path, DESIGN.md), and writing one so is owed with increment 8i's
  efivarfs. Replaying with the staged files' digests in
  those events gives the predicted PCR 4 and PCR 9; PCR 7 keeps its
  value. td-boot's `eventlog.rs` and `authenticode.rs` hold this, tested
  over logs OVMF recorded under td-vmm with td's one-bank TPM and,
  for several banks, earlier under QEMU and swtpm
  (`td-boot/tests/eventlog`); no
  hardware machine's log is recorded yet. The kernel pins `SECURITYFS`,
  which `TCG_TPM` only implies, and `SECURITY`: Linux 7.2 registers
  securityfs from the LSM framework's initcall alone. The LSM framework
  is built only to provide securityfs for the event log, with no
  security module active: every LSM, `BPF_LSM`, the network and path
  hook sets and `INTEGRITY` (default on once `SECURITY` is) are pinned
  off, `CONFIG_LSM` is empty, and only the capability module, which runs
  without `SECURITY` too, is ordered. The kernel recipe's configuration
  check holds each of these, so no later change drifts them.

| Interrupted | ESP and header after | Next boot |
| --- | --- | --- |
| Staging, before its sector write | old pair, leaked clusters | ordinary; the next update reclaims |
| After staging | old pair, staged entries | pre-seal and commit |
| Pre-seal, or after the cap before the import | unchanged | the same again |
| After the import, before the commit | old pair, two tpm-pin tokens | old object releases; plan retires the predicted token; pre-seal again |
| After the commit, before freeing | new pair, leaked clusters | predicted object releases; the next update reclaims |
| Deleting a staged update | old pair, with or without staged entries | ordinary, or the same deletion again |
| Direct, before its sector write | old pair, leaked clusters | ordinary; the next update reclaims |
| Direct, after it | new pair | the changed chain's path |

No previous selector is kept; a selector that does not boot is repaired
from the live medium, by hand.

**Implementation.** td-boot's `selector_update.rs` holds the pre-seal
and the commit, and td-protector the seal (`protected_release`'s
pre-seal hook) and the token steps (`protected_plan::predicted_import`,
`retry_write` and `retry_remove`, run by `write_tokens` after one
confirmation of td-luks's metadata). Before item 9 only root running
the storage worker by hand, or someone writing the disk, stages a pair.
They read:

- The pre-seal runs only after a TPM PIN release, in the TPM-primary
  shape, before the cap. The ESP is the pinned partition's disk's
  first GPT partition, `td-esp` of the EFI System type, found through
  sysfs and engine's `gpt::locate` as td-install finds it, and held
  open read-write to the commit. It mounts securityfs itself (an
  existing mount is no failure), reads the log, and reads PCRs 4, 7
  and 9 in one command. A staged pair td-fat cannot read is left as it
  is, and the boot goes on. An ESP the selector cannot locate, or one
  td-fat refuses, shows no staged pair and prints nothing, since the
  worker stages only through the same admission. The initramfs is
  hashed as it is read; the kernel is held whole for Authenticode.
- The commit runs once, after `finish`, inside the boot's deployment
  selection: with the volume mounted (read-only, or writable where an
  earlier unmount failed) and only read, and the deployment to
  boot already verified, just before that deployment's handoff,
  on whichever path the selection took. It reads `current` from that
  mount. The loop it binds `current`'s `root.erofs` on stays bound until
  the handoff, since td-init has no detach. It commits only when the
  TPM PIN released this boot: a pair read before a PIN whose keyslot
  did not open waits.
- "Any check failure" is a `current` the selector cannot verify as it
  does to boot it (no `current` link, a malformed manifest, a
  `root.erofs` that does not hash to it, a root without the template)
  and either digest that differs. A `current` that cannot be reached for
  another reason (the loop or its mount) keeps the staged update,
  writing nothing.
- Only a prediction that failed this boot, the running pair unreadable
  included, takes the retry path, so `update`'s warning is true when
  it shows. A prediction that held but left no object at the commit (a
  seal the TPM refused, or one `finish` discarded) keeps the staged
  update and any retry token as they are, for the next PIN boot. The
  retry token is written in place of the header's own when there is
  one, so a forged or stale token is replaced, never offered.
- `finish` hands the predicted object on only beside a lockout this boot
  took or proved, whose token on the header read at release verifies
  under the volume key for the object's primary, and the import checks
  that anchor again on the header it writes: the reseal's rule ("Lockout").
  A first take anchors the next boot's object, not this one's. On a TPM
  whose lockout td can neither take nor prove, every PIN boot discards
  the object; the prediction holds, so `update` is never offered, and
  the update stays staged while the running selector keeps booting and
  each PIN boot says why. Staging again replaces it to the same end.
  The exit is the lockout's own: clear the TPM from firmware and
  re-enroll it ("Protector management"), after which the confirming
  boot takes the lockout, the next boot's reseal sets a PIN, and a PIN
  boot after it commits.
  The worker does not refuse to stage there: it holds no volume key, so
  it can see only that a lockout token exists, not that it verifies.
- An import the planner refuses (the header holds other than the one
  tpm-pin token that released, as a cut commit leaves it, or no anchor)
  keeps the staged update for the next PIN boot, whose plan retires an
  extra token first; a commit's sector write that fails after the
  import is the table's row for it.
- A commit removes the retry token before its sector write and goes no
  further when that removal fails, the update kept: a token left behind
  verifies for the same pair staged again. A deletion removes it first
  too, and deletes whatever the removal did.
- td-fat says where a commit failed: before its sector write, the
  update kept; at it, or after it while freeing the old chains, the new
  pair committed or possibly so. `update`'s restart follows either of
  the last two, and an import's commit reports either and boots on, both
  selectors having a token.
- The `update` answer is read through secret-line without echo, as every
  selector entry is, and only exactly `update` completes.

**Threat and limits.** Staging needs root on the running system and
physical consent. Anyone who can write the ESP can also stage files, but
the predicted object leaves RAM only after the pair is checked
against the volume's `current` deployment, so a forged staging gains no
seal and no installation, and an older selector is refused.
Between the import and the next boot the old chain's object stays
valid, which lets that genuine chain boot once more.
