# Guest installation fixture

This crate is a diagnostic PID-1 program for `td-recipe-eval native-install`, `qemu-install`
and the live installation phases of `native-install-system`,
`qemu-install-encrypted` and `qemu-boot-encrypted`.
It is built from source through the ordinary Rust recipe graph and is never packed
in the system or graphical installer profile. It adds no user-facing device
admission or account configuration. In
`native-install-system` it is td-authd's end of the installation service's
consent channel and consents to the review it is sent: a stand-in for a
person's physical consent inside this disposable guest only.

The host oracle exclusively creates each sparse target inside its private
scratch directory and exposes it as a writable virtio, AHCI or NVMe disk
with the fixture serial. The ISO normally stays read-only; the dedicated
writable-media claim test below uses a private writable image. The fixture
refuses outside PID 1 and admits exactly one whole virtio, SCSI-named AHCI
or NVMe namespace target with that serial; it accepts no command-line
destination. This is test identification, not a real installer
authorization mechanism. Firmware variables are private copies, networking is disabled,
and the host boot runner owns deadlines and guest teardown. Pinned OVMF
boots the same hybrid image as optical media or a read-only virtio disk
and installs to 512-byte and 4Kn virtio and NVMe destinations and
512-byte AHCI destinations. For the AHCI and NVMe cases the optical
medium is a SATA packet drive on its own AHCI adapter, as under QEMU, and
they also boot the image as read-only USB storage.
A second fresh optical 512-byte installation brings the native total to
fourteen distinct volume UUIDs. At each geometry on each bus, the host
boots the installed disk with a duplicate volume identity, alone and after
a blank disk of matching geometry. The optical interrupted-publication, refusal
and reinstallation sequence also runs on td-vmm, as do the optical
undersized-target, read-only-target, scratch-exhaustion and corrupt-payload
cases. A writable virtio source exercises mounted-media exclusion on td-vmm.
QEMU runs the USB interruption and refusal cases and the AHCI and NVMe
installations from SATA optical and USB media. The full-system
matrix boots optical and raw-disk media on td-vmm.
Each fixture boot defaults to 180 seconds. A positive
TD_QEMU_BOOT_TIMEOUT_SECS overrides that limit.
Target discovery also retries a matched node that has not yet appeared in
/dev or whose read-only open returns ENXIO, within its thirty-second
deadline. Other metadata/open errors and non-block nodes refuse.
A refusal keeps PID 1 alive for the host to collect its diagnostic and
terminate the VM at the deadline.

The complete crate tree is a `local_source` input, declaration-pinned by
seed/local-source-roster.txt and re-derived live from the checkout on every
run (`BUILD-CACHE.md` "Local-source staging"). It is not a production system input. The
recipe writes td-install's three protocol codec files beside that tree, as
td-authd's recipe writes the consent codec, and the fixture compiles them
through `#[path]`, so it speaks the service's protocols with the service's
own code.

The live initramfs holds source-built tools. The tiny deployment and fixed
selector are streamed into separate ISO
files. Boot files and tools read into the fixture initramfs are bounded at
256 MiB. The shared composer accepts larger ISO payloads under MEDIA.md,
while the full-system diagnostic supplies the built system deployment. The
small oracle's
installations call the actual td-install format coordinator, which
publishes through td-boot's verified install onto a loop over its own claim
(td-install/DESIGN.md "Publishing through a loop over the claim"); the
full-system installation runs the installation service instead
("Installation through the service"). Either success marker follows
installation, a check that no loop device was left bound, partition refresh
and sync.

The installer polls for thirty seconds among /dev/sr0 (optical) and
/dev/sda or /dev/sdb (USB), excluding the selected installation target.
When the serial identifies another disk than /dev/vda as the destination
and /dev/vda is read-only, the fixture also checks /dev/vda for the raw
hybrid medium. QEMU adds an
empty default CD-ROM in both attachments: /dev/sr1 during optical boots
(outside this candidate list) and /dev/sr0 during USB boots. A read-only
block-device open must succeed; Linux ENOMEDIUM (123) skips an empty drive
even when the driver publishes a placeholder capacity. ENXIO (6) also
retries within the same deadline: USB can publish its node before the block
driver accepts opens. A permanently absent/unready source still times out,
and no install step runs before successful read-only access. Other open
errors refuse. Zero-capacity devices are ignored. Malformed or unreadable
capacities refuse. The host's VM deadline also bounds time spent in kernel
operations during discovery. Absent, ambiguous or non-block candidates
refuse. This convention applies only to this disposable QEMU profile, not
production media discovery. Linux mounts ISO9660 read-only, nodev, nosuid
and noexec. Individual read-only file binds adapt ISO filename case to
td-boot's canonical payload names without copying the source into RAM or
introducing symlinks. Every file must refuse a write-open with
ReadOnlyFilesystem before the media-access marker prints the selected
device. The host requires that device to match its attachment. The
write-open check proves payloads are unwritable, not each individual
bind-mount flag; all mount commands must independently succeed. The fixed
selector is bound outside /source, which holds only the deployment
bundle. Discovery checks only currently visible candidates; it does not
establish exclusive admission against later hotplug. Missing payloads refuse
before layout; no initramfs copy is available as a fallback. The formatter
stages only a seed layout and sparse Btrfs metadata image in RAM; the
deployment is published directly onto the mounted disk.

