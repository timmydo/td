# td-vmm

td-vmm runs a guest as the unprivileged process that opened the sandbox's
private KVM device. It uses the host's Linux x86-64 KVM API and builds
offline from the checkout. In a new session of a native td-sandbox with
`td-sandbox device NAME kvm on`, from a checkout and with the two image
paths readable by the sandbox account, run

```sh
cargo build --locked --release --manifest-path td-vmm/Cargo.toml
td-vmm/target/release/td-vmm /path/to/bzImage /path/to/initramfs.cpio 'console=ttyS0 panic=-1 rdinit=/init'
```

The `kernel-probe-initramfs` userland writes `TD-USERLAND-OK` from td-sh
and reboots. The caller owns the wall-time and output bounds and checks
the guest's evidence. A process exit alone establishes no guest verdict.

## Direct boot

The bootstrap vCPU starts in 32-bit protected mode with a flat GDT, paging off,
the Linux boot parameters in ESI and the protected-mode payload at
its preferred address (its linked address for a fixed kernel). The loader prepares a zeroed parameter page, a bounded command
line, an E820 memory map and a page-aligned initramfs below the kernel's
address limit in guest RAM. The default is 256 MiB. `--memory-mib N` accepts 256
through 65536 MiB, including the 12288 MiB used for in-guest builds.
Up to 3 GiB is low RAM. Additional memory starts at guest address 4 GiB.
E820 and the firmware CMOS registers describe the two ranges. KVM registers
them separately, and virtio rejects rings or descriptors in the PCI hole.
The initramfs stays in low memory. Both input files
are read only. The guest can address only its own memory. KVM supplies the PIC,
IOAPIC, local APIC and PIT. A CMOS real-time clock supplies UTC by default (see "Real-time clock"). COM1 provides transmit and its IRQ on line
4. The machine terminates on a guest keyboard-controller reset or, under UEFI or `--acpi`, ACPI soft-off (see "UEFI boot"). A KVM
shutdown exit, including a triple fault, is an error.

The default is one vCPU. A direct boot with `--acpi` accepts
`--cpus N` from 1 through 64, the most cores CPUID leaf 4 can count
in one package. More vCPUs than host CPUs is valid: each vCPU is a host
thread the host scheduler shares. `td-vmm --limits` prints
`cpus 64 memory-mib 65536` and LF, so a caller that sizes a guest asks
the monitor it will run. `td-vmm --limits --data-disk-rw` prints the same,
and a monitor without that option refuses it. Multiple vCPUs accept
`--control` for status,
the power button and forced power cuts. Precise serial cuts (`--cut-at`)
and S3 resume require a single vCPU. Firmware boots keep one vCPU. The
MADT, for any number of vCPUs, names each enabled local APIC, the I/O
APIC, the PIT override to pin 2 and the level-triggered PCI and SCI
lines. CPUID presents one thread per core in one socket to a multicore
guest. Each application processor waits for the guest's INIT and SIPI
before running.

