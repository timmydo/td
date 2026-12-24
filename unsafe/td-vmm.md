# td-vmm host KVM machine

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The host tool's four function-scoped allowances in `td-vmm/src/kvm.rs`
cover one x86-64 syscall instruction, one adoption of the fresh RAM
file, VM or vCPU descriptor, one bounded mutable slice over a live
read/write mapping and one shared reference to an aligned 16-bit atomic
inside the RAM mapping. That last one, `Ram::index`, reaches a virtqueue's
available and used index, which each side reads while the other stores
it: the kernel may copy positioned I/O a byte at a time, so a read could
return half of each of two values. It checks the guest range as every
other access does, refuses an odd address and borrows the RAM owner,
which the mutable slice needs unborrowed. Only the virtqueue code calls
it, once for each index, and nothing resizes the file after the RAM
owner is made, so the reference stays backed. The raw calls are memfd_create, mmap, munmap, ioctl
and getsockopt. The paired NIC reads only SOL_SOCKET/SO_TYPE on its
cloned stdin descriptor and requires SOCK_DGRAM and two unnamed AF_UNIX
endpoints. memfd_create takes one fixed name and MFD_CLOEXEC. mmap maps
the private memory file or vCPU descriptor shared read/write at offset
zero. Only the memory file has positioned I/O, which checks every guest
range. The optional Linux framebuffer reader uses positioned reads from
its fixed visible rows while the vCPU runs. Firmware scanout instead
reads bounded visible rows from a separate 4 MiB memfd. The screen
socket supplies no address or length. The ioctl requests are
GET_API_VERSION, GET_VCPU_MMAP_SIZE, GET_SUPPORTED_CPUID, CREATE_VM,
SET_TSS_ADDR, SET_IDENTITY_MAP_ADDR, SET_USER_MEMORY_REGION,
CREATE_IRQCHIP, CREATE_PIT2, CREATE_VCPU, SET_CPUID2, GET_SREGS,
SET_SREGS, SET_REGS, RUN and IRQ_LINE in the KVM namespace. Low RAM
occupies slot zero. RAM above 3 GiB occupies slot two at 4 GiB in the
same sparse mapping. The intervening PCI aperture is unregistered and
all virtio rings and descriptors exclude it. Firmware boot adds an owned
memfd in slot one with KVM_MEM_READONLY, ending at 4 GiB. Its mapping
outlives the VM. The adjacent variables area is outside the slot.
Bounded MMIO accesses reach a private byte array owned by the monitor.
For firmware video, slot three maps only its dedicated memfd at a 4 MiB
aligned PCI BAR between the end of low RAM and the IOAPIC. Disabling or
relocating the BAR removes the old slot before a new one is registered.
The video mapping also outlives the VM. The VMX identity map is at
0xff7fc000 and the three TSS pages start at 0xff7fd000, below either
supported ROM. The monitor drives COM1 IRQ 4, the optional COM2 side
port's IRQ 3 on serialized vCPU exits, and the shared virtio
interrupt on IRQ 11. Under the bus lock, the playback clock reads
bounded descriptor and sample ranges through the RAM file, publishes the
used entry, then tests interrupt suppression and updates IRQ 11. The
clock, the pointer receiver, the VM port relay and the virtio storage
worker borrow the RAM owner, and through it reach the registered mapping
only for a ring's two indices. The mapping and the vCPU descriptors have
separate owners. The creating thread keeps the RAM
mapping and creates all vCPUs after CREATE_IRQCHIP. CREATE_VCPU
takes dense IDs from zero up to the requested count minus one, with
at most 64 entries. Each vCPU descriptor moves to its sole run
thread. That thread maps its own run page and borrows it only between
synchronous entries. The VM and RAM outlive every run. Multicore
shutdown ends the process with the mappings live, since a peer may
remain halted in KVM. Each CPU holds the shared platform lock across
a terminal exit and process termination. CPU startup and entry failures
take the same lock before terminating. The optional pointer receiver
writes complete virtio-input events into bounds-checked guest buffers
through the RAM file under the bus lock. It borrows the VM descriptor
for IRQ 11 and never receives the vCPU. The optional VM port relay
also borrows only the VM descriptor and the RAM owner. It exchanges bytes with
its nonblocking host socket outside the bus lock. Under the lock it
transfers bounded data through the RAM file and drives IRQ 11 while
the driver is ready and bus mastering enabled. The storage worker serves a
notified virtio block or optical request queue. Under the bus lock it copies the queue's
ring and cursor and duplicates the disk's descriptor, then reads
descriptors, transfers sectors and writes used entries through the RAM
file's positioned I/O with the lock released, and under the lock again
stores the cursor and drives IRQ 11 through the borrowed VM descriptor.
It never receives the vCPU, reaches the registered mapping only for the
ring's two indices, and takes a queue
only while the driver is ready and bus mastering is on. A vCPU
waits, releasing the bus lock, before a reset or queue move of a disk the
worker is serving and before a write to that disk's PCI command
register. A separate worker borrows the VM and RAM files, never the
mapping, for NVMe, AHCI and xHCI. Only the MMIO address and up to eight
bytes are copied from the exit. The worker takes the entire controller
under the lock, accesses guest memory through positioned file I/O with
the lock released and returns the controller and updates IRQ 11 under
the lock. Access to that BAR or PCI configuration waits for its return.
The optional PCIe slot receiver
updates slot presence and drives IRQ 10 under the bus lock. It has no
access to guest memory or the vCPU. The optional i8042 keyboard uses IRQ 1.
Its receive thread can change that line under the same controller lock
as the vCPU port handler. It receives neither a vCPU descriptor nor
access to guest memory. The optional COM1 receiver has the same limits
and drives IRQ 4 under the UART lock shared with the vCPU port handler.
The optional power button worker, which a direct ACPI boot with a
control socket starts, latches each press into PM1 and drives SCI
IRQ 9 under the platform lock, which the vCPU PM1 port handler holds
when it drives the same line as the guest enables the button or clears
its status. The worker borrows only the VM descriptor and receives
neither a vCPU descriptor nor access to guest memory.
An S3 resume of a direct boot stays on the vCPU thread and adds no
request: between synchronous runs it sets the run page's immediate_exit
byte for one RUN that completes the guest's pending port write, clears
it, reads the 32-bit waking vector through the RAM file's positioned
I/O, and sets real-mode registers through the same GET_SREGS, SET_SREGS
and SET_REGS call sites boot uses. The mapping and descriptor lifetimes
and the guest interface are specified in `td-vmm/DESIGN.md`.