The selector template contains no volume UUID, like the stock template a
live system carries. After source validation, the live fixture invokes
production `td-install new-volume-uuid`, requires successful bounded output
with the canonical version-4 shape, and invokes `prepare-selector` to copy
the read-only template to `/prepared-selector.cpio` with that identity.
It passes the same value to `format --uuid`. The copy remains volatile.
Detached boots therefore depend on live preparation; copying the ISO
template directly would leave the selector's volume discovery unbound.

The host requires one exact partition-refresh identity report for its
expected device and independently reads the UUID field and magic from the
primary Btrfs superblock in the private image at the fixed layout offset.
This is an identity spot-check, not full superblock validation; detached
td-boot boots retain their complete profile and checksum admission.
Each installation and destructive reinstall must have a UUID distinct from
every prior run in that matrix, including the interrupted installation.
Repeated installs use the same ISO bytes. Cold and reordered
boots retain their own observed UUID; the full-system direct application
boot receives a host selector bound to that installed volume's UUID.
The fixture registry proves those observations, not global uniqueness or
hardware identity. No operator device is inspected by this host oracle.

Target discovery waits up to thirty seconds for its fixed serial. Virtio
uses the root serial attribute; AHCI disks use the SCSI device serial.
Missing serial attributes and the pinned kernel's absent-VPD ENXIO are not
matches. The selected node must also accept a read-only open; ENXIO retries
target discovery within the same deadline. That probe descriptor closes
before installation. Oversized serials and other errors refuse. Partition
names and unsupported buses are excluded. This remains a private test
topology, not discovery or admission for an operator's physical disk.

Before invoking layout, the live fixture calls `td-boot validate-source` on
the read-only source. Malformed manifests, missing or symlinked payloads,
and payload hash mismatches refuse before the first disk-writing command.
The preflight uses the publisher's bundle verifier. Source bytes stay
stable on the read-only ISO across preflight and publication; the result
is not a retained snapshot. Volume publication still verifies copied
payload hashes. Space, firmware-selector
and target admission are the production installer service's requirements.

After the combined formatting command, the guest asks td-init to reread the
target's partition table. It resolves the configured UUID through the
production reader and requires the expected target partition. Before
mounting, the fixture holds the private whole disk open with the same x86-64
Linux O_EXCL claim as the formatter; other targets refuse this probe. All
three raw formatter commands (layout, volume and format) must refuse their
destination open with exit status 1, EBUSY, no stdout and unchanged first 64
KiB. A td-boot mount-root of the system partition must also fail with exit
status 1, EBUSY from its mount applet and no stdout. Disk-header comparison
applies to raw formatter attempts; it cannot detect writes within the system
partition during a mount. The fixture closes the whole-disk claim and
requires that same partition mount to succeed before continuing. This proves
the competing-operation barrier and release behavior in the disposable
topology; it does not implement an atomic claim transfer, hotplug admission
or exclusion of arbitrary raw I/O by another privileged process. Within one
process, `format --publish` is the transition from raw formatting to
mounted publication: it publishes through a loop over the claim it holds.

Once the partition is mounted through td-boot, all three raw formatter commands
must fail their destination open with exit status 1, EBUSY and no stdout. An
assertion failure terminates the installation sequence and leaves PID 1
parked for host collection and VM teardown, as with other fixture failures;
no later installation step runs against the failed disk. A bounded 64 KiB
read before and after each attempt also requires unchanged protective MBR
and primary GPT metadata at both supported sector sizes. This exercises
Linux's block claim through the production destination wrapper; it is not
a whole-disk hash comparison while the filesystem is active. A second reread
must fail specifically with EBUSY while mounted;
no force or unmount fallback is accepted. The guest unmounts and requires a
final successful reread before emitting the partition-refresh evidence.
The host requires the exact configured UUID and the planned /dev/vda2 or
/dev/sda2 target partition in that evidence on both media attachments. This exercises
partition publication during the same boot; firmware reboot cannot mask a
missing reread. `unsafe/td-init.md` owns the td-init request; this crate
still has no raw syscall surface. These internal refusal oracles bind
the existing applets' path-labelled diagnostics and numeric OS error
suffix. A diagnostic-format or path-binding change must update the
fixture rather than accepting any nonzero exit as evidence of a busy
device.

The live guest supplies `--seed` to `td-install format` instead of the
staged-publishing operands, and on its ordinary legs `--publish /bin/td-boot
/source /volume`. The formatter initializes the publication directories
without staging a deployment or selector, then publishes through a loop over
its claim before it exits. The guest requires the set of bound loop devices
to be the same before and after, so the loop cleared. The fixture requires
empty staged boot, deployment and incoming directories, plus only the
expected timezone and hostname settings beneath @var, then deletes its
entire private scratch directory after partition refresh. The interrupted
leg formats without `--publish` and, after partition refresh, calls `td-boot
install` with the resolved partition and /source, which it then
interrupts. Successful publication and sync precede the direct-publication
and installation markers; the host requires both. The full cold-boot oracle
still proves the expected deployment is installed. The separate full-system
diagnostic checks its installed desktop under a RAM ceiling. Neither
diagnostic admits operator target capacity.