The ABI follows the [Linux x86 boot protocol](https://docs.kernel.org/arch/x86/boot.html)
and the [Linux KVM API](https://docs.kernel.org/virt/kvm/api.html).

With direct boot, `--screen SOCKET` reserves the top 4 MiB of low guest RAM
for a 1280 × 800, 32-bit BGRX framebuffer. The Linux boot parameters
describe its layout and E820 reservation. Linux can use simpledrm from
the selector through kexec into the deployed kernel. A connection to
the mode-0600 Unix stream socket receives one P6 PPM image and EOF.
A dedicated thread reads the visible rows while the guest runs, so a
frame captured during repaint can contain more than one refresh.
The caller owns the private mode-0700 socket directory and removes
the endpoint after the VM exits.

By default every socket uses an absolute path with trusted ancestors.
For a hosted boot the caller holds open the private endpoint directory
and passes its path, device and inode with `--endpoint-dir DIR DEVICE INODE`.
The monitor opens the directory without following the final symlink,
checks the identity, its own UID and mode 0700, and keeps the descriptor.
In this mode each socket argument is a single filename. Both processes
address those names through their respective directory descriptors in
procfs. The monitor formats the descriptor-relative pathname in fixed
Unix socket address storage. This works inside the check host's single-UID namespace, where
host-root-owned ancestors appear unmapped. Kernel, disk and capture file
arguments retain their usual meaning.

`--pointer SOCKET` attaches a modern virtio-input tablet in PCI slot 8.
Linux exposes its absolute X/Y axes, left and right buttons and relative
wheel through evdev. Each private datagram is six bytes: little-endian
X and Y (0–32767), a two-bit button mask (left then right), and a signed
wheel delta (−1, 0 or 1). A complete report ends in SYN_REPORT. Under
the bus lock the monitor writes to posted event buffers and signals the
shared IRQ 11. It waits for room for a whole report, drops input when the
driver is disabled, and never opens a host input device.

`--vm-port SOCKET` adds a modern virtio console device in PCI slot 10.
It requires MULTIPORT and exposes one named serial port, `org.td.vm.1`,
independent of the UARTs. Queues 2 and 3 carry control messages. The
device announces port zero on device readiness and sends its name and
host-open status on port readiness. It never designates a system console.
Without the option there is no such device or socket.

The host end is a relay listening on a private mode-0600 Unix stream
socket. It stays open to the guest between supervisor conversations.
Until the guest opens the port the relay closes incoming connections.
Each pass accepts up to 16 connections and keeps only the last accepted.
Replacement, observed disconnect, guest close, loss of bus mastering and
reset discard staged bytes. Disconnect is detected on the next socket
read or write. Already read input can still reach the guest after a
timeout, even if it was waiting for receive buffers. With no client the
relay consumes and discards guest output. The supervisor and compositor
own framing, request IDs and timeouts (`td-vm/DESIGN.md`).

One worker polls the socket without blocking outside the bus lock.
Under that lock it serves at most one chain each on queues 0 (guest
receive) and 1 (guest transmit) per pass, using the shared IRQ 11.
It holds up to 4096 bytes from the host and one guest write of at most
131,200 bytes. Partial transfers retain their suffix and stop further
reads in that direction until there is room. The worker sleeps 5 ms
when neither data queue makes progress.

With either boot path, `--keyboard SOCKET` attaches one untranslated AT
keyboard on i8042 ports 0x60/0x64, IRQ 1. The Linux atkbd driver
registers a normal evdev keyboard. Each datagram at the private
mode-0600 Unix socket carries two bytes. Byte one is 0 for make or
1 for break, with bit 1 set for an extended key. Byte two is a Set 2
scan code from 0x01 through 0x83. For example, `00 5a` presses Return
and `01 5a` releases it. The queue admits an entire multi-byte scan sequence
once it fits. The guest reads one byte at a time, with command replies first. A full 64-byte queue applies backpressure to the
receiver. An inhibited or scanning-disabled keyboard ignores new keys.
The guest can query the ID and scan set and enable scanning. LED and
typematic commands are acknowledged. The caller supplies repeated presses.
The endpoint lifetime and directory requirements match the screen.
The keyboard socket carries no pointer events or VM control commands.

With `--serial-input SOCKET`, COM1 also receives the bytes of each
datagram on a private mode-0600 Unix socket. A datagram can hold up to
4096 bytes. Oversized datagrams are discarded whole. Linux reads the
bytes in order from ttyS0. The receiver holds up to 16 bytes with the
FIFO enabled and one otherwise. The socket worker waits for space.
A nonempty FIFO below its programmed trigger reports the receive
timeout interrupt immediately. Output still goes to standard output,
each byte flushed as COM1 transmits it, so a prompt that ends no line
reaches the host at once.
Serial input works independently of the paired Ethernet link.

With `--side-serial FILE`, COM2 exists at 0x2f8 with IRQ 3: the same
UART model as COM1, transmit only, each byte appended to `FILE` as
the guest writes it to the transmitter. It is a private channel for a
host test: Linux names it ttyS1, and the guest's console is ttyS0.
Under `--ovmf`, that firmware leaves COM2 out of its console is a
property of the pinned OVMF build (its boot manager names only COM1),
not of the monitor, so a host test that relies on it checks that the
file holds what its guest sent and nothing else. `FILE` must be an
empty regular file the caller created;
the monitor opens it without following a symlink, blocking on a FIFO
or becoming its controlling terminal, refuses any other file or one
with contents, so no stale byte is read as the guest's, and locks it
so no second monitor appends. Without the flag no UART answers at
0x2f8 and Linux finds no ttyS1 there. Each byte is in the file before
the vCPU runs on, so the file holds everything the UART has
transmitted; a guest that must know its bytes arrived waits for its
tty to drain, as closing the port does.

With `--cut-at LINE`, the monitor cuts power when COM1 transmits the
newline that ends a line containing `LINE` (1 to 255 bytes, no line
break): the vCPU thread flushes the console, reports the cut on standard
error and exits the process with status 3, before the guest runs another
instruction. Every disk write the guest saw complete before printing
the line is already in its image, and every TPM command in the TPM
state, persisted per command. With the one vCPU, a transmitter that is
empty as soon as it is written, and a guest that writes the line
through its console as it commits, nothing the guest did after the
line ran; output the guest buffered elsewhere is beyond this. A host
test uses this to land a power cut exactly at a commit the guest
reports, which no host-side poll of the console can. A line longer than
1024 bytes never matches.

## Real-time clock

Ports 0x70 and 0x71 present an MC146818 real-time clock, the one Linux's
rtc-cmos driver and the firmware drive. Guest time is a reference plus
an offset. The reference is the host's UTC, or with
`--rtc-base YYYY-MM-DDTHH:MM:SSZ` that time at start, advancing with the
host's monotonic clock. A guest that sets the clock changes only the
offset, so its time lasts for the life of the VM, and nothing reaches
the host's clock.

Linux under KVM takes its first wall clock from KVM's clock instead, so
it is the host's time even with `--rtc-base`. A kernel with RTC_HCTOSYS,
as td's is, sets the time from this clock when rtc-cmos registers it.

The time registers read in the encoding register B selects: packed BCD
or binary, 24-hour or 12-hour with the PM bit. Setting SET in register B
halts updates: reads return the time latched then, and writes change the
latch. Clearing SET takes the latch as the new time, with the weekday
derived from the date and the century from register 0x32. Both firmware and
direct ACPI boots advertise register 0x32 in the FADT. A guest that
sets the year without the century reads years below 70 as 20xx and the rest
as 19xx, the pivot Linux applies when it reads the clock. Fields that do
not form a valid date, are not valid BCD, or exceed 99 leave the time as
it was. A time register written while SET is clear changes that field at
once. Register A keeps its divider and rate bits, and its
update-in-progress bit always reads clear. The alarm registers read back
what the guest wrote. The clock raises no interrupt, so register C
reads zero and an alarm never fires; register D reports valid time. A
firmware boot reads its memory sizing from the same ports, and other
CMOS bytes read zero.

## UEFI boot

With a sandbox KVM grant and the code, variables template and disk available
in the sandbox, a published server image boots as follows:

```sh
td-vmm --ovmf code.fd vars.fd --memory-mib 2048 --disk-rw server.img --net isolated
```

The bootstrap vCPU starts at its architectural reset vector. Slot 1 maps
the read-only firmware code ending at 4 GiB. A private flash array below
it starts with the supplied variables, including EFI boot entries and
their load options. The pair fills 2 or 4 MiB. The firmware can program
individual bytes, read status and erase 4 KiB blocks. Each invocation
starts from the input template, which the monitor opens read-only. The KVM
identity-map and TSS pages sit below the ROM. Firmware sees one bootstrap
processor with APIC ID zero, low-memory sizing in CMOS, a read-only
fw_cfg PIO interface and a PIIX power-management timer. Its ISA bridge
occupies PCI slot 1, ahead of the primary disk, seed disk and NIC.

The monitor describes the platform in ACPI tables. fw_cfg serves them
in QEMU's linker/loader form: an RSDP blob, a tables blob and the
`etc/table-loader` commands. OVMF allocates both blobs, adds their
addresses to the pointer fields and stores each checksum. It installs
only tables whose checksum then verifies, so the blobs leave every
checksum byte zero. The FADT (revision 3) declares the PIIX PM1 event
and control blocks at I/O 0xb000 and 0xb004, the PM timer at 0xb008 and
SCI on IRQ 9. It has no SMI command port, so the platform is always in
ACPI mode and PM1 control always reads SCI_EN set. It also declares
legacy devices and an i8042 controller. Under firmware no PM1 event ever
latches, and the DSDT's only sleep state is S5 with SLP_TYP 0, so a guest
power-off, by Linux or by firmware ResetSystem, writes SLP_EN with that
type and the monitor ends the machine as it does on a keyboard-controller
reset. SLP_EN with another type is ignored there; a direct boot can also
offer S3, below. The DSDT's one PCI root bridge
decodes buses 0–255 and I/O ports 0–0xcf7 and 0xd00–0xffff, holding
back the configuration ports at 0xcf8. Its memory
windows are the legacy VGA range and the hole from the end of low RAM to
0xfebfffff. Its `_PRT` routes every slot's INTA through INTD to global
line 11, which the MADT makes level-triggered at the I/O APIC. A direct
boot without `--acpi` has no routing table, and its guest keeps IRQ 11
edge-triggered: there, once the guest acknowledges one function while another still asserts the
line, no further edge would come and that function's interrupt would be
lost for good, so after any guest access that clears one source while
another remains, the monitor lowers and raises the line. A level-triggered
guest sees at most a spurious interrupt from it.

Linux must not depend on the PIT's interrupt, which KVM can leave pending
and undelivered: a guest that ticks from it then stops for good, spinning
at its next wait for a tick. Three things keep it off. CPUID's
hypervisor bit makes Linux look for KVM's leaves, take the TSC frequency
from kvm-clock and skip the delay loop that counts ticks. The MADT makes
it tick from the local APIC timer. The PM timer lets it calibrate that
timer without ticks. A direct boot without `--acpi` has only the first.
Linux there keeps the 8259 PIC and goes on ticking from the PIT, so boot
a whole system with `--acpi`. `--sound-hotplug` cannot, so
`native-boot-audio-hotplug` can still stop this way. So can the small
guests that `native-boot-kernel` and `native-boot-erofs` boot without
tables to show that Linux runs there.

A direct boot has the same tables only with `--acpi`, since no firmware
runs the loader: the monitor applies its commands itself, placing the
RSDP at 0xe0000, where Linux scans for one, and the tables from 0xe1000.
Both lie in the reserved E820 range below the cloud identity's 0xf0000,
which a kexec preserves, so a kernel the first one hands off to finds
them by the same scan. The platform registers then answer as under
firmware: PM1, the PM timer and soft-off, and the fw_cfg PIO interface
serving the same files, which Linux has no device to probe. `--acpi`
refuses `--sound-hotplug`, whose PCIe port signals on line 10, which no
routing table names.

A single-vCPU direct ACPI boot with a control socket offers
suspend-to-RAM. Its DSDT carries `\_S3` with SLP_TYP 1. Without the
socket or with multiple vCPUs the DSDT omits S3 and PM1 ignores that
sleep type. Linux keeps suspend-to-idle.
The monitor itself plays the firmware's resume role, as the FACS sits at
a fixed address there. When the guest writes SLP_EN with that type, the
vCPU parks until `wake` or `resume` arrives on the control socket
(see [Machine control](#machine-control)). RAM, devices and
the host clock carry on, so the guest's boot time includes the sleep.
On wake, one entry with `immediate_exit` completes the guest's pending
port write. The vCPU then restarts in real mode, at the architectural
reset values with no interrupt pending, at the 32-bit waking vector the
guest stored in the FACS; a guest that set only the 64-bit vector stops
the machine. PM1 status reports WAK_STS until the guest clears it.

A `wake` that arrives while the guest still runs is kept for its next
suspend. That protects a host that wakes on a marker the guest prints
before its final SLP_EN write, which can come first. On standard error
the monitor prints `td-vmm: suspended to RAM` once that write is taken,
after publishing the power state, and the vector it resumed at after
restoring the running state. A host that
waits for the suspended line cannot race the write; the line is printed
even when a kept wake means the vCPU never parks. A UEFI boot offers no
S3: resuming there is the firmware's work, which OVMF would need
platform support for that the monitor does not provide.

A direct ACPI boot with a control socket, with any number of vCPUs,
also has a fixed-feature power button: its FADT leaves PWR_BUTTON
clear, so Linux's ACPI button driver adds one. The control socket's
`button` (see [Machine control](#machine-control)) latches
PWRBTN_STS, PM1 status bit 8. While the guest sets PWRBTN_EN, enable
bit 8, the monitor holds SCI line 9 raised until the guest clears the
status by writing it with one. Linux then reports `KEY_POWER` on its
`Power Button` input device and counts the event in
`/sys/firmware/acpi/interrupts/ff_pwr_btn`. What the press does is the
guest's policy: it asks, and a guest without a handler ignores it. A
press before the guest enables the button is lost, since ACPICA clears
the status as it installs its handler, as on hardware. A press while
suspended to RAM waits for the wake. A UEFI boot has no button.

With `--tpm STATE`, a UEFI machine or a direct boot with `--acpi` has
td's own TPM 2.0 ([td-vtpm](../td-vtpm/DESIGN.md)) behind the PC Client
FIFO (TIS 1.3) interface: five 4 KiB locality windows from 0xfed40000.
The interface identifies as TIS 1.3 for TPM 2.0, vendor 0x7464, with
64-byte bursts and no interrupts. A command executes synchronously when
the guest sets tpmGo, so the TPM is never busy. Commands and responses
hold at most 4096 bytes; once a command's tag and size (its first six
bytes) are in, go runs what arrived even when the size is smaller than
that or the buffer is full, and the TPM refuses the size. One locality
is active at a time: a request while another is active is dropped, not
queued, and seize is an ordinary request. Firmware and Linux use
locality 0.
The DSDT then adds `\_SB.TPM_` (`MSFT0101`, its windows as fixed
memory), and a revision 4 TPM2 table with start method 6 joins the
RSDT. OVMF measures the boot into the TPM and hands its event log to
Linux, whose `tpm_tis` driver binds the device. A direct boot has no
firmware to measure it, so its PCRs start at their reset values and its
kernel has no firmware event log.

`STATE` holds the TPM's non-volatile state. A missing or empty file is
a new TPM, seeded from the host's `/dev/random`; a fresh path is how a
caller asks for another TPM. An empty file is one a creation left
before its first write. Any other file must be a regular file td-vtpm
accepts; symlinks are refused, and a FIFO cannot stall the open. The
monitor holds an exclusive lock on the state's inode for the machine's
lifetime and refuses a file another monitor holds. After every command
that changed the non-volatile state it removes any stale `STATE.new`,
creates it exclusively with mode 0600, locks it, writes the whole state,
syncs it, renames it over `STATE` and syncs the directory. The file
therefore always holds one complete state, and the lock moves with it.
A guest that keeps changing non-volatile state costs two syncs and a
rename per command on the vCPU thread, as with swtpm. A failed write or
entropy read stops the machine. Each boot is a new process, so a guest
reboot or a killed monitor is a TPM power cycle: without `Shutdown`
first, the next `Startup` sees an unclean stop.

With `--screen SOCKET`, PCI slot 5 presents a VBE linear framebuffer
to the firmware's graphics output driver. BAR 0 maps 4 MiB of dedicated
video memory in the guest PCI window. The firmware programs a packed
32-bit BGRX mode through the VBE ports. Linux inherits the GOP scanout
and drives it with simpledrm. The socket returns visible RGB rows at the
current dimensions or EOF while no supported mode is active. The guest
can move or disable its PCI mapping. The host captures pixels only from
the video buffer. The optional keyboard uses the same i8042 device and
private socket as direct boot. The EFI fallback test writes two distinct
colors to the Linux framebuffer and checks both pixels in the full
1280×800 frame returned by the socket.

Firmware discovers the virtio disk, reads its EFI system partition and
launches the default EFI executable. The disk supplies the kernel,
selector and command line.

With `--cdrom-ro server.iso` in place of the disk, firmware reads the
El Torito catalog. The primary slot holds a legacy virtio-scsi controller
with one immutable CD-ROM at target 0, LUN 0. OVMF and Linux use the
32-byte CDB and 96-byte sense layout. The storage worker serves the split
request queue (queue 2). Control requests on queue 0 do no disk I/O
and complete on the vCPU. The drive serves 2048-byte logical blocks from
a shared-locked regular file opened read-only. Out-of-range reads and
writes return SCSI sense data. There is no media exchange. This mode
takes no seed disk. Linux exposes the medium as `/dev/sr0`.

## Raw block device

Append `--disk-ro IMAGE` to present one raw disk as `/dev/vda`.
`--disk-rw IMAGE` gives the guest write access to the existing image
and takes an exclusive file lock. Use a disposable copy for installation
and recovery tests. Read-only sessions use a shared lock and open the
image read-only. Images have a nonzero size in whole 512-byte sectors.

`--data-disk-rw IMAGE` adds one more writable virtio disk to a direct
boot, with an exclusive lock and the serial `td-vmm-disk000000002`. It
takes PCI device 3, the network device's, so it does not go with `--net`.
Linux names it after the other virtio disks: `/dev/vdc` beside `--disk-rw`
and `--install-target`.

`--sata-disk-rw IMAGE`, given once or twice, adds writable SATA disks beside
whatever else the machine has, with either boot method and with every
installer medium and target: disks a person's machine already holds. Each
has an exclusive lock, 512-byte sectors, an AHCI adapter of its own at PCI
device 11, then 12, the model `td-vmm SATA disk` and the serial
`td-vmm-sata000000001`, then `td-vmm-sata000000002`. No firmware boot order
names them. Linux gives them `sd` names, which a USB medium shares.

`--disk-health sound|failing|silent|stuck` gives every NVMe and SATA disk of the
machine a made-up health record. `sound` is an NVMe health log (log page 2)
with 3% of its life used and a good SMART verdict with no bad place;
`failing` has 12 media errors in the log, a SMART verdict that the disk is
about to fail and 8 places that cannot be read. With `silent` an NVMe disk
never completes a request for that log, and a SATA disk is sound. With `stuck` a
SATA disk gives the failing verdict and never completes SMART READ DATA until
the host resets its link, and an NVMe disk is sound. Without the
option the log is empty and the SATA disk aborts SMART. SMART READ DATA and
RETURN STATUS are all of SMART that is there. The option needs such a disk; a
CD drive has no record.

For offline write-prefix tests, `--write-log NEW` creates a private,
exclusive log for the primary writable virtio disk (`--disk-rw`).
The log starts with the eight ASCII bytes `TDVMLOG1` and the disk
size. Each record gives the byte offset and byte count followed by
that many bytes, or two zeroes for an explicit flush. All integers
are little-endian u64. A nonempty write is one record regardless of
descriptor or host chunk boundaries. The worker records each chunk
from the same buffer it wrote, once across any retries. Reads and
invalid requests have no record. A failed log operation, write or
sync on a logged disk stops the monitor. Use the log only after a
successful guest run and monitor exit. The guest must quiesce disk
I/O before shutdown. On a multicore guest even a successful reset or
soft-off can interrupt the worker and leave a partial record. The log contains disk data and grows with writes.
Use a disposable disk and a fresh log path.

With `--control SOCKET --pause-on-full`, a virtio `--disk-rw` write
that hits host ENOSPC or EDQUOT stays pending. The storage worker
retains the current chunk (at most 8192 bytes) and its offset. An
explicit `resume` retries that same chunk, including any prefix already
written. The worker holds no bus or power lock during host I/O.
Until the whole request finishes, no later virtio disk requests
run and each vCPU parks before its next KVM entry. A later chunk
of the same request can pause again without releasing the vCPUs.
This is cooperative. It cannot interrupt an entry already in progress
and it does not stop device clocks. Shutdown cancels the wait.

This option requires both the control socket and a writable primary
virtio disk. Other disks, read errors, other write errors and all
flush failures retain their usual guest-visible error handling.
Repeating a failed sync cannot recover lost writeback.

With either boot method, `--install-target IMAGE` presents an existing,
exclusively locked writable raw disk. Direct Linux boot can attach a
writable installation source with `--disk-rw SOURCE --install-target DEST`.
Its destination virtio serial is `td-install-test`, the serial the
unattended installation fixture accepts.
With `--install-source-ro IMAGE`, OVMF boots the read-only hybrid disk at PCI
slot 2 and the installer target appears as `/dev/vdb`. The source keeps
512-byte sectors for the embedded GPT even with a 4Kn destination.
With an optical boot medium the target appears as `/dev/vda`. The
firmware boot order names the CD-ROM at PCI device 2, SCSI target 0,
LUN 0, including when the target contains a bootable EFI partition.
For a detached boot, this target alone occupies PCI device 2. With a
raw primary disk it occupies device 3 and appears as `/dev/vdb`. Both
detached configurations name the target's actual PCI device in the
read-only fw_cfg `bootorder` file. The seed and
installer target share one slot. `--install-target-ro IMAGE` selects the
same serial, PCI slot and firmware boot order, opens the image read-only
with a shared lock and exposes the virtio read-only feature. The installer
uses this attachment to verify refusal on a protected destination.
`--install-sector-size 512|4096` selects the logical sector size for the
installer target and any preceding `--disk-ro` or `--disk-rw` disk. The default is 512.
Both images must contain whole logical sectors. For 4096-byte sectors
the device offers VIRTIO_BLK_F_BLK_SIZE and reports 4096 in blk_size.
Virtio capacity and request offsets still count 512-byte sectors. Reads
and writes must start and end on a logical sector boundary.
The optical drive retains its own geometry.

One worker serves virtio block and optical requests in turn.
The queue notify only marks the queue. The worker takes the ring and
cursor under the bus lock, then serves every posted request, including
FLUSH's `fdatasync`, with the lock released, so the guest keeps running
while the host disk is slow. It writes the cursor back and raises the
interrupt under the lock again. A flush on a busy host can take
seconds; on the vCPU thread it stopped the whole single-CPU guest and
broke the guest's own deadlines. The guest that asked still waits. One whose
disks are thrown away can mount its file systems without flushes instead, as
the forge's checks do (`td-forge/DESIGN.md`, "Disposable td guests"); the
monitor has no option to skip one. The worker takes a queue only while
the driver reports DRIVER_OK and the device may master the bus, and
starts each search after the disk it last took, so one busy disk cannot
starve the other. The vCPU waits for the worker before a driver write
that resets the disk or moves its queue, and before a PCI command write
that could clear its bus mastering or I/O decode, so no request touches
guest memory after the driver withdrew either. Each pass uses a duplicate of the
locked file descriptor. The worker runs only with a virtio disk or
optical drive attached.

NVMe, AHCI (including ATAPI) and USB storage share a separate worker.
The vCPU handles register writes that cannot cause disk I/O directly,
including interrupt acknowledgements. It posts NVMe configuration
and submission doorbells, AHCI command issue and xHCI doorbells under
the bus lock, copying the address and bytes out of the KVM exit page.
An NVMe completion head advance takes effect before returning to the
guest even when the freed space requires posting work to resume a
stalled submission. This lets IRQ 11 fall before the guest sends EOI.
The worker takes one controller at a time in slot rotation and releases
the lock for DMA and host I/O. An NVMe completion and an xHCI event are
published by one byte, the one with the phase or cycle bit that polling
guests watch: the entry is written whole with that bit unchanged, then
the byte alone. An xHCI command or transfer ring entry is taken the other way
round: the byte with its cycle bit is read alone, then the entry it gives
away. One positioned transfer may copy its bytes in any order, but x86-64
keeps the stores, and the loads, of two calls in order.
The decoded BAR and interrupt contribution remain visible until the
worker returns the controller, updates the shared IRQ and wakes waiters.
A later access to the same BAR or its PCI configuration waits with the
lock released. This orders reads, resets, BAR moves and disabling DMA
after the command. Other bus workers continue, but a slow command
can delay the next controller's disk work. A vCPU waiting on a busy
controller still holds the platform lock, which serializes other
vCPUs' port and MMIO exits. A single-vCPU shutdown drains posted
controller writes.

`--install-bus nvme` presents the installer target, and a `--disk-ro` or
`--disk-rw` disk ahead of it, as NVMe controllers in the same PCI slots.
A virtio installation source stays virtio. Linux probes NVMe controllers
asynchronously, so the slot order normally but not certainly gives
`nvme0n1` and `nvme1n1`; identify a disk by its serial. The firmware
boot order names the target's slot as
`/pci@i0cf8/pci8086,5845@N/namespace@1,0`, the form OVMF translates for
NVMe whatever the controller's PCI ID.
Each controller has the NVM Express class code, PCI ID 1b36:0010,
subsystem 1af4:1100, a 16 KiB memory BAR and the shared INTx line on
IRQ 11. It implements the
[NVMe 1.4](https://nvmexpress.org/specifications/) registers, pin-based
interrupt masking and one namespace. Identify reports the disk serial
space-padded, a subsystem NQN and namespace UUID derived from it, and
the selected logical block size. A read-only target sets the
write-protected namespace attribute and refuses writes. The admin queue
and up to eight I/O queue pairs hold 2 to 256 entries in contiguous
guest RAM, checked when created. The controller worker runs
commands on doorbell writes. A full completion queue holds
further submissions until the host advances its head, which may pass
only posted entries. Read, write and flush use PRP data pointers and
PRP lists, at most 512 KiB per command. There are no SGLs, fused
operations, metadata or namespace management. A PRP outside guest RAM
fails that command with a data transfer error; a failed write may have
written its earlier pages. The image holds every write the host
completed after a flush, a forced-unit-access write, any write while the
volatile write cache is disabled, disabling that cache or a shutdown
notification. A controller reset also flushes, but cannot report a
failure. Asynchronous event requests stay
pending, up to four. Disabling the controller discards every queue.

`--install-bus ahci` places the same disks behind AHCI host bus adapters
instead, one per PCI slot. Each has PCI ID 8086:2922 with the AHCI class
code, a 4 KiB memory BAR at BAR 5 and the shared INTx line. It implements
the [AHCI 1.3](https://www.intel.com/content/www/us/en/io/serial-ata/ahci.html)
HBA and port registers with 64-bit addressing, 32 command slots and one
port holding an ATA disk with 512-byte sectors; a 4096-byte installer
sector size is refused. Linux names the disks `sda` and `sdb`, with the
same asynchronous-probe caveat as NVMe. The firmware boot order names the
slot as `/pci@i0cf8/pci8086,2922@N/drive@0/disk@0`, the Q35 SATA form
OVMF translates to that slot's port 0. The link is up from power-on; the
device sends its signature register FIS once the host enables FIS
reception, and again after COMRESET or a released soft reset. PxSCTL.DET
4 takes the PHY offline until DET returns to 0. A host bus adapter reset
clears both enables. FISes are posted only while reception is enabled.
The controller worker executes issued slots when it processes the
command issue write. IDENTIFY, 28- and 48-bit READ and WRITE in DMA and PIO form, FLUSH
CACHE, SET FEATURES, the power-mode commands and READ LOG, which returns
empty logs, are implemented. Identify reports the space-padded serial,
LBA48 capacity and a non-rotating device without NCQ. PIO reads also post
a PIO setup FIS with the ending status. Data follows the PRD table; a
short table, a region outside guest RAM, a range past the disk or a write
to a read-only disk aborts the command with ABRT and a task file error,
and an aborted write may have written its earlier regions. After a task
file error the port leaves the remaining issued slots until the host
clears PxCMD.ST. READ VERIFY and unknown SET FEATURES subcommands succeed
without effect. A command list, command table or received-FIS area outside
guest RAM is a host bus fatal error. The image holds every completed write
after FLUSH CACHE, standby, disabling the write cache, or any write while
it is disabled.

With `--cdrom-bus ahci`, the `--cdrom-ro` medium is an ATAPI drive on
such an adapter in PCI slot 2 instead of the virtio-scsi CD-ROM, and an
installer target takes the secondary slot, staying virtio (`/dev/vda`)
unless `--install-bus` says otherwise. The firmware boot order names
the slot as `/pci@i0cf8/sata@2`, which OVMF translates generically, so the
packet drive's boot option under that slot matches. The port signs as a
packet device. IDENTIFY DEVICE aborts and DEVICE RESET completes with
that signature, and IDENTIFY PACKET DEVICE describes a removable CD-ROM
with 12-byte packets. PACKET carries the SCSI command block from the
command table to the same read-only optical drive as the virtio-scsi
CD-ROM, in DMA or PIO form. A packet drive cannot advertise a transfer
limit, so a READ is refused only when its byte count would not fit the
32-bit transfer count. A failed packet reports its sense key in the error
register: an unreadable image is a medium error, and a PRD table that
cannot hold the data is an aborted command. REQUEST SENSE returns the
sense of the packet before it; any reset clears it. Linux names the drive
`sr0`.

With a primary disk attached, `--seed-ro IMAGE` adds a second raw disk on
`/dev/vdb`. It has a read-only descriptor, shared lock and read-only
virtio feature. Each disk has a separate PCI slot, I/O BAR, device ID and
128-entry split queue. The devices share INTx on IRQ 11, asserted until
all asserting functions have cleared or masked their interrupt. Device requests
use checked guest physical offsets and sector ranges. A malformed ring
fails the run. The disk supports scatter/gather reads and writes, flush
and device identity. Every request is served while the vCPU is stopped.
The read-only EROFS fixture's initramfs prints `TD-EROFS-RO-OK` only
after the kernel mounts the attached image and td-util reads its expected
sentinel. Its device interface is specified by
[Virtio 1.2](https://docs.oasis-open.org/virtio/virtio/v1.2/virtio-v1.2.html).

## USB storage

`--usb-ro IMAGE` attaches a read-only raw image as a USB 2.0 high-speed
mass storage device on an xHCI controller in PCI slot 9, in place of a
primary medium. An installer target then takes the secondary slot, and the
firmware boot order names the controller as
`/pci@i0cf8/usb@9/storage@1/channel@0/disk@0,0`, which OVMF matches by its
PCI slot. Linux sees a removable SCSI disk, normally `sda` beside a virtio
or NVMe target and `sdb` beside an AHCI one; SCSI disks probe
asynchronously.

The controller has QEMU's xHCI identity (1b36:000d), a 16 KiB memory BAR
and the shared INTx line. It reports interface version 1.0 and implements
the
[xHCI](https://www.intel.com/content/www/us/en/products/docs/io/universal-serial-bus/extensible-host-controler-interface-usb-xhci.html)
capability, operational, runtime and doorbell registers with 64-bit
addressing, four device slots, one interrupter with a single event ring
segment and one USB 2.0 root port described by a supported protocol
capability. Byte and word reads of a register return its part. The device
is in the port from power-on. Starting the controller reports the
connection; a port reset enables the port in U0 and resets the device.
The worker runs the command or transfer ring on each doorbell,
up to 256 commands or 64 transfer descriptors of at most 512 TRBs a ring;
the rest wait for the next doorbell. Enable Slot, Disable Slot, Address
Device with or without the block-set-address flag, Configure Endpoint,
Evaluate Context, Reset Endpoint, Stop Endpoint, Set TR Dequeue Pointer,
Reset Device and No Op are implemented; the output device context carries
the slot state, address and endpoint states and dequeue pointers. Stop
Endpoint refuses a halted endpoint, and Set TR Dequeue Pointer requires a
stopped one. Transfer rings follow link TRBs and complete Setup, Data,
Status and chained Normal TRBs, with events on interrupt-on-completion and
on short packets where asked. A stopped ring runs again when its own
doorbell rings. Command ring stop and abort report a stopped ring and keep
its address. A command or transfer ring outside guest RAM, four link TRBs
in a row or a longer descriptor is a host system error that halts the
controller. A context outside guest RAM fails its command with a
parameter error, a data buffer outside it stalls the endpoint, and an
event ring outside it leaves events undelivered. A full event ring drops
the event.

The device has one configuration with a bulk-only SCSI interface on bulk
endpoints 1 IN and 2 OUT. It answers the standard descriptor (including
the device qualifier), address, configuration, interface, status and
feature requests, GET MAX LUN and the bulk-only reset; other requests
stall. A command block wrapper of the wrong size or signature, or naming
another LUN or block length, stalls the IN endpoint until that reset. The
SCSI disk answers TEST UNIT READY, REQUEST SENSE, INQUIRY with the serial
VPD page, MODE SENSE with the write-protect bit, READ CAPACITY (10 and 16),
READ and WRITE (6, 10 and 16), SYNCHRONIZE CACHE, START STOP UNIT and
PREVENT ALLOW MEDIUM REMOVAL. A range past the image, a write to the
read-only image or an unknown command fails with sense data; the failed
command moves no data, and a data-out phase is consumed and discarded. A
transfer direction that disagrees with the command is a phase error that
moves no data.

`--usb-stick IMAGE SOCKET` attaches a writable image as the same device
beside any other medium, also on a direct kernel boot; it does not go with
`--usb-ro`. The private datagram socket accepts `detach` and `attach`,
which pull the device out of the port and put it back. Each sets the
port's connect change and raises its event. While the port is empty a bus
reset and a doorbell do nothing and Address Device fails with a transaction
error, so an open transfer stays unanswered until the driver, told of the
change, stops its endpoint. The same image put back is a new device to the
guest, with a new disk sequence number.

## Sound

`--sound silent` adds a modern virtio PCI sound device. Linux uses its
built-in virtio-snd driver to publish one playback PCM. It accepts
48 kHz stereo signed 16-bit little-endian frames. There are no capture
streams or mixer controls. `--sound PATH` exclusively creates a private
WAV file and records the frames as each period plays. The monitor caps
the capture at 768 MiB. The monitor and guest never open a host audio device.

The option can be supplied twice for two independently clocked cards in
PCI slots 6 and 7. Each capture belongs to its card. Both share IRQ 11.
For direct kernel boot, `--sound-hotplug SOCKET` places the second card
behind a PCIe root port in slot 7. The card starts absent. The private
datagram socket accepts `attach` and `detach`. The native Linux pciehp
driver handles the slot's attention button and power controller. On
removal the card remains accessible until the driver powers it off. Power
loss clears its BAR, virtqueues, timer and interrupt. The port signals on
IRQ 10 so driver teardown can synchronize the downstream device's IRQ 11.

Each device has a 4 KiB memory BAR, four split queues and one shared INTx
line. The driver supplies the descriptor, available and used ring addresses
separately. Every ring and buffer must fit in one guest RAM region. A
timer consumes one playback request per period under the same bus lock as
the vCPU. It accesses guest memory through bounded positional file I/O,
publishes the completion and updates IRQ 11 if the driver requested it.

## Isolated guest network

`--net isolated` attaches a legacy virtio-net PCI function in slot 3 for direct boot or slot 4 for firmware boot.
Without the option the machine has no NIC. Its receive and transmit queues
use the same checked split-ring implementation and IRQ 11 as the disks.
Only the MAC feature is offered. Each transmitted Ethernet frame can produce
one local reply in a posted receive buffer while the vCPU is stopped. Frame storage
is bounded by the 1500-byte MTU, and an unavailable receive buffer drops the
reply. Every VM has its own segment entirely inside the monitor process.

The guest's MAC is `02:54:44:00:00:02`. Its sole peer answers ARP for
`192.0.2.1`, offers and acknowledges the DHCP lease `192.0.2.2/24` for
one hour, and supplies itself as the DNS server. An IPv4 A query for
`fixture.test` returns `192.0.2.42`. The isolated segment has no default route,
TAP device, host sockets or packet forwarding. It works with sandbox
network access disabled.

With `--net pair-server` and `--net pair-client`, the caller passes the
two ends of an unnamed connected Unix datagram socketpair as the monitors'
standard input. Each datagram carries one Ethernet frame. Each side retains
its private DHCP/DNS peer. The client gets `192.0.2.3` and MAC
`02:54:44:00:00:03`. ARP for the other guest and unicast to its MAC cross
the link. Guest Linux supplies TCP. Both guests can run inside one sandbox
with network access off.

`--net pair-server-time` is `pair-server` with two time servers. The private
peer answers A queries for `time.cloudflare.com` and `time.nist.gov`, the two
names that td-time asks, with 192.0.2.4 and 192.0.2.5, and AAAA queries for
them with no address. It answers ARP and SNTP (UDP port 123) for both and says
the host's time. No packet leaves the monitor.

The `feed-guest` and `feed-server` pair uses the same private socket
transport and MACs. It leases 10.0.2.15 to the application guest and
10.0.2.2 to the peer running td-feed, the address admitted by the stock
application manager. The local DHCP and DNS responder uses 10.0.2.1.
Neither guest receives a default route.

A receive thread stages one MTU-bounded frame and raises the shared IRQ to
wake the vCPU. The vCPU services the posted RX ring on its next I/O exit.
IRQ level changes, queue resets and frame delivery serialize on the same
bus lock. The receive thread never accesses guest RAM. Oversized datagrams,
congestion, and missing RX buffers can drop frames.

## User network

`--net user` gives the guest outbound IPv4 through the host's own
sockets, without root, a TAP device or packet forwarding: a monitor
thread terminates the guest's TCP and UDP and opens ordinary host
connections on its behalf. The guest can therefore reach exactly what
the unprivileged account running td-vmm can reach, from that account's
network namespace; it gains no address of its own on any host network,
and nothing on the host can connect into it. In a sandbox with network
access off the guest reaches that namespace's loopback and nothing else.

The virtio-net function, its queues, the receive thread and the
one-frame staging described in "Isolated guest network" are unchanged:
the NIC's wire is one end of a private Unix datagram socketpair the
monitor creates, one Ethernet frame per datagram, and the other end
belongs to the router thread. Every frame the guest transmits crosses
the wire; no reply is produced on the vCPU. The NIC accepts from the
wire only frames from the router's MAC to the guest's MAC or to
broadcast, of any type, so broadcast DHCP replies arrive. The router
never touches guest RAM, the bus lock or an IRQ line; it only sends and
receives frames on its end, so its pace reaches the guest only through
the socketpair's buffer and the receive thread's staging, either of
which can drop a frame.

The segment is 10.0.2.0/24. The guest's MAC is `02:54:44:00:00:02`. The
router is the DHCP server at 10.0.2.2: DHCP (UDP from port 68 to port
67, broadcast or to 10.0.2.2) is answered before any destination
mapping, leasing 10.0.2.15 for one hour with router 10.0.2.2 and DNS
server 10.0.2.3. A reply goes broadcast, or unicast to the guest when
its request names 10.0.2.15 as ciaddr, as a renewal does (RFC 2131,
4.1). The router answers ARP for 10.0.2.2 and 10.0.2.3 with
`02:54:44:00:00:01`, and only for those; it ignores other ARP, IPv6 and
every frame not from the guest's MAC to its MAC or broadcast. IPv4 must
be unfragmented with a valid header checksum, and apart from DHCP it
must come from 10.0.2.15.

The host resolver is `--dns IPV4[:PORT]` (port 53 by default, port 0
refused) when given, or else the first IPv4 `nameserver` in the host's
`/etc/resolv.conf`, read once at start, following its link; IPv6
nameservers are skipped. A missing file or one with no IPv4 nameserver
starts the network with no resolver: 10.0.2.3 is then refused like any
unlisted destination, and everything else works. `--dns` requires
`--net user` or `--net public`; the public network takes only `--dns`
and never reads resolv.conf ("Public network" below).

Destinations map as follows ("Public network" below narrows them);
anything not listed is refused (TCP RST, UDP dropped):

- 10.0.2.2 is the host's loopback: a connection to 10.0.2.2:PORT is a
  host connection to 127.0.0.1:PORT. This is the address td's VM feed
  and the stock application manager already name (`td-vm/DESIGN.md`).
- 10.0.2.3 port 53 is the host resolver, over UDP and TCP; the router
  relays bytes and does not parse DNS.
- A unicast IPv4 address outside 10.0.2.0/24, 0.0.0.0/8, 127.0.0.0/8 and
  224.0.0.0/3 is itself: the router connects to it from the host.

Port 0 is refused everywhere.

**UDP.** A guest datagram to an allowed destination opens, or reuses, a
host `UdpSocket` bound to an ephemeral port and connected to the mapped
destination, keyed by the guest's source port and destination. Replies
from that peer return to the guest as datagrams from the original
destination; a host datagram larger than the 1472 bytes a frame carries
is dropped, not truncated. A host error on a binding's socket, sending
or receiving, loses that datagram and leaves the binding to its idle
expiry. A binding idle for 60 seconds closes. The
table holds 64 bindings; a new one when it is full replaces the binding
idle longest, so resolvers that use a fresh port per query do not lock
it.

**TCP.** The router is the guest's TCP peer. A SYN to an allowed
destination takes a connection slot in a connecting state and starts a
host connection on a short-lived connect thread with a 10-second
timeout, so the router never blocks on it; a repeated SYN for the same
connection is ignored while it connects. Success answers SYN-ACK;
failure, or a connect thread that cannot start, answers RST. A repeated
SYN while the SYN-ACK is unacknowledged gets the SYN-ACK again. A guest
reset while connecting keeps the slot until the connect thread has
returned, so the number of connect threads never exceeds the slots; the
thread's stream is then closed with no SYN-ACK or reset, and a new SYN
on that connection meanwhile is reset. The router offers MSS 1460, no
window scaling, no SACK and no timestamps, takes the guest's MSS option
clamped to 64..1460 (536 when absent), and advertises a 65535-byte
window, closed to zero while the host socket refuses the guest's bytes
(below). The router reads nothing from the host and sends no data or
FIN until the guest has acknowledged the SYN-ACK; before then a reset
closes the connection, another segment without an ACK is dropped, and a
wrong ACK is answered with a reset at that acknowledgement, keeping the
slot. The acknowledging segment's own data and FIN are taken as on an
established connection, so losing a bare handshake ACK costs nothing. A
SYN on a synchronized connection, closing or not, gets a challenge ACK
(RFC 5961), so a guest that lost its own reset sends it again.

Guest data is taken in order. A segment whose first unseen byte is the
next expected one, including a retransmission overlapping bytes already
taken, has its new bytes written to the host socket, and only the bytes
the host socket took are acknowledged; the router buffers none. When the
host socket takes less than a segment's new bytes the router advertises
a zero window, so the guest holds back and probes instead of counting
the bytes lost; the window opens again when the host socket takes a
segment whole, or 200 ms after it closed, when the router offers it
with an unsolicited acknowledgement and closes it again if the host is
still full. Every segment that
carries data or a FIN, or does not start at the next expected byte
(before it or after it), is answered with the current acknowledgement.
A guest FIN is taken only once every byte before it has been; it
half-closes the host socket for writing.

Host data is read into the connection's 32 KiB send buffer and sent in
MSS-sized segments within the guest's advertised window. Unacknowledged
data, SYN-ACK and FIN are resent from the oldest unacknowledged sequence
number after a retransmission timeout of 200 ms doubling to 3.2 s;
twelve consecutive timeouts reset the connection. While the guest
advertises a zero window with data waiting, a one-byte probe goes at the
same intervals; probes do not count toward the reset, since only the
guest can hold its window shut, but an unacknowledged FIN with no data
behind it does. A reopened window ends the probe timer and its backoff.
A host end of file becomes a FIN once the buffer
drains and the guest's window has room for it past the data sent; with
nothing held it goes even into a zero window. The connection closes once
both FINs are acknowledged, on either side's reset, or on a host error,
which resets it toward the guest. A connection the guest has not been
heard on for 120 seconds, with nothing in flight, gets one keepalive a
sequence number behind each interval: a live socket acknowledges it,
and a socket the guest has dropped (an orphaned half-close that timed
out) answers with a reset, which frees the slot. A segment for no
connection, other than a reset, is answered with a reset. At most 256
connections exist; a SYN beyond that is reset. The router's own SYN, for
the inbound forward, follows "Inbound forward" below.

**No ICMP.** Echo requests and other ICMP are dropped: unprivileged
ping sockets depend on the host's `net.ipv4.ping_group_range`, and no
consumer needs them.

**Bounds and threads.** Frame storage is the 1514-byte maximum; the
router holds one inbound and one outbound frame. The 256 TCP send
buffers are one 8 MiB `td_alloc::Buffer` reserved under a `Budget` when
the router starts, and the connection and binding tables are fixed
arrays; nothing grows per packet. Host sockets are non-blocking. The
router thread blocks on the wire with a 10 ms timeout only when the
previous pass did no work, otherwise it looks at the wire and every host
socket again at once, and it runs TCP timers and UDP expiry each pass.
A batch of up to 32 queued guest frames is read before the host
sockets; the wire is non-blocking only for those reads, and every send
to it, replies to those frames included, blocks for at most 100 ms
before the frame is dropped. A frame so lost ends that pass's sending:
the remaining connections and bindings send nothing until the next
pass, while host reads, reaping finished connect threads and UDP expiry
go on; a host error found then resets the connection on the next pass
that can send. The next pass starts after the slot that filled the wire
(otherwise one slot further on), and UDP and TCP take turns going
first, so no flow is always the one that fills it. A SYN-ACK or probe
lost this way goes again on the next pass without backing off. Connect
threads only connect and hand the
stream back through their join handle. When the VM stops, the router
and its sockets close with the process.

`td-recipe-eval native-boot-net /absolute/path/to/td-vmm` is the user
network's end-to-end proof: the system image's td-netd takes the DHCP
lease, resolves a public host through 10.0.2.3, reaches it over TCP,
and Git and the jailed Firefox complete public HTTPS fetches. It needs
the host's outbound DNS and TCP, so it is an operator command, not a
step of `td-builder check integration`.

## Public network

`--net public` is the user network with three restrictions, for a guest
that may run code nobody reviewed, such as a [devbox](../td-forge/DEVBOXES.md):

- 10.0.2.2 no longer maps to the host's loopback. A connection or
  datagram to it is refused like any unlisted destination.
- A destination outside 10.0.2.0/24 must be globally reachable. Refuse
  every IANA special-purpose IPv4 block that is not: 0.0.0.0/8,
  10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16,
  172.16.0.0/12, 192.0.0.0/24, 192.0.2.0/24, 192.88.99.0/24,
  192.168.0.0/16, 198.18.0.0/15, 198.51.100.0/24, 203.0.113.0/24 and
  224.0.0.0/3.
- The resolver behind 10.0.2.3 must be globally reachable too. The
  relay does not parse DNS: it carries unparsed UDP datagrams and TCP
  bytes to that one address and port, so a resolver on the host or its
  LAN would give the guest a path to that service and to names only
  the LAN resolves. The resolver is only an explicit `--dns`, which
  must be globally reachable or the arguments are refused; public mode
  never reads `/etc/resolv.conf`, which almost always names a loopback
  or LAN resolver. Without `--dns` the monitor says so on stderr,
  10.0.2.3 is refused and everything else works.

DHCP and ARP work as on the user network. The check runs on the
guest's destination address before any host socket opens, and the
router connects only to that address, so no name or redirect chooses
another.

This keeps the guest away from the host's loopback services and its
local networks addressed from the blocks above. It does not hide what
the host's account reaches at an address outside them: the host's own
public address, a LAN or cloud network numbered from ordinary unicast
space, a VPN that routes global prefixes, a port forward on the host's
gateway reached by hairpin, or a transparent proxy or destination
rewrite applied to the account's outbound traffic. Keep such services
off wildcard listeners or filter them on the host.

## Inbound forward

`--forward-ssh SOCKET`, with `--net user` or `--net public`, lets the
host reach the guest's TCP port 22 without a host network listener.
SOCKET is a private mode-0600 Unix stream socket, named and bound like
the other endpoints (including under `--endpoint-dir`); its directory
and mode are the only access control. The caller removes it after the
VM exits.

Each client becomes a connection the router opens from 10.0.2.2 to
10.0.2.15 port 22, from a source port in 49152–65535 that no connection
on that address pair holds, taken in rotation. The router sends a SYN
with its MSS and resends it on the retransmission timers. A SYN lost to
a full wire counts as sent, so a guest that never drains its queue
still ends the attempt: after twelve timeouts (about 30 seconds while
other senders leave the wire free; longer, still bounded, when they
contend for it) the slot is dropped without a reset, which needs no
send, and the client is closed. A client that hangs up sooner keeps its
slot until then, since nothing is read from it before the guest
answers. Until the SYN is
acknowledged (SYN-SENT, RFC 9293) only a segment acknowledging it
counts: a SYN-ACK synchronizes the connection and is acknowledged, a
reset refuses the forward and closes the client, an acknowledgement of
anything else is answered with a reset at it, and every other segment
is dropped. From then on the connection is like an outbound one: the
same send ring, windows, half-close, keepalive and resets, with the
client in place of the host socket.

At most 16 forwarded connections exist at once, within the 256 slots,
and one router pass accepts at most 16 clients. A client beyond that
share, or with no free slot or source port, is closed at once. The
share is a cap, not a reservation: a guest that fills the table with
its own connections, or never sends its FIN after a client leaves,
keeps forwards out, which is no more than refusing SSH would do. The
guest still cannot open a connection to 10.0.2.2 itself on the public
network; it answers only the connections the router opened.

## Integration tier design

The runner interface is a machine description owned by td. Each integration
oracle retains ownership of its fixtures, timeouts, power-cut points and
verdict. These are the requirements for selecting the runner for each
existing step. Each step checks its own guest or management evidence.

| Integration workloads | Machine and evidence required |
| --- | --- |
| VM lifecycle, workspace and enrollment | Independent instance disks, exclusive ownership across supervisor loss, live run state and isolated force-stop for two simultaneous machines. |
| Headless server and admin update | Persistent block storage, guest-initiated reboot, cloud seed media and metadata, paired private networking, a feed guest and loopback SSH, and real guest health/rollback evidence. |
| System and deployment rollback | Selector and kexec handoffs, writable Btrfs media, physical input, captured display and serial channels, and evidence from the unmodified services and desktop. |
| Audio routing and hotplug | Two virtio-sound cards with separate PCM captures. A PCIe slot inserts and removes the second card while the stock audio service runs. |
| Live media and installation | Firmware boot from the produced media, writable EFI variables, the disk controllers and boot order of each scenario, then boot from the installed disk; for the storage choice under encryption, td's TPM fresh for each leg and machines without the display or the keyboard; for selector release, one TPM state kept across the installed machine's boots, power cuts on console lines, recovery typed on the serial line or the VT, and the recovery key carried out over COM2 (`--side-serial`). |
| Remote desktop | A locked enrolled desktop accepts the stock viewer over SSH from a second KVM guest. The host reads physical scanout and sends attention keys independently of the viewer. |

The integration runner boots the machines for each run and records the
observed verdict. The
`vm-workspace` step runs the workspace and enrollment cases using
td-vm's own disk operations. The independent `vm-lifecycle` step runs
two real KVM guests on
private raw disks, kills one supervisor, proves lock retention and
duplicate-launch and deletion refusal, then force-stops each guest
through its own endpoint. It also boots a managed desktop without a
host window and verifies that repeated opens and a viewer launch failure
leave the original monitor running.

The `native-deploy-rollback` step boots a private desktop Btrfs volume
three times. A read-only second disk, emptied as soon as the guest runs so
that each read of it fails, must be reported by the selector and keep no
boot from its deployment. The B key requests rollback from the
secure-attention menu.
The logged-in user requests a hostname change through the serial shell.
The oracle sends Set 2 keys and reads the compositor's scanout to check
which operation the person sees and approves. The second boot checks the
rollback selection and retained hostname. The third checks the approved
hostname and the empty hostname request slot.

The local `native-admin-update` oracle uses the same desktop devices.
The guest contacts its fixture release server and restricted SSH service
on loopback. Six boots cover request approval, rejection of expired
metadata, interrupted transfer and resume, root rotation and refusal of
root rollback, reboot, boot failure and recovery to the previous system.
After the second update only its deployment and the previous one are left,
and the job's log names the first as removed.

The operator command
[`native-admin-update TD-VMM --public …`](../td-update/ADMIN.md#installed-machine-oracle)
uses the user network on the first boot of a disposable disk. The guest
downloads a signed release over HTTPS and retries from its cache. The
installed release and rollback boots use isolated networking. The
restricted SSH session stays on guest loopback.

The operator command
[`native-update TD-VMM …`](../td-update/DESIGN.md#native-release-regression)
boots a private raw copy of an installation with four vCPUs and 12 GiB
of RAM. The guest builds its own successor with user networking. The
host reads the attention menu and installation prompt from the display
and presses keys through the keyboard socket. Normal restarts use the
serial session's orderly shutdown. The release profile leaves the
control socket disabled.

The independent `native-boot-server` integration step builds the runner
and the server image, provisions the selector with a fresh volume UUID
and boots the same private writable disk twice with 2 GiB of RAM. Each
boot must report the expected deployment manifest hash, the kexec
handoff, a read-only EROFS root and writable Btrfs state. The first
boot creates and syncs a marker under `/var`. After a power cut the
second must report the retained identity and read that marker. On a fresh
transactional volume the running server installs a candidate acquired from
a signed local release fixture. The oracle keeps the power-cut disk for failed boots and
copies it for the healthy trial. A private guest mounts and unmounts the
copy to replay the Btrfs log without running a selector. With the copy
attached read-only, the stock selector must report unavailable bookkeeping,
then select the exact previous deployment. The complete disk digest must
match before and after this boot. On the same copy a writable healthy
candidate must consume one attempt, report steady health and boot again as
current with the same host key and no attempt consumption or exhaustion.
Booted once more with failing health, it must stay up with that key and
report `TD-SERVER-HEALTH-KEPT`.
On the original disk each failed boot
must report the exact remaining attempt count, healthwatch’s reboot decision
and completed shutdown, then reset the machine. After exhaustion the selector
must boot the expected previous deployment, which must reach steady health
with the original host key. Each direct boot is followed by an offline Btrfs check. A separate
first boot attaches a read-only NoCloud seed to a private copy of the fresh
disk. It checks the applied hostname, skipped RSA key, exact installed
Ed25519 key file digest, steady health and unchanged seed bytes. A separate
diskless client boots on the paired segment, logs in with the seed key,
compares its accepted host key with the server console fingerprint, and must
receive a public-key refusal with an unrelated key.
With `--cloud azure|ec2|gce`, a paired server advertises the client address
as its DHCP router. The VM writes a checksum-valid SMBIOS 3 entry point
and structure table in the reserved legacy firmware region. Linux reads
the Type 1 system manufacturer, for GCE its product name and, for Azure,
the Type 3 chassis asset tag through its normal DMI scan. The diskless peer owns the metadata
addresses on its own loopback and answers HTTP across the link. The
providers boot the same provisioned disk, reach steady health and admit
the baked and current metadata keys over SSH. The native oracle also cold-boots the raw disk composed by
`server-image` from the pinned guest firmware. It requires the expected
deployment and kexec handoff, fresh identity, steady health and SSH login
with the baked account and key from its peer. A separate cold boot of the
published server ISO on the optical drive checks the live selector's
deployment ID and the UUID of the volume on `/dev/ram0`, the ISO account's
SSH login and unchanged ISO bytes. On both published images the peer checks
the account's service observation rights, adds a previously refused key,
requests a PTY and compares a 2 MiB file after a rekeyed upload and
download. On a fresh copy of the published disk the server also consumes
a read-only NoCloud seed on /dev/vdb. An isolated peer runs the stock
OpenSSH client from the test recipe, verifies the console fingerprint,
authenticates with the distinct seeded and baked keys and repeats the
session checks. The second NEWKEYS exchange proves a rekey occurred.

## Machine control

With `--control SOCKET`, the initialized machine binds a mode-0600 Unix
datagram socket in a private directory. The four bytes `stop` request a
power cut, including while the vCPU is halted. The four bytes `wake`
resume a guest suspended to RAM (see "UEFI boot", direct boots with
`--acpi`); a wake that arrives while the guest still runs is kept for
its next suspend, so a caller that sees the guest announce its suspend
and then wakes it cannot lose the race with the guest's last port write.
The six bytes `button` press the guest's ACPI power button, which a
direct boot with `--acpi` has (see "UEFI boot"); without one they do
nothing. A worker thread latches each press into PM1 and drives the
SCI under the platform lock the vCPUs' PM1 accesses hold. Presses it
has not latched yet are one press. Nothing is replied: the caller
watches the guest for the effect, and cuts power with `stop` if none
comes.
The manager holds the instance lock when replacing a stale endpoint,
resuming a guest or requesting a stop. The guest has no access to this
host endpoint.

The exact datagrams `status` and `resume` require a Linux abstract
return address consisting of `td-vmm-` followed by 16 random bytes.
The monitor never follows a sender's pathname. It bounds each reply
send to 10 ms and continues if the caller has gone away. The reply
is `nospace` while waiting for a disk retry and `resuming` while
retrying. A `resume` permits one retry and acknowledges it with
`resuming`. Repeated failures need fresh requests. Disk recovery
takes precedence over S3. The four-byte `wake` affects only S3.

Otherwise the reply says `suspended` while parked at S3,
`resuming` after a wake until the vCPU's waking vector and registers
are restored, and `running` otherwise. This does not measure guest
progress or detect a guest's own idle states. In this case `resume` releases
only a currently suspended guest and replies with the resulting
state. It never queues a wake. Requests with missing or extra bytes
are ignored.

## Host boundary

Only `src/kvm.rs` can enter the kernel through raw calls, adopt a newly
created descriptor, or borrow a mapping, as bytes or as one virtqueue
index. It opens the fixed
`/dev/kvm` path without following its final link, verifies character
device 10:232 and API 12, and passes only value-pinned requests. Each vCPU has one thread that alone enters it. A mutex serializes
port and MMIO exits across vCPUs. Guest execution proceeds on other
cores while an exit is handled. On a multicore machine the first
vCPU to finish terminates the monitor process, including peers that
may remain halted inside KVM. Reset and soft-off flush the console.
A disk operation still in flight at reset may be incomplete. The audio clock, the storage workers, the power button worker and the link, PCIe slot, keyboard, pointer, VM port and serial receivers can set their respective VM IRQ levels. The registered RAM mapping outlives
the VM and all vCPU descriptors. Userspace borrows RAM as bytes before registration only, and the
vCPU run page between synchronous runs. All exit-data ranges are checked
against the mapping. The optional disk is an explicitly named regular file.
The optional TPM state is too, beside which the monitor derives only
`STATE.new`, opens the containing directory to sync it, and reads
`/dev/random` for a new TPM's seeds. The optional side file is an empty
regular file the caller named, opened for appending and locked without
following a link. With `--net user` the monitor reads
`/etc/resolv.conf` once unless `--dns` is given. With either router
mode the router thread and its connect threads open host TCP and UDP
sockets through `std`, adding no raw call. Virtio, NVMe, AHCI and USB
storage use positioned reads and writes on the memory file. A virtqueue's
available and used index are instead loaded and stored whole through the
mapping, as the guest reads and stores them at the same time and
positioned I/O can copy half of each of two values. NVMe and xHCI ring
entries change hands by one bit, so positioned I/O on its byte suffices. The
playback timer serves
the sound transmit queue, the pointer receiver serves the event queue
and the VM port relay serves its data queues concurrently with guest
execution. Storage workers also transfer disk and optical data concurrently.
Other queues run on vCPU exits. The
display worker reads only the direct-boot framebuffer aperture or the
dedicated firmware video buffer through a cloned descriptor. A client supplies no address or length. No
Rust slice aliases memory registered with KVM. The syscall inventory is recorded in
`UNSAFE.md`.
