# Device-bound formatting

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

`td-install serve` formats a device-bound volume exactly when its plan
names device-bound storage, which follows its own probes ("Activation").
No review, wizard page, request or operand can select it where they did
not allow it: the one storage choice a proposal carries is the person's
choice of unencrypted storage, which turns encryption off and never on
(INSTALLER.md "Storage choice").

The volume is formatted with exactly these parameters, the device being a
loop over the volume's extent (DESIGN.md "Device-bound formatting"):

```text
td-luks format PLAN-UUID td-system DEVICE
```

Each LUKS2 header copy is 16 KiB and the keyslots area fills the rest of
the first 16 MiB, where the data segment starts. td-luks compiles in
AES-256-XTS, 4096-byte encryption sectors, SHA-256 and PBKDF2 with 1000
iterations; its fixed profile keeps upgrades from moving this layout. The segment's size is dynamic, the rest of the
partition, which the layout ends on whole 4 KiB sectors (DESIGN.md "Disk
layout") so that stock cryptsetup opens the partition itself. Volume fit
and the minimum volume size subtract those 16 MiB from the partition's
length. The protected-tier upgrade re-encrypts online, keeping its
resilience metadata in the keyslots area (checksums, or a journal of
the hotzone), so the layout keeps no data-shift reserve. The LUKS2 UUID
is the plan's volume UUID, which the Btrfs filesystem inside and the
prepared selector also carry, and the label is `td-system`. The volume
key is generated inside td-luks from `/dev/urandom` and never leaves
it.

Keyslot 0 holds the recovery key and keyslot 1 the first-boot protector,
added with the same PBKDF parameters. Token 0 carries the sealed
first-boot protector, naming keyslot 1, in td-protector's token format
("LUKS2 tokens"). Key material reaches td-luks only through
descriptors, never argv or the environment; DESIGN.md "Device-bound
formatting" owns the mechanism.

Formatting erases nothing beyond what it writes. `format` writes the
16 MiB header area and leaves the data segment as it found it; mkfs.btrfs
and td-boot then write, through the mapping, only the blocks the new
filesystem uses and the 2 MiB mkfs.btrfs zeroes at each end of it. Every
other block of the segment keeps what the disk held before, in plaintext.
An attacker with the disk reads those earlier contents wherever the
installed system has not yet overwritten them, which just after
installation is nearly the whole volume, and can tell such blocks from
ones written since, so learns roughly how much the system has written.
The tier protects what is written after installation, not what
the disk held before it. td performs no whole-disk overwrite, discard or
drive sanitize; erasing a disk's earlier contents is its owner's separate
step before installing. The ESP and the partition table are plaintext on
every tier.

The table is written last and only after the recovery key is
acknowledged (DESIGN.md "Device-bound formatting"). A crash, power cut or lost
installer before then leaves a disk with no partition table, which
firmware does not boot. It still holds the ESP, with the kernel and the
prepared selector, and the volume: its header with keyslot 0, opened by
the unconfirmed recovery key, and keyslot 1 with token 0, whose protector
only this TPM releases; inside, the published deployment and the staged
settings and account, neither of them secret, and any carried
Wi-Fi networks (DESIGN.md "Carried Wi-Fi networks"), whose PMKs are
secret. A withdrawal also zeroes the volume's first 16 MiB, so neither
keyslot opens; a crash leaves no withdrawal behind it, and a new
installation over the disk replaces both.

After the acknowledgement the table goes down backup first, then the primary
with the protective MBR, each synced. A crash between the two leaves the
backup GPT alone, with LBA 0 zeroed and so no protective MBR. Whether
firmware then boots is its own: one that falls back to a valid backup
header may boot the installation, one that wants the protective MBR or a
valid primary treats the disk as unpartitioned. Either way the recovery
key was already shown and said kept, so a boot that reaches recovery is
one its owner can open if they kept it; nothing completes the
installation, which a new one over the disk replaces.