The fixture supplies `--timezone Europe/London --hostname td-qemu-installed`
to the volume formatter, and the same choices in the service's review. It
checks exact mode-0644 regular saved files in the formatter's staged @var,
after mounting the published full-system volume, and on both small-fixture
cold boots. The full-system host oracle requires
exactly one `TD-HOSTNAME-READY td-qemu-installed` line on every installed
boot, including the additional application-evidence boot. That production
marker follows setting and reading back the kernel hostname; merely
saving the file cannot satisfy it.

The full-system profile also chooses `alice`. After validating all ISO
payloads, it read-only loop-mounts the EROFS and runs the source-built
`td-firstboot check-primary-name` before layout. The service repeats
admission against `/root-image` with the same td-firstboot; the verified
source remains stable on read-only media. The fixture checks the exact
mode-0644 saved file in the mounted @var. Every installed full-system boot must
report exactly one `TD-PRIMARY-PROFILE-READY alice`, after production account
publication and home preparation, and exactly one primary-home report:
`created` on its first boot and `present` after. The existing SSH,
terminal, ownership and application probes then run as that account. The live fixture unmounts
its temporary EROFS view after installing, retaining the read-only loop
binding until its VM ends. That phase neither reuses loop0 nor unmounts
the source; installed boots start in a fresh kernel. The tiny sentinel
deployment has no account database and keeps its existing settings and
boot protocol.
This is a fixed diagnostic choice, not an operator account-configuration UI.

### Installation through the service

The full-system installation is td-install's installation service as
td-authd starts it on a live boot, run as root with an empty environment and
`/` as its directory: `td-install serve /bin/td-boot /media /root-image
/bin/td-firstboot`, the installer's channel on its standard
input and the consent channel on its standard output, each one end of a
socketpair whose other end the fixture holds. The source is the ISO mount
itself, in the medium's spelling, as `/run/td-media` is. The root is the
EROFS mounted above, with its `/td/store` bound at `/td/store` so
that its absolute links, `/bin/mkfs.btrfs` among them, resolve as on a live
root. The fixture writes `/run/td-deployment`, mode 0600, with the ID it
validated, standing in for the record a live boot's init leaves; the service
admits only the deployment it names. The service's td-boot, td-install and
td-firstboot, and the time zone catalog at `/etc/zoneinfo`, are the
fixture's own, the same recipe outputs the image carries.

The fixture greets both channels, then asks for destinations, which must
list the target and not the media disk. It proposes the target with the
fixed settings and the `us` keyboard. The review must be of the validated
deployment and the proposed disk, and unencrypted: the machine has no TPM,
and its plan must record that and the keyboard console its display and
PS/2 keyboard give, which `TD-INSTALL-STORAGE-REVIEWED` reports.
Execute must answer awaiting consent, and
the consent channel's review must carry the review's nonce, the disk's
name and capacity, the hostname, the username and the deployment. The
fixture consents and requires the started report, polls status every half
second until complete, requiring the phases it sees in order, and requires
the finished-complete report. It then closes both channels. The service
must exit successfully, leave no `td-install-` workspace in `/run`, and
leave the bound loops as they were. The fixture prints `TD-INSTALL-SERVED`
with the review's volume UUID and the device, and the host requires that
line for the identity it reads from the image. Partition refresh, the
busy refusals, preview, settings and seeding follow as on the format path.

The host then detaches media and cold-boots the destination through
firmware. The selector emits read-only discovery evidence for its configured
UUID and invokes production `td-boot on-volume boot`. That entry reads the
selector's own identity file, rejects an existing handoff token, and binds
verified kexec to the configured volume. The selected fixture requires one
UUID handoff and resolves it again. The host requires both phases to report
the exact UUID reported during installation and expected device, plus the production bound
entry's marker; agreement with an arbitrary discovered UUID is insufficient.
The selected fixture uses `td-boot on-volume` for both mounts and
acknowledgement. Before acknowledgement it deliberately leaves a writable
mount sourced through a descriptor it then closes. Success must recover
that stale mount and leave no mount at `/ack`; the host requires the
post-recovery marker on every normal boot. Named-marker checks also inspect
that marker's own complete line; a different boot target being reached is
insufficient. Neither installed phase uses the fixture serial or partition
suffix.

Before successful boots, a private decoy gets a copy of the installed
primary superblock at its own whole-disk superblock offset. The duplicate
identity must refuse before deployment selection. This is an identity
collision fixture, not a second mountable filesystem. First normal boot
uses the destination alone; the second attaches a fresh blank disk on the
same bus first, moving the destination from /dev/vda2 to /dev/vdb2 for
virtio or /dev/sda2 to /dev/sdb2 for AHCI. QEMU gives the destination
an explicit boot index. On td-vmm, a firmware boot-order entry names
the installed disk at its current PCI address on both detached boots. Both phases must report the
expected device and preserve the same UUID across those cold boots.

