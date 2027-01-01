# td-disks — extra volumes and removable media

`td-disks` mounts the machine owner's extra volumes: data disks other
than the td volume, such as a backup array or a previous system's disk
kept during a migration. Which volumes mount is per-machine state that
the session owner changes through one consented operation; nothing in
the recipe graph names a machine's disks, and nothing mounts a disk the
owner did not name. It also mounts removable media for the session
owner, without a consent, while the session is unlocked ("Removable
media" below), reads such a disk raw for the owner and, with one consent
for each write, writes an image over it ("Raw reading", "Raw writing").
And it tells how the fixed disks and the mounted Btrfs filesystems are
("Disk health").

The `no_std` crate `td-disks-model` parses volume settings and
validates and formats the table. It compiles the same
`td-disks/src/setting.rs` as the consent description. The service
owns device access, table replacement and mounting. Both mounting paths
use the model to decode source and target fields in the bounded kernel
mount table buffer. Each escape is decoded once.

The same model identifies ext4 and Btrfs from bytes, filters devices
and checks membership using caller scratch for up to 4096 IDs. Only
the IDs are sorted, so mount arguments keep discovery order. The
model uses td-btrfs-format for the shared superblock header, field
reads, CRC32C and XXH64. The formatter itself is a test dependency. Boot
shares the model's disk name parser and separately admits RAM disks.

## What a volume is

An extra volume is a Btrfs or ext4 filesystem, named by its filesystem
UUID and given a short name, its mount point under `/mnt`.

- Btrfs is identified by its primary superblock at 64 KiB, by identity
  alone: the magic, the recorded offset 64 KiB, its crc32c or xxhash64
  checksum (sha256 and blake2b are refused and reported by name) and a
  device item naming the same filesystem (its `metadata_uuid` under
  `INCOMPAT_METADATA_UUID`). Its `fsid` is the UUID every member of a
  multi-device filesystem shares; `devid` and `num_devices` say which
  member this is, and devid 0, a running replace's target, is refused.
  Node size, features and profiles are not td's to admit: td-btrfs's
  reader, which holds td's own volume to td's mkfs, is not used, and the
  kernel decides whether the filesystem mounts.
- ext4 is identified by the magic 0xEF53 at 1 KiB + 0x38 and its
  `s_uuid`. An external journal device (`INCOMPAT_JOURNAL_DEV`) is not a
  filesystem. ext2 and ext3 carry the same superblock and mount through
  the ext4 driver (`EXT4_USE_FOR_EXT2`).

FAT, exFAT, ISO 9660 and UDF, and any filesystem on USB or an SD card,
are removable media (below), not extra volumes.

Candidates are `sd*`, `vd*` and `nvme*n*[p*]` disks and partitions,
never device-mapper, md, loop, RAM or optical nodes, never a device
another block device holds (`holders/`), never a whole disk that has
partitions (its old superblock may outlive the repartitioning), and
never a device on a USB bus (reported: those are removable media).
Each is opened read-only and `O_NOFOLLOW`, and its node must be the
block device sysfs names before and after the open. Nothing is
written, scanned into the kernel, checked or repaired.

A name is 1–16 bytes of `[a-z0-9-]` not starting with `-`, so the
longest request fits the settings intake's 79-byte payload.

## State

`/var/lib/td/volumes/table` holds the table: a `td-volumes-v1` header
and one `NAME UUID KIND MODE` line per volume, at most 16, no name or
UUID twice. KIND is `btrfs` or `ext4`; MODE is `data`
(`nodev,nosuid,noexec`) or `exec` (`nodev,nosuid`). It is written only
under the exclusive `/run/td-disks/lock`, by whole-file durable
replacement (`td-fs::replace`), mode 0644. The lock is unlocked before
its file closes (`td-fs::HeldLock`). A mount or unmount that td-disks
started has the lock file as its standard input, so it keeps the lock
until it ends even if td-disks ends first; the lock is not under `/var`
because a mount that outlasts a shutdown's stop of the services would keep
that from being unmounted. A table that is not a bounded
regular file owned by root and writable only by it, or that holds any
line td-disks would not write, refuses: boot then mounts nothing and
the status says why. `/var/lib/td` and the state directory must be
root-owned and not group- or world-writable.

## Changing the table

`td-disks add NAME UUID btrfs|ext4 [--exec]` and `td-disks remove NAME`
ask td-authd, as `td-authd volume add|remove ...`, on the settings intake
hostname and time changes use (td-authd/DESIGN.md, "Extra volumes
through the protected settings intake"). The `manage-volumes` elevation
operation must grant the owner and the requester. Consent tag 42 binds
the exact canonical change; the review shows the name, the UUID, the
filesystem kind, that it mounts under `/mnt` at every boot, whether
programs on it may run (setuid bits and device nodes never apply), that
files keep their on-disk owners, and that any disk carrying this UUID
mounts. A remove shows that a busy volume is refused.
After the owner's commit td-authd runs only `/bin/td-disks apply
add|remove ...` with the same words.

`apply` takes the lock and rechecks the change against the table and the
attached devices. It decides before it does anything, and then mounts or
unmounts at most that one volume, saves the table and publishes the status:

| Change | In time | The command fails | It still runs at 45 s | The table cannot be saved |
|---|---|---|---|---|
| `add`, new | mounted, saved | nothing changed | saved, row `mounting` | unmounted again; one that still mounts goes on |
| `add`, new, but mounted as asked | saved | – | – | stays mounted |
| the same `add` again, not mounted | mounted | row `not mounted: WHY` | row `mounting` | – |
| the same `add` again, mounted as asked | nothing to do | – | – | – |
| `add` with a taken name, or of a volume or filesystem in use | refused | – | – | – |
| `remove`, mounted | unmounted, removed | stays mounted | removed, the unmount goes on | unmounted, row `not mounted` |
| `remove`, not mounted | removed | – | – | row stays |
| `remove`, unknown | refused | – | – | – |

A dash is a case that does not arise, since that change runs no command or
saves no table; it goes as in time. If the disks took longer than 45
seconds to say what they hold, every change is refused before anything is
done.

Every refusal is a note in the status with its reason, and `td-disks add`
and `remove` print it. The rows stay as the status had them. Only the same
`add` again, which tried the row's own volume, also puts the reason there:
`not mounted: WHY`, or `mounted, but not as asked: WHY`. A change that was
declined, or that found the lock taken, does and publishes nothing.

An add for whose name something is mounted already is accepted only if
that is the filesystem asked for, by kind and UUID, with every member
attached, and in the mode asked for. A filesystem that is mounted anywhere
else is refused, with the place.

The kernel ends no mount early: the time it takes grows with the
filesystem, most of all without a block group tree and after a crash, and
killing `/bin/mount` meanwhile only loses its answer. So `apply` never
stops one. td-authd ends `apply` after sixty seconds, and a person waits at
the prompt, so `apply` waits until forty-five at the latest. A mount or
unmount that still runs then goes on by itself, and the change is saved.
The answer is a success; for an add the status says `mounting`, and so does
`td-disks add`. No other change is admitted until it ends.

If anything else ends `apply` in between, the change is not saved, and the
mount may still finish. The volume is then mounted but not in the table,
so the next boot does not mount it. The same `add` again, once the mount
has ended, finds it mounted and saves it. An unmount may finish likewise:
the row stays, so the next boot mounts the volume again, and the same
`remove` again removes it. The table is not saved before the mount because
a filesystem that crashes the kernel would then do so at every boot.

A mount that fails after the answer leaves its row. The status then says
`mounting` until the next boot or the next `apply`: the same `add` again
tries the mount again and says how it fails, and `remove` forgets the
volume. The same `add` never writes the table, which has the row, and a
failure leaves the row there. An unmount that fails after the answer leaves
the volume mounted until the next boot, or until the same `add` and then
`remove`.

The unprivileged CLI cannot open block devices, so it names the kind
itself; `apply` refuses an add whose kind does not match what is
attached.

## Mounting

The `[volumes]` oneshot runs `td-disks mount-all` after td-firstboot.
Nothing waits for it, and it never waits for a disk. It mounts a 64 KiB
`nodev,nosuid,noexec` tmpfs over the image's empty, read-only `/mnt`
once, then for each row finds every attached member with that UUID and
kind. A row mounts only when its members are the whole filesystem (one
ext4 device; as many distinct Btrfs devids as every member's agreed
device count, gaps allowed, since Btrfs numbers an added device past the
highest and never reuses a removed one's)
and no member of that filesystem is mounted anywhere already, which
also keeps the td volume itself from being mounted again. It runs the
image's `/bin/mount` (td-init's applet, so no new syscall surface) with
the row's flags and, for Btrfs, `device=/dev/X` for each member so a
multi-device filesystem assembles without a scan ioctl. It passes no
`space_cache` option, so a Btrfs keeps the kind of free space cache it
has. An absent, incomplete or refused volume is reported and skipped; the
oneshot exits non-zero when any row did not mount.

The rows mount side by side, so a slow one holds up no other, and the
status is published at the start and as each one ends. mount-all waits
thirty minutes for each. A Btrfs without a block group tree reads about
one block for every GiB in use, some 10 ms each on a hard disk: 100 TB
take some seventeen minutes, and replaying a log comes on top. After that
time the oneshot fails and says so, and the mount goes on. A shutdown
waits for a mount no longer than for any service; the filesystem is then
as after a power cut, which Btrfs and ext4 recover from.

Files keep their on-disk owners: a disk written under another system's
UIDs shows those UIDs. td does not map them.

## A server's data disk

A server image may keep its state on a disk of its own, so that the system
disk can be replaced. Its unit then runs `td-disks server-data UUID DIR
OWNER`, as root, before the service that needs the disk. There is no table,
no consent and no name: the image fixes the filesystem's UUID, the
directory and the numeric identity that owns it.

- A disk with a Btrfs filesystem of that UUID is mounted at DIR with
  `nodev,nosuid,noexec` as soon as it is there, and its top directory becomes
  OWNER's, mode 0700. DIR must be a directory and no link, and a filesystem
  that is mounted anywhere else is refused.
- If there is none, but exactly one blank disk, that one is formatted and
  then mounted. Blank means at least 32 GiB, no partitions, and only zeros in
  the first and the last 128 MiB, where partition tables and filesystem
  headers are.
- Nothing is formatted before the kernel's list of disks, with their numbers
  and sizes, was the same for ten seconds. Disks come one after the other
  while a machine starts, so the first blank one may not be the only one, and
  the real one may come after it. Disks of one controller are seconds apart
  at most. Only the first start waits for this. The list is compared again
  after the disks were read, right before the format.
- Nothing is formatted while a disk or a partition cannot be read, has no
  size or has a damaged Btrfs header, since it may be the data disk. The
  disks are read twice, once for a filesystem and once for being blank. If
  either read fails, or the second finds the data disk that the first did
  not, the look starts again with its ten seconds. Disks on USB do not count.
- Otherwise the unit fails, after waiting up to a minute for the kernel to
  show the disk, and ten seconds more if the list still changed. A disk with
  anything on it is never written, and several blank ones are refused, since
  any of them could be meant.

A mount has no limit of its own: the kernel ends none early, and one that
replays a log or reads a large disk takes its time. The unit's `timeout=` is
the only limit, and it must be long: when it runs out, everything that needs
the disk stays down until the next start, which begins the same mount anew.
The mail server's has an hour, the most that td-svc takes. `mounting` in the
unit's log says that it began.

A disk that needs longer than ten seconds after the others can still come
after a blank one was formatted. It is not written then either: two disks now
have the UUID, and the next start refuses both.

A temporary disk that a provider attaches blank would be taken for the data
disk if that is missing. Use a machine without one.

## What this does not establish

A volume's identity is its UUID, which is not secret: the table and the
status are world-readable, and anyone can write a filesystem carrying a
chosen UUID. While the owner's disk is detached, an internal disk
fitted with that UUID mounts in its place at the next boot, its
contents handed to the kernel's filesystem code before anyone signs in,
and in `exec` mode its programs may run (never setuid, never device
nodes). Two devices claiming one ext4 UUID, or one Btrfs devid twice,
refuse instead. USB devices are not candidates, which keeps a stick
plugged in from standing in, but any other disk, one in an external
eSATA, Thunderbolt or hot-swap bay included, is trusted as named.
Between the probe and `/bin/mount` the device is named by path: a disk
swapped onto that node in between is what mounts. Physical
access defeats this boundary, as it does td-boot's.

## Removable media

The td-disks-model media module handles filesystem signatures,
label mapping, candidate checks, request and identify reply grammar,
mount options, mount name resolution and the watcher's decisions.
It also checks the owner's account and private group and the worker's
privilege status from borrowed text. The host reads those records and
owns the socket, deadlines, peer identity checks and mount operations.
Device reads stay in the worker. The installer names what a disk it lists
holds with the same readers through the contents module
(td-install/INSTALLER.md, "Named contents").

Removable media are USB mass storage (`sd*` on a USB bus) and SD cards
(`mmcblkN[pM]` whose card reports type `SD`; soldered eMMC reports
`MMC` and is never media) carrying FAT, exFAT, ext4, ISO 9660 or UDF.
They are not named in advance and need no consent. Two halves keep it
to the privilege it already has:

- `[media]`, a root daemon, runs `td-disks media-serve OWNER_UID` and
  owns every mount. The owner's primary group must be its own (named
  for it, no other member). Its socket is `/run/td-disks/media`, in
  root's `/run/td-disks` (mode 0755, refused if not root-owned or if
  group- or world-writable). It binds it in `/run/td-disks/staging`,
  root's with mode 0700 from the moment it is made and refused
  otherwise, sets mode 0600 there, hands it to the owner with `lchown`
  and only then renames it into place. So only the owner and root can
  ever connect, whatever the umask, also in the socket's first moment:
  filesystem permission, no peer-credential check. One request per
  connection, at most 256
  bytes, whole within five seconds however slowly it arrives: `mount
  DEVICE`, `unmount NAME`, `eject NAME` and `list`, answered `ok …` or
  `error …`, and `read DISK` and `write DISK` ("Raw reading" and "Raw
  writing" below). A name matches a mount point before a device. It rechecks
  everything the asker could have lied about: the device is on USB or
  an SD card, has media (non-zero size), no holder, is not a
  partitioned whole disk, is mounted nowhere, shares its disk with no
  partition the system holds or has mounted (so a td installed to a
  USB disk keeps its EFI system partition from the owner, and an eject
  of that disk is refused), and its node is the block device sysfs
  names before and after an `O_NOFOLLOW` open. Its type comes from the
  device, never the request: UDF's volume recognition sequence from 32
  KiB (BEA01 then NSR02/NSR03, 2 KiB or 4 KiB apart) or ISO 9660's
  primary descriptor there, then an exFAT or FAT boot sector, then
  ext4's superblock. An ext4 superblock that names an external journal
  (which would have the kernel open a device the stick chose) or
  carries its own mount options is refused. Root does not read those
  bytes itself. It hands the descriptor it opened, as stdin, to
  `td-disks media-identify`, started with an empty environment at `/`
  as UID/GID 65532, which no account names and nothing else runs as
  (td-time's network worker is 65534). The worker refuses to read if
  any uid or gid column is 0 or it holds a permitted, effective or
  ambient capability, and answers one line of at most 256 bytes,
  `none`, `ok WORD [LABEL]` or `error WHY`. Root accepts only a word
  it knows and maps the label through its own rule, and a failed or
  malformed answer fails the request. So a parser fault costs that
  request rather than the daemon. Code execution in the worker is
  bounded to an unprivileged uid and no further: nothing confines that
  uid, so it keeps the network and the device's bytes and may name any
  type, as a stick's own bytes can, or skip the ext4 refusal, whose
  purpose is to keep such a stick out of the kernel's reach. A process
  it forks outlives the request, since only the worker itself is
  killed: holding the device open stops the kernel rescanning that
  disk, and with no Yama in this kernel it can attach to later workers
  of the same uid, reading their sticks and forging their answers,
  until `media` restarts. It has no process or memory limit either.
  td-disks has no syscall for it, so a namespace or seccomp filter for the
  worker is a separate design. The mount's options, source and target
  stay root's. Those reads get thirty seconds and `/bin/mount` or
  `/bin/umount` sixty, then the request fails and a killed child is
  reaped on another thread, so a stalled device holds the daemon only
  that long, once it has opened; the open itself has no deadline. Every
  second it lazily unmounts what a vanished device held, or a card
  whose reader now reports no media: the whole disk's size drops to 0
  while a mounted partition keeps its own, as the kernel rescans no
  partitions while one is open. Without udev
  nothing opens a card reader's LUN, and the kernel notices a card
  arriving or leaving only on an open, so every two seconds a second
  thread opens, `O_NONBLOCK`, each whole USB disk sysfs calls
  removable, as udev's poll does.
- `[media-watch]`, a session daemon run as the owner through `td-login
  exec-primary`, lists candidates every second. When one is new it
  asks the compositor's control socket `lock-state`
  (`td-compositor/DESIGN.md` §15), which admits only the human peer.
  On `unlocked` it asks `media-serve` to mount each new candidate once;
  one root did not answer is asked again next time, and one whose
  device did not answer in time is asked four times in all, so a disk
  slow to spin up still mounts. One whose disk a child of `media-serve`
  has whole ("Raw reading" below) is asked again every second until the
  child has ended, so a partition that shows while its disk is held
  mounts. On `locked` it
  passes the new candidates over, logging each, until they leave and
  return: a stick inserted at the lock screen, or present at a boot
  that starts locked, does not mount when the session unlocks either.
  `td-disks media mount DEVICE` mounts one explicitly. Any other answer,
  an unreachable compositor included, decides nothing until the next
  answer. Locking unmounts nothing. The watcher keeps its decisions in
  memory, so a restart of it mounts what it had passed over.

A medium mounts at `/run/media/<owner>/<label>`. `/run/media` is
root-owned 0755 and `/run/media/<owner>` root-owned 0750 in the
owner's private group, both on `/run`'s tmpfs, so the owner cannot
swap a mount point for a link and no other account reads a disc or an
ext4 stick. An existing directory is brought to that mode only if it
was never group- or world-writable; otherwise serve refuses it. The
label is the FAT BPB label, the ISO 9660 volume id or the ext4 volume
name, mapped to `[A-Za-z0-9._-]` (other bytes as `_`),
at most 32 characters, without a leading `.` or `-`, and never a
device name. With no usable label the name is the type and the device
(`vfat-sdc1`), and a taken name gets `-2` to `-9`. Every mount is
`nodev,nosuid,noexec`. FAT and exFAT get `uid=,gid=` of the owner,
`umask=077` and `errors=remount-ro`. ext4 gets `errors=remount-ro`,
which overrides a superblock's `errors=panic`, and keeps its on-disk
owners, as an extra volume does. ISO 9660 and UDF are read-only, UDF
so its write paths stay unreached from a stick, with `uid=,gid=`. A
device sysfs reports read-only mounts read-only. The mount is
`/bin/mount`, as above.

`td-disks media` lists the mounts. `td-disks media unmount NAME`
unmounts one (refused while in use). `td-disks media eject NAME`
unmounts every mount on that disk, then, for a USB disk, writes `1` to
its SCSI device's sysfs `delete`, so the kernel flushes its cache and
detaches it. No ioctl powers a port off. A live boot runs neither
daemon: its own medium is a USB stick.

What this does not establish: any process running as the owner can ask
for a mount while the session is locked. The lock rule is the
watcher's, and it keeps media inserted at the lock screen from being
parsed by itself, not the owner's own programs from asking. A resume
from a sleep begun outside the Sleep action locks only on the first
input after it (td-login/TOKEN-LOGIN.md, "Session lock"); until then
`lock-state` says `unlocked`, and a stick swapped in during that sleep
mounts. Mounting hands the medium's bytes to the kernel's FAT, exFAT,
ext4, ISO 9660 or UDF code, as any mount does, so a hostile stick
reaches that parser once the owner is at the unlocked session. A USB
device can be any device: the kernel binds what it claims to be to
every built-in driver whatever td-disks does. A stick pulled without an
eject loses what was not written back.

## Raw reading

`td-disks read DISK > FILE` gives the owner a removable disk's bytes,
from the first to the last, without giving anyone a descriptor of the
device or a right on its node. DISK is the whole disk (`sdc`,
`mmcblk0`), not a partition.

`media-serve` admits the request: a removable disk as defined above, with
a medium in it, of which the system holds and has mounted nothing. It
unmounts what it had mounted of that disk, and refuses, naming the
volume, when one is in use. Then it starts one root child for the
request, `td-disks raw-read DISK DISKSEQ`, with an empty environment and
the caller's connection as stdin. So a disk that stalls holds up that
child and no other medium. Until the child ends, a mount or an eject of
the disk is refused as "being read or written whole"; when it ends, by a
crash too, what had been mounted is mounted again, unless the disk was
exchanged. A `media-serve` that was started again after a crash does not
know of a child its predecessor started: that child goes on, and an eject
then ends it with an error.

The child opens the node with `O_NOFOLLOW`, compares it with sysfs as a
mount does, and claims the disk with `O_EXCL`, which the kernel refuses
while anything has the disk or a partition of it mounted or claimed. It
reads with `O_DIRECT`, past the page cache. A disk that refuses that is
refused; it never falls back to cached reads. It moves 1 MiB at a time,
which is all it holds in memory, and compares sysfs's `diskseq` before
each step, so a stick that was exchanged, or a card changed in the same
reader, ends the run. There is no limit on the whole run's size or time.

The bytes travel in pieces that each have their length ahead of them, and
an empty piece followed by `ok` ends them. So a child that died, a stick
that was pulled out and a disk that could not be read are never taken for
the end: the command says why and exits 1, and FILE is then incomplete. A
caller that goes away ends the child at its next piece.

A read asks for no consent, as a mount does not, and it gives more than a
mount: any program running as the owner can read all of a removable disk
that is plugged in, also while the session is locked. That includes
deleted files, partitions td does not mount and, on an ext4 stick, files
that belong to other accounts.

A td that starts from a removable stick which holds only its boot loader,
none of it mounted, cannot be told from any other stick, so its bytes can
be read.

## Raw writing

`td-disks write DISK [--size BYTES] < IMAGE` writes an image over a
removable disk from its first byte on. The disk is admitted, unmounted
and claimed as for a read, by a child `td-disks raw-write DISK DISKSEQ
ID`, and the caller gets no descriptor of it either. A disk that is
write-protected is refused too. What differs is the consent and what must
be true before the command says "written".

**The consent.** One trusted approval is for one write to the disk that
was shown, and no approval is remembered. `media-serve` draws a random
16-byte ID and makes the file `write-ID`, root's alone (0600), in
`/run/td-disks/writes` (`setting::WRITES`). That directory is root's with
mode 0700 from the moment it is made, and `media-serve`, the child, the
approval's helper and root's authority each refuse it when it is not: so
whatever the umask is and whatever mode a socket has in its first moment,
nobody but root reaches a file in it. The ID is no secret, and knowing it
approves nothing. The child claims the disk, looks at it and fills that
record with one line (`setting::Write`): the ID, the disk's name, sequence
number and size, its model and serial number as sysfs has them, and what
is on it. It then waits for a message at the datagram socket
`write-ID.s`. The caller learns the ID and queues it, and nothing else, as
the settings request `disk-write ID` (`td-authd/DESIGN.md`, "Raw disk
writes through the protected settings intake"). Root's authority reads
the record itself and shows it. After the person's Enter it runs
`/bin/td-disks approve-write ID`, which sends the approval from a socket
that it binds as `write-ID.a` in the same directory. The child drops a
message from any other address, and one from that address unless the
socket there is root's: the kernel gives a socket's file to the user that
bound it, so that owner is the sender's. (This stands for `SO_PEERCRED`,
which Rust's standard library does not offer, in a library that forbids
`unsafe`.) The child has the kernel look for an exchanged card, compares
the sequence number, answers, removes the files and only then begins: so
an approval works once, only for the disk that was shown, and not after
its helper has given up and told the person of a failure. A stick that is
exchanged between the question and the answer ends the request. The
child holds the disk while it waits, for as long as the caller stays; the
settings intake ends a request that nobody answers.

"What is on it" is made by root from a fixed set of words. For each
partition, or for the whole disk when it has none, it is the type and
label that `media-identify` finds, `unknown` or `unreadable`; without any,
`nothing td knows`. Root maps the label as for a mount point, so it is one
word without a space or a semicolon, whatever the worker answers. A
list that is longer than the prompt's row ends in `more`. So a LUKS or Btrfs
volume in a partition says `unknown`, and one on the whole disk `nothing td
knows`.

**The image** is a stream whose length nobody need know. What shows
before the question is refused before it: an empty image, one longer than
the disk, and one that `--size` contradicts. The length shows of a file,
and of a pipe that ends within its first 1 MiB.
The caller's half sends it in the pieces a read uses; after the empty
piece a line `end BYTES` closes it, so a connection that breaks is never
the image's end. The child:

1. clears the disk's first 1 MiB, so its old partition table is gone;
2. writes everything behind the image's first 1 MiB, with `O_DIRECT` and
   comparing the sequence number at each step;
3. sees that the image is whole: the caller's count agrees, and a GPT in
   it does not name a last block that did not come. `--size BYTES` says
   what the length must be, and replaces the look at the GPT;
4. flushes the disk, writes the first 1 MiB and flushes it again;
5. reads the image's whole length back with `O_DIRECT`, which passes the
   page cache, and compares its SHA-256 with that of what came;
6. gives up its claim and has the kernel read the partitions again
   (`/bin/td-init reread-partitions`).

Only then the command says `written`. A disk or driver that refuses
`O_DIRECT` is refused before the question: compared with the page cache,
"written" would say nothing about the disk. If the image ends inside a
block, zeros fill the block, and the command says how many. An image
shorter than 1 MiB leaves the rest of that first 1 MiB zero. Everything
behind the image stays as it was: a write is not an erasure.

**What ends a write early.**

| what happens | before the first byte | after it |
|---|---|---|
| no, or no answer in the intake's time | nothing was written | |
| the image is longer than the disk | refused, if its length shows | an error at the disk's end |
| the image is longer than `--size` | refused, if its first 1 MiB or its length shows it | an error at the first step past it |
| the image ends early | refused, if its length shows and `--size` is another | an error, if its GPT, `--size` or a broken input shows it; an image with neither GPT nor `--size` cannot show it |
| the image stalls | the question waits for its first 1 MiB | the write waits as long as the caller does |
| the disk is pulled out or exchanged | the request ends | an error |
| the caller is killed | the request ends | the child stops at its next piece or step |
| the session locks | nothing can be approved until it is unlocked | the write goes on, and the command tells its end |

Before the first byte, the child leaves the record, by which
`media-serve` knows that nothing was written and mounts what it had
unmounted. After it, a write that does not end well leaves the first
1 MiB clear, also when only the comparison failed or was cut short, so no
table names half an image. The command then says that the disk has no
partition table now and must be written again. It says so only on the
child's word: where the command ends the write, for a broken input or a wrong
`--size`, it waits for that word and the child's end. Where a disk that is gone
or broken could not be cleared, it says that what is on it is not the
image. `media-serve` removes the write's files when its child ends,
however it ends, and at its own start, so the next request is
possible at once.

After a write `media-serve` mounts nothing. `media-watch` treats a
partition whose name is new as it does one that was plugged in, so the
command says to eject the disk before it is pulled out.

What this does not establish: the prompt shows what the disk says of
itself, and a hostile stick can give any model and serial number. That
the comparison agrees says that the disk gave the bytes back once, not
that it keeps them. The boot stick of "Raw reading" can be written over
as it can be read, with the person's approval.

## Disk health

`[disk-health]`, a root daemon, runs `td-disks health-serve`. Once an hour it
has each fixed disk asked for its own record of its health, and once a minute
it reads what the kernel counts against each device of each mounted Btrfs.
`td-disks status` shows both to anyone, without a prompt, since nothing is
changed: no disk is written, tested, woken or reconfigured, and no count is
cleared. A live boot does not run it, as its installer claims disks.

A fixed disk is a whole `sd*`, `vd*` or `nvme*n*` disk with a size that is not
on USB. What it says becomes one line in one of these words, with the reasons:

| word | NVMe | SATA |
|---|---|---|
| `failing` | the critical warnings for spare room, reliability, read-only, power-cut protection and persistent memory, or any media error: data that the disk could not give back | SMART's own verdict, or any place that cannot be read (attributes 197 and 198) or request that could not be done (187) |
| `worn` | all of its rated life used | bad places replaced by spare ones (5) |
| `healthy` | none of these; the used part of its rated life is told | none of these |
| `not known` | no answer, a refusal, an empty log | no answer, no SMART or switched off, an adapter that does not pass on the verdict |

The worst word stands, and every reason is told. Heat is told but is no
failure. A SATA SSD's used life is not read, since each maker counts it in
another place. A virtual disk, a SAS disk and eMMC are `not known` or not
listed: td asks NVMe and ATA alone.

**A disk that does not answer** holds up nothing. The service opens no disk.
It starts one child for each, `td-disks health-read DISK DISKSEQ`, with an
empty environment, which opens the disk as a probe does, asks it and writes
its line, with the devids of the Btrfs members on it. The service never waits
for a child. After ten seconds the line says that the disk does not answer;
the answer counts whenever it comes, and until the child ends the disk gets no
other. The time a computer is suspended is not counted in those ten seconds.

The kernel waits a minute for each request and then resets the disk's link or
controller, which holds up the disk's other work. So a disk that let that
minute run out on any one request is not asked again until the service's next
start, and its line says so. The child tells this, not the service: it
measures each request by a clock that stands still during a suspend, as the
kernel's does, and adds the line `silent` to its answer. A shorter time would
reset a disk that only spins up. Before the first request the child checks
that the name still is the disk it was started for, and again at the end.

**A later answer that says less hides no earlier one.** `worn` and `failing`
give way only to a whole answer. One that is `not known` for whatever cause, or
that lacks a part (the child then adds `partial` or `silent`), goes behind such
a state: `failing: ...; now not known: ...`. An answer of a SATA disk is whole
with its own verdict and an intact table of counts; one of these without the
other is a part, so behind an adapter that never passes on the verdict a state
stays until the service's next start. Behind `not known`, an earlier
`healthy` is told as the last answer. A worse state, even from a part, goes in
front. The members of a Btrfs on the disk stay as they were unless an answer
names them anew, and so do those of a partition that could not be read. The
service keeps this in its memory; one that starts anew knows only what the
disks then say, and a disk that was away and came back is a new one to it.

A SATA disk is first asked whether it sleeps (CHECK POWER MODE, which does not
wake it). One that does is asked nothing else, and its line keeps the last
answer and says that it is from before.

**A mounted Btrfs** is read from `/sys/fs/btrfs`, where the kernel shows, for
each device, whether it is missing and its counts of failed writes, reads and
flushes and of damaged and outdated blocks. That needs no ioctl and opens no
disk. A missing device makes the filesystem `incomplete`; any count makes it
`failing` and names the device. The kernel keeps the counts in the filesystem,
across starts, until somebody clears them, which td does not: so they tell
that something happened, not when. A device is named by the superblocks that
the children read, and by what is left over where only one has no name, as an
encrypted disk. Otherwise its number stands.

The report is `/run/td-disks/health`, mode 0644, with the time since the start
at which it was made. It is made anew each minute, by the clock that runs on
during a suspend, and the service looks at that clock each five seconds. A
reader who finds the report five minutes old looks once more seven seconds
later, as the computer may have woken up just then, and only then says that
the service does not run. A reader takes at most a mebibyte, to spare its
memory where the file is no report. The report shows model and serial
number, which sysfs shows to everyone too, so that the person finds the right
disk.

What this does not establish: disks fail without having said anything, and a
disk's record is its own claim. Btrfs counts an error only when something reads
the damaged block: no scrub runs.

### Testing disk health

The tests give made-up logs, registers and sysfs trees to the parsers, and a
child that does not end to the service. `fixtures/health_vm.rs` boots td's
kernel under td-vmm, whose NVMe and SATA disks then give made-up health
(td-vmm/DESIGN.md, `--disk-health`), with a real RAID1 on the SATA disks: both
sound, then a block damaged on one and read, then that disk taken away; one
disk of the two with failing disks; an NVMe disk that never answers; and a SATA
disk that says it is failing and then never gives its counts. The oracle is
also the guest's `/init`, so it, td-init and td-disks must be static:

```text
RUSTFLAGS="-C target-feature=+crt-static -C relocation-model=static" \
  cargo build --release --target x86_64-unknown-linux-gnu --bins --example health-vm
health-vm TD-VMM KERNEL TD-INIT TD-DISKS MKFS.BTRFS NEW-DIR
```

Every path is absolute, KERNEL is linux-x86-64's `bzImage`, and NEW-DIR, which
keeps the logs, lies in `.td-build-cache/agent-scratch/`.

## Status

`mount-all` and `apply` publish `/run/td-disks/status` (mode 0644):
each row with its outcome, or `mounting`, every Btrfs and ext4 member found
with its UUID (and devid of count), and a note for each device that could
not be read. `td-disks status` prints it for anyone, so the owner can find
a disk's UUID without privilege. A row that the file has as `mounting` or
as mounted is told by the kernel's mount table: `mounted` if it is there
now, and `not mounted` if a mounted one is gone. The disks' health follows
("Disk health"), also where the `[volumes]` oneshot has not run, which the
command then says and exits 1 for.

## Not in this increment

Encrypted extra volumes, Btrfs subvolume selection, idmapped mounts for
another system's UIDs, mounting a disk attached after boot without a
consent (a later `apply` or reboot mounts it), fsck, a scrub, a notice when
a disk's health gets worse, and a compositor
control.