The fixed selector verifies and kexecs the installed tiny deployment. Its
init verifies and loop-mounts the installed EROFS payload, reads its
sentinel, and writes a synced count in Btrfs @var. A second cold boot must
observe and advance that count. The reported deployment ID must match the
host's manifest. Successful installed boots also acknowledge that deployment
through td-boot. Both valid installation boots share one ISO. A second ISO
replaces only `root.erofs`, retaining its manifest. Both optical and USB
boots must report the root payload hash mismatch and no installation success
marker. The host exclusively creates each such target, seeds nonzero
canaries at its beginning, middle and end, and records its byte length and a
SHA-256 over the entire disk. After the VM exits, both must remain identical.
This also detects changes between the canaries and inside sparse gaps;
merely observing a refusal is not enough. Each negative boot must
independently prove read-only access to the expected media device. Unit
tests in td-boot exercise corruption, missing files and symlinks for all
three payloads. A third ISO selects an interruption phase with otherwise
identical valid payloads and the same selector. After layout and partition
refresh, the fixture starts the production publisher as its owned child. It
observes one real private .install-* directory and a nonempty kernel shorter
than the source kernel, then kills and reaps that child. Every observer
error also kills/reaps the child. The fixture checks the length again after
death and requires both current and previous to be absent, then syncs the
volume. Only then does it report the written/expected byte counts. Missing,
empty, complete or indirect payloads cannot stand in for partial
publication. The report triggers the host VM power cut. Afterward, the host
verifies that it killed and reaped the VM process and checks the counts
against its source kernel. This is a deliberate publisher kill followed by a VM power cut, not
arbitrary timing of unassisted power loss or a media-flush fault model.

A detached firmware boot must bind the expected volume, refuse specifically
because both selectors are absent, and select no deployment. A subsequent
explicit installation from the normal ISO must succeed; its detached boot
must verify the expected deployment and start with fresh persisted
state. No automatic resume or preservation of the erased disk is claimed.
Both optical and USB attachments run all four interruption/recovery boots.
Four further boots use the valid normal ISO with undersized and read-only
targets, through both media attachments. The host requires the specific
layout refusal, no partition refresh or publication, and an unchanged
whole-file length and digest after the host reaps the VM. Both runners
present a write-protected virtio disk with the expected fixture serial.
The successful installation/duplicate-identity/reboot matrix also runs
with 4096-byte logical and physical sectors on the virtio target and its
reordered companions. The fixture reads the target's bounded sysfs logical
sector size and reports it; the host requires the planned value alongside
the completed-installation evidence. The ISO attachments keep their normal
geometry.
Both detached boots retain the installed target's sector size, so firmware
must interpret the GPT and ESP actually written for that geometry.
The positive four-boot sequence also runs at 512-byte geometry with an
AHCI target on its own AHCI controller: ide-hd on ich9-ahci under QEMU, or
td-vmm's AHCI adapter. It retains that bus through detached boots and
gives the reordered decoy its own preceding AHCI controller. Live USB
media is expected at /dev/sdb beside the AHCI target at /dev/sda on both
runners; td-vmm's SATA optical and raw virtio media stay sr0 and vda. Linux allocates SCSI disk names asynchronously;
the oracle deliberately requires the planned order to prove changed-path
discovery. A timing-dependent order mismatch fails this fixture and does
not by itself demonstrate a UUID discovery defect. AHCI targets are
restricted to 512-byte logical sectors, refused before either runner
boots: neither QEMU ide-hd nor td-vmm's adapter supports a 4Kn target.
The same ISO bytes serve all target buses.
Every firmware boot uses fresh private firmware variables. Interruption and refusal cases retain virtio/512-byte geometry;
the full-system diagnostic installs through both media attachments onto
virtio at 512-byte geometry, then boots each installation twice with
media detached and a preceding virtio decoy on the second boot. Those
six boots require stable machine identity per installation and distinct
identity across the two installations.

The fixture's serial convention does not implement production installation
admission. Volume discovery uses the production read-only primitive under
the oracle's fixed topology; it does not establish exclusive admission.
The small fixture does not launch the compositor or configure an
account. The separate full-system diagnostic
uses the ordinary system init after installation to test the desktop.
The production installer's end-to-end evidence, a complete desktop
installation with its settings, is `qemu-boot-live` in
../td-install/INSTALLER.md.

All operations use safe Rust and existing td-init/td-boot applets. No syscall
surface or external dependency is added. Unit tests cover refusal outside
PID 1; the host oracle is the executable integration test. A serial marker is
accepted only after its named operation and persistence barriers finish.
After mounting its private procfs and sysfs, before phase selection or
any installation report, the fixture requires printk's ignore_loglevel
and console_no_auto_verbose parameters to be disabled, writes one to the
first /proc/sys/kernel/printk field without truncating or changing the
other fields, and requires a bounded, complete four-integer readback with
console_loglevel one. A missing control, active override, failed write or
mismatched readback
refuses before target discovery. This runs only after the guest-PID-1
check and applies to the diagnostic fixture's phases; full-system
installed boots retain their ordinary logging policy.

This quiets routine kernel console output while retaining the kernel log
buffer. The pinned Linux 7.3.1
[printk sysctl](https://raw.githubusercontent.com/gregkh/linux/v7.3.1/kernel/printk/sysctl.c)
accepts the first-field update; console priority filtering is described in
the [kernel documentation](https://docs.kernel.org/admin-guide/sysctl/kernel.html#printk).
A clocksource message had split an inventory JSON record despite its
single formatted write. Quieting the console removes that competing
routine writer; it does not grant atomic serial writes or repair damaged
reports. Kernel faults or forced console output can still interrupt a
report and fail the oracle. Level one retains emergency messages and
allows the pinned kernel
[console_verbose implementation](https://raw.githubusercontent.com/gregkh/linux/v7.3.1/kernel/printk/printk.c)
to raise verbosity on faults; level zero would suppress that recovery.
Tool stdout/stderr and explicit fixture errors continue to reach the
captured console.

The fixture formats complete protocol records before write_all, avoiding
formatter-induced split writes. One write does not make serial delivery
atomic: the host can observe a refusal prefix while the UART is still sending
its reason. Every fixture failure therefore appends a separate
`TD-INSTALL-REFUSAL-COMPLETE` record after the full diagnostic. Negative
boot plans stop on that final record, and validators still require the
complete expected error and all phase-specific evidence. The completion
record cannot replace a reason or repair an interleaved report. Byte-wise
host tests cover every truncation point with both LF and CRLF delivery.

The fixture deliberately inspects the formatter's staging layout as an
internal regression oracle. A formatter rename requires updating that
oracle; cleanup removes the whole fixture-owned /scratch directory rather
than depending on the formatter's image filename or retention policy.

The interruption observer intentionally depends on td-boot's private
.install-* staging directory and kernel-first publication order. A change
to that transaction layout must update this internal oracle. It neither
adds a production pause hook nor teaches the publisher a testing mode.
Polling may miss a fast kernel copy and fail the test; complete copies
never count as interrupted publication. Preallocation or delegation to a
child publisher also requires revisiting this observer. The detached-boot
refusal oracle depends on td-boot reporting both missing selectors and
on the fixture reporting its exact nonzero exit status.

After the source mounts read-only, before source verification, and again
after partition refresh, the live fixture runs the source-built
`td-install inventory` command. Its owned
child's stdout is read through a 32 KiB limit and must be one complete
UTF-8 line; capture failure kills and reaps the child, and successful
capture still requires a successful child exit. The host's VM deadline
bounds blocked reads and child completion. Stderr goes to the bounded
console capture. The fixture emits each JSON report in one formatted
protocol line, with separate before/after prefixes and an explicit JSON
byte count. The host consumes exactly that bounded number of UTF-8 bytes;
console text after a complete JSON frame is outside the report. This
handles kernel messages that join the line before its final newline.
Truncated, malformed, duplicate or missing reports fail; interleaving
inside the JSON still fails rather than repairing or stripping its bytes.
This does not claim atomic serial-console writes.

The host parses a uniquely prefixed report only after bounding its byte
length (including the guest stdout newline) and JSON nesting. It checks
version/scope, unique device names and queried fields, and compares
target/source capacities with the private
files it attached. Target geometry and write protection must match the runner's
configuration, its serial must match the fixture serial, and the source
must report the expected write protection and sector size of its attachment.
Only the dedicated writable-media case expects a writable source.
Fresh targets must report no target partitions before formatting; explicit
reinstallation may retain them. Every reported device number must be unique.
After formatting, exactly two target partitions must name the target
parent and correct partition numbers and report writable partitions.
ESP capacity must match the fixed
layout, and volume capacity must span from its fixed byte offset through
the GPT last usable sector at the requested geometry. These capacity
observations do not themselves report partition start offsets; GPT byte
checks and detached firmware boots retain the layout proof.
Mismatch diagnostics name the device, field and expected/observed value.
Whole-disk device numbers and sequence numbers must remain consistent
between reports. Reinstallation may already have partitions in its first
report. These refusal cases have valid mountable ISO filesystems and
damaged payload/trust data or unsupported target capacity/write protection.
They
require only the before report and prohibit an after report; a future
unmountable-media case needs its own earlier failure expectation. The
existing whole-target byte comparisons still establish write preservation;
inventory alone does not. These observations cover all live
legs of the 59-boot matrix and both full-system ISO installations without
adding boots or changing target admission.

The live fixture also runs `td-install layout-preview` after successful
combined layout and volume formatting. It reads the target's bounded sysfs
size in Linux 512-byte units, checks conversion to bytes and supplies that
capacity and the observed logical sector size. This placement preserves
the negative cases' direct exercise of the real layout writer: a preview
refusal cannot replace an undersized or read-only formatter refusal.
It is diagnostic sequencing, not the wizard's review sequence.

Inventory and preview share the same owned-child capture and reaping
path. Preview stdout is bounded at 1024 bytes including its final newline.
The host requires exactly one framed version-1 layout-preview report on
successful, interrupted and repaired installations, and none on existing
source or target refusal cases. It compares exact integer geometry,
capacity and all fields of the two ordered partitions against the private
attached disk and GPT boundaries. Malformed, truncated, duplicate, deeply
nested or oversized reports refuse. As with inventory, trailing console
text outside a complete frame is ignored; internal interleaving refuses.
These checks run on every media attachment, virtio/NVMe 512-byte/4Kn targets,
AHCI 512-byte targets and the full-system installations without adding
boots. Partition inventory, actual formatting and detached firmware boots
retain their independent evidence. The report supplies no device identity,
destination eligibility, immutable plan or destructive consent.

NVMe adds the positive four-boot sequence at both 512-byte and 4096-byte
geometry through each media attachment. QEMU attaches SATA optical and USB
media, sixteen small-oracle boots; td-vmm attaches SATA optical, USB and
read-only raw virtio media, the last of which stays vda, twenty-four
boots. Every disk gets its own NVMe controller and one namespace; logical and physical geometry follow
that namespace into detached boots.
The reordered disk must move from nvme0n1p2 to nvme1n1p2 while retaining
its configured volume UUID. Inventory partition naming also inserts the
required p separator, as does the guest partition-refresh check. Optical
and USB sources remain sr0 and sda.
Linux probes NVMe controllers asynchronously on both runners, so
discovery order can fail the strict pathname oracle just as SCSI
ordering can; accepting an unchanged path would lose that evidence.

The fixture accepts only nvme<digits>n<digits> whole-namespace names,
reads device/serial and permits trailing ASCII padding on the fixed-width
Identify Controller serial. Partitions and multipath namespace names do
not enter its target roster. The production inventory already normalizes
outer whitespace on descriptions, and production UUID discovery already
recognizes NVMe disks and partitions. Neither gains a new admission rule.
The kernel pins BLK_DEV_NVME and NVME_CORE built-in, enables PCI_MSI
and disables NVME_MULTIPATH, and checks the resolved values before building.
MSI/MSI-X is the chosen PCI profile, not an NVMe requirement: the driver
can fall back to INTx. Enabling PCI_MSI also changes interrupt selection
for other PCI drivers, so the installed virtio desktop must
pass with this kernel; td-vmm's controllers exercise the INTx fallback.
This is direct PCI namespace coverage in QEMU and td-vmm, not a physical
NVMe, hotplug,
multipath, RAID or full-system NVMe compatibility claim. The native
full-system matrix uses virtio destinations.

## Advisory destination reports

Before source validation, the fixture captures `td-install destinations`
through the existing bounded inventory diagnostic path. The host requires
one version-1 candidate-only document containing exactly its writable,
sufficiently large target with every field equal to the before inventory.
Read-only and undersized targets require an empty list; the fixture still
invokes formatting so its existing refusal and whole-disk preservation
proofs remain independent. The host derives the capacity threshold from
the shared fixed ESP/alignment/minimum-volume constants and GPT tail at
each supported sector size, independently of its usual 6 GiB fixture size.

After formatting, the same query runs while the fixture holds its exclusive
whole-disk claim and again while its system partition is mounted. Each
report must contain no candidates. Both reports are required before
successful partition refresh and forbidden on the existing early refusal
legs. The source medium must never appear in any candidate report.
Framing, byte/depth bounds and successful child-exit requirements are shared
with inventory. Changed identity, an extra device, missing/duplicate
reports or the wrong scope refuses the host oracle. The new assertions run
inside existing live boots across the small and full-system matrices.
They exercise read-only claim admission on private disks and mounted
partitions; they do not activate production destructive admission or
prove physical-device, swap, hotplug or arbitrary raw-I/O exclusion.

## Scratch exhaustion before destination writes

The small installation matrix adds optical and USB boots with a valid
source and an ordinary writable virtio destination. The dedicated
`install-scratch` phase mounts only `/scratch` as a mode-0700, nodev/nosuid
64 KiB tmpfs using the existing td-init mount applet. The fixture requires
exactly one `/scratch` tmpfs entry with `size=64k` in its bounded mountinfo
read before reporting the limit. Source validation, selector preparation and
coordinated formatting otherwise use the normal installation path.

The formatter creates a sparse image; this check deliberately pins failure
during its first real write. td-btrfs's mkfs.btrfs reports that write, the
2 MiB zeroing of the image's start, with its errno text (`write of 2097152
bytes at 0 failed: No space left on device`). After installation fails, the
fixture independently attempts one
4 KiB write to a new private scratch file. Only kernel ENOSPC (28) emits
the exhaustion marker; other errors or a successful write refuse without
it. No such probe writes the destination. The host requires both scratch
markers, the actual mkfs zeroing diagnostic, a failed mkfs.btrfs
scratch-image operation and the installer failure.
Partition refresh, publication and deployment selection must be absent.
After the host reaps the VM, it checks the destination's complete byte
length and SHA-256 against its pre-boot canaries and sparse gaps. An
arbitrary fixture failure or a mount error cannot satisfy this oracle.
This proves the current coordinated formatter refuses one real staging
allocation failure before erasure; it does not establish a general
scratch-capacity estimate or guarantee recovery after destination writes.
The full-system matrix remains unchanged.

## Mounted writable installation media

One dedicated td-vmm boot selects `protect-media`. It boots the hybrid
image’s kernel and initramfs directly and attaches that image as a writable
virtio disk. This avoids firmware creating an `NvVars` file on the ESP. The
host extends the private regular file to at least 6 GiB on a 512-byte
boundary and verifies that its geometry makes it large enough for an
installation. The embedded GPT stays at its original offsets. A digest taken
before power-on covers the entire device throughout the guest run. Both
image files live in the host oracle's private scratch directory. td-vmm
opens and locks the regular files exclusively. The dedicated attachment
requires a writable source and a destination with the installer fixture
serial.

The guest mounts ISO9660 and its payload file binds read-only as usual. It
requires the fixture target at /dev/vdb and a writable 512-byte /dev/vda
source and reports inventory and candidates. The host compares both reports
with its image geometry and requires only the unused destination in the
candidate list, excluding the mounted writable source. The guest verifies
the source, then tries all three actual raw formatters against that source.
Every command must refuse its open with exit status 1, EBUSY, no stdout and
unchanged first 64 KiB before the media-busy record is emitted.

The guest then unmounts every payload bind and the ISO filesystem. An
exclusive read-write open of the same source must now succeed, observe a
block device and close without writing before the final release record. The
host requires exactly those two records in order, successful marker capture
and no installation, publication, deployment-selection or fixture failure
evidence. After td-vmm is reaped, complete length/SHA-256 comparisons must
preserve both the writable source image and the unused destination,
including all sparse gaps. No operator block device is passed to td-vmm.

This proves mounted-source exclusion and the block-claim barrier on one
writable virtio topology. Unmounting deliberately releases that protection;
the real service must retain source mounts and bind backing-device
identity in its plan. No hotplug admission, protection from privileged
raw I/O or physical thumbdrive compatibility is claimed. The full-system
matrix remains unchanged.

## Device-bound installation

`qemu-install-encrypted` (td-install/DESIGN.md, ENCRYPTION.md "Acceptance
evidence") boots four phases of this fixture from the full-system ISO
through optical firmware media onto a fresh virtio target. Each mounts
the source, validates it, loop-mounts the EROFS as the verified
root with its store bound at `/td/store`, and records the deployment, as
the full-system installation does, and starts `td-install serve` with
the same operands and channels and no storage operand, for there is
none: the service's own probes choose. Every review the guest is sent is
recorded as `TD-INSTALL-STORAGE-REVIEWED` with its storage and its
basis (`tpm=` and `console=`, 1 passed and 0 not), and each phase
requires the basis it expects and the storage that basis names.

`install-no-tpm` runs with no TPM attached and the display and keyboard:
it first requires neither `/dev/tpm0` nor `/dev/tpmrm0`, then the review
unencrypted with the TPM probe failed and the keyboard console found; it
withdraws the review by closing both channels, requires the service to
exit successfully with no workspace and the disk's canaries unchanged,
then reports `TD-INSTALL-NO-TPM-UNENCRYPTED`.

`install-no-console` runs with the TPM and without a display device or
without a keyboard: the review unencrypted with the TPM found and no
keyboard console, it installs as "Installation through the service"
does and reports `TD-INSTALL-NO-CONSOLE-UNENCRYPTED` with the UUID and
the disk, then `TD-INSTALL-ENCRYPTED-END`. The host reads the image: the
installer's GPT and a Btrfs volume with that UUID and no LUKS2 header.

`install-encrypted` drives the service as in "Installation through the
service", except that the review, with both probes passed, the consent
report and the plan must name device-bound storage and the polled phases
must end in the recovery-key phase. Before the service starts, the fixture requires both
of the disk's GPT ranges to hold the table the host seeded, so the
service is what clears them. A thread samples every process's command
line in `/proc` every two milliseconds from before the service starts
until it exits, and the environment of each whose program is named
td-luks; a line or environment over 4 KiB refuses rather than escape
the check. In the phase the fixture reads, without a claim, both GPT
ranges (the protective MBR, primary header and entry array; the backup
array and header) and requires them zero, then reports
`TD-INSTALL-ENCRYPTED-NO-TABLE` with the plan's UUID. It asks for the
recovery key once, requires a second ask refused as sent (16), sends
an acknowledgement naming another review and requires the stale-review
refusal (11) and status still in the phase, then acknowledges the key,
sending nothing of it, and requires status still in the phase
(`TD-INSTALL-RECOVERY-KEY-ACKNOWLEDGED`) and, polling, completion and
the finished-complete report. The service
must exit successfully and leave no workspace or bound loop. No sampled
line may hold the key's 48 digits or its groups joined by hyphens or by
spaces; every
sampled td-luks line must be exactly one of td-install's argument
lists (`format`, `add-key`, `token-import`, `open`, `test`, `close`, `status`), word for word, its variable
words only the plan's UUID, a `/dev/loopN`, the `td-install-` mapping
name, a keyslot 0 or 1 and the new key's `/proc/PID/fd/N`; and none may
have an environment. The record `TD-INSTALL-ENCRYPTED-CMDLINES` carries
the distinct lines, the td-luks lines and the invocations seen, and
the host requires `format` and `add-key` among them, the two
invocations it requires to have been sampled.

The fixture then syncs and drops the clean page cache, reads every byte
of the disk with an overlap no form of the key fits in and requires
neither form anywhere (`TD-INSTALL-ENCRYPTED-KEY-ABSENT` with the byte
count, which the host requires to be the disk's capacity). It rereads
the disk's partitions and takes exactly partitions 1 and 2 from the
kernel's block inventory under the disk. The verified root's
td-luks, run with an empty environment and the key on standard
input, must accept the key for keyslot 0 with `test 0 DEVICE` and
refuse the mistyped key with exit 2; it opens partition 2 itself as
`td-oracle`, which stock td-luks can only when the partition is whole
4 KiB encryption sectors, reads every byte of the mapping for either
form of the key, and then `td-boot verify` on the mounted volume must
name the validated deployment as current and `@var` hold the reviewed
settings; it closes the mapping, `status` answering inactive (exit 4)
(`TD-INSTALL-ENCRYPTED-VOLUME` with the UUID, partition, deployment and
the mapping's bytes read, which the host requires to be the data
segment's length). Last it syncs and reports
`TD-INSTALL-ENCRYPTED-WRITTEN`, then the bare
`TD-INSTALL-ENCRYPTED-END` on which the host stops. No record carries
the key or anything derived from it; every copy the fixture holds is
zeroed on drop.

`install-encrypted-cut` stops after the second ask is refused: it
reports `TD-INSTALL-ENCRYPTED-CUT` and `TD-INSTALL-ENCRYPTED-END`, both
channels still open and the key unconfirmed, and parks for the host's
power cut. The host then requires the seeded table's ranges zero and the
LUKS2 header with both keyslots.

The protector secret never leaves td-install, so the fixture cannot
search for it; the argument and environment checks are its evidence.
Sampling may miss a short-lived process, which is why it is not proof
that no other process carried the key, and the installed system is not
booted here; `qemu-boot-encrypted` boots it.

### Selector release legs

`qemu-boot-encrypted` (td-install/DESIGN.md, ENCRYPTION.md "Acceptance
evidence", "Selector release") uses three more phases.

**`install-encrypted-key`** runs `install-encrypted` and then, after
every check, writes the recovery key's 48 digits and a newline to
the virtio serial port named `td.oracle-side`, found under
`/sys/class/virtio-ports` and opened without becoming its controlling
terminal. Firmware writes its console to every ISA serial port, so the
channel is not one. The host
backs that port with a private file. The fixture scrubs its copy and
reports `TD-INSTALL-ENCRYPTED-KEY-SENT`. The key never reaches the
console.

The two later phases mount the source and the verified root's store as
the installation phases do, so td-luks is td's. Each reads the
recovery key from `/oracle/recovery-key` in its initramfs, scrubs the
buffer it read and then removes the file, before anything else touches
the disk. The host deletes the medium when the boot ends.

**`encrypted-headers`** runs on a volume whose first-boot transition
has finished. It requires exactly one td token, device-bound, read with
`metadata`. Then, with keyslot 0's key authorizing each change and
each new keyslot under a throwaway random passphrase in a mode-0600 RAM
file held open and named by its `/proc/PID/fd/N` descriptor, it builds three states:

- an orphan keyslot 1;
- a keyslot 3 under token 2, a copy of the device-bound token naming
  keyslot 3, i.e. a superseded protector;
- a keyslot 4 under a first-boot token 0, then killed with
  `kill-slot`, which leaves token 0 naming no keyslot.

It reports `TD-INSTALL-ENCRYPTED-HEADERS-BUILT`, then
`TD-INSTALL-ENCRYPTED-END`.

**`encrypted-inspect`** takes the volume key with `volume-key` into a fresh mode-0700 directory of the RAM root. It
reads the key, then unlinks the file and removes the directory. With the
clean page cache dropped, it searches for the volume key (raw, and
hexadecimal in both cases) and the recovery key (its digits, and its
groups joined by hyphens or by spaces) in three places:

- every byte of the disk;
- every byte of the volume opened as `td-oracle` and only read by the fixture, then closed,
  with `status` answering inactive;
- `/oracle/artifacts`, the whole raw consoles the host kept from every
  boot, the installation's included, at most 64 MiB. The host also runs
  this phase over each disk copy a leg booted, before deleting the copy,
  without the file; the phase then searches no artifacts and reports 0
  for them.

Each search keeps an overlap that the longest form fits in. It reports
`TD-INSTALL-ENCRYPTED-SECRETS-ABSENT` with the three byte counts, which
the host requires to be the disk's capacity, the data segment's length
and the artifacts' length, then `TD-INSTALL-ENCRYPTED-END`. Every copy
of either key is zeroed on drop.
