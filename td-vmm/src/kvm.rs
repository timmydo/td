//! Linux x86-64 KVM ABI. Each vCPU thread owns its run mapping.
use crate::{boot, invalid};
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    ptr::with_exposed_provenance_mut,
    sync::atomic::AtomicU16,
};

const KVM_GET_SUPPORTED_CPUID: usize = 0xc008ae05;
const KVM_SET_CPUID2: usize = 0x4008ae90;
const KVM_GET_SREGS: usize = 0x8138ae83;
const KVM_SET_SREGS: usize = 0x4138ae84;
const KVM_SET_REGS: usize = 0x4090ae82;
const KVM_GET_API_VERSION: usize = 0xae00;
const KVM_GET_VCPU_MMAP_SIZE: usize = 0xae04;
const KVM_CREATE_VM: usize = 0xae01;
const KVM_SET_TSS_ADDR: usize = 0xae47;
const KVM_SET_IDENTITY_MAP_ADDR: usize = 0x4008ae48;
const KVM_SET_USER_MEMORY_REGION: usize = 0x4020ae46;
const KVM_CREATE_IRQCHIP: usize = 0xae60;
const KVM_CREATE_PIT2: usize = 0x4040ae77;
const KVM_CREATE_VCPU: usize = 0xae41;
const KVM_RUN: usize = 0xae80;
const KVM_IRQ_LINE: usize = 0x4008ae61;

#[allow(unsafe_code)]
fn syscall(n: usize, args: [usize; 6]) -> io::Result<usize> {
    let [a, b, c, d, e, f] = args;
    let out: isize;
    // SAFETY: private wrappers below bind each number to the Linux x86-64 ABI
    // and retain each referenced object across the synchronous call.
    unsafe {
        std::arch::asm!(
            "syscall",
            inlateout("rax") n => out,
            in("rdi") a, in("rsi") b, in("rdx") c,
            in("r10") d, in("r8") e, in("r9") f,
            lateout("rcx") _, lateout("r11") _, options(nostack)
        );
    }
    if (-4095..0).contains(&out) {
        Err(io::Error::from_raw_os_error(-out as i32))
    } else {
        Ok(out as usize)
    }
}

/// Linux x86-64 getsockopt(SOL_SOCKET, SO_TYPE) on the cloned link descriptor.
pub(super) fn require_datagram(socket: &std::os::unix::net::UnixDatagram) -> io::Result<()> {
    let mut kind = 0i32;
    let mut len = size_of::<i32>() as u32;
    syscall(
        55,
        [
            socket.as_raw_fd() as usize,
            1,
            3,
            (&raw mut kind) as usize,
            (&raw mut len) as usize,
            0,
        ],
    )?;
    if len != size_of::<i32>() as u32 || kind != 2 {
        return Err(invalid("expected a Unix datagram socketpair on stdin"));
    }
    Ok(())
}

fn ioctl(file: &File, request: usize, value: usize) -> io::Result<usize> {
    syscall(16, [file.as_raw_fd() as usize, request, value, 0, 0, 0])
}

#[allow(unsafe_code)]
fn fresh(fd: usize) -> io::Result<File> {
    let fd = i32::try_from(fd).map_err(|_| invalid("invalid KVM descriptor"))?;
    // SAFETY: called only with a new owned descriptor from a KVM create ioctl or memfd_create.
    Ok(unsafe { File::from_raw_fd(fd) })
}

struct Mapping {
    /// Where the kernel put it, an integer from mmap that only `bytes` and
    /// `Ram::index` turn into a pointer.
    address: usize,
    len: usize,
}
impl Mapping {
    fn map(len: usize, file: &File) -> io::Result<Self> {
        let address = syscall(9, [0, len, 3, 1, file.as_raw_fd() as usize, 0])?;
        if address == 0 {
            return Err(invalid("null mapping"));
        }
        Ok(Self { address, len })
    }

    #[allow(unsafe_code)]
    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: the unique owner has a live read/write mapping. Guest RAM
        // is borrowed only before registration. kvm_run is borrowed only
        // between synchronous KVM_RUN calls on its sole thread.
        unsafe {
            std::slice::from_raw_parts_mut(with_exposed_provenance_mut(self.address), self.len)
        }
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        let _ = syscall(11, [self.address, self.len, 0, 0, 0, 0]);
    }
}
/// Guest memory: its mapping and its file, which keeps the length it is
/// made with, since `index` lends references into the mapping.
pub(super) struct Ram(Mapping, File);
impl Ram {
    pub(super) fn new(len: usize) -> io::Result<Self> {
        let name = c"td-vmm-ram";
        let file = fresh(syscall(319, [name.as_ptr() as usize, 1, 0, 0, 0, 0])?)?;
        file.set_len(len as u64)?;
        Ok(Self(Mapping::map(len, &file)?, file))
    }
    pub(super) fn bytes(&mut self) -> &mut [u8] {
        self.0.bytes()
    }

    /// A virtqueue index, which the guest and td-vmm read while the other
    /// stores it. Positioned I/O can copy its two bytes one at a time and
    /// return, or show the guest, half of each of two values.
    #[allow(unsafe_code)]
    pub(super) fn index(&self, addr: u64) -> io::Result<&AtomicU16> {
        crate::virtio::checked(self.0.len as u64, addr, size_of::<AtomicU16>())?;
        let at = self.0.address + addr as usize;
        if !at.is_multiple_of(align_of::<AtomicU16>()) {
            return Err(invalid("unaligned virtqueue index"));
        }
        // SAFETY: aligned and inside a mapping that lives as long as self.
        // `bytes` needs it unborrowed, so no slice overlaps this reference,
        // and td-vmm reaches these bytes otherwise only through system calls.
        Ok(unsafe { AtomicU16::from_ptr(with_exposed_provenance_mut(at)) })
    }
}
/// The memory file, for positioned I/O.
impl std::ops::Deref for Ram {
    type Target = File;
    fn deref(&self) -> &File {
        &self.1
    }
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Segment {
    base: u64,
    limit: u32,
    selector: u16,
    kind: u8,
    present: u8,
    dpl: u8,
    db: u8,
    s: u8,
    l: u8,
    g: u8,
    avl: u8,
    unusable: u8,
    padding: u8,
}
impl Segment {
    fn flat(selector: u16, kind: u8) -> Self {
        Self {
            limit: u32::MAX,
            selector,
            kind,
            present: 1,
            db: 1,
            s: 1,
            g: 1,
            ..Self::default()
        }
    }
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Table {
    base: u64,
    limit: u16,
    padding: [u16; 3],
}
#[repr(C)]
#[derive(Default)]
struct Sregs {
    cs: Segment,
    ds: Segment,
    es: Segment,
    fs: Segment,
    gs: Segment,
    ss: Segment,
    tr: Segment,
    ldt: Segment,
    gdt: Table,
    idt: Table,
    cr0: u64,
    cr2: u64,
    cr3: u64,
    cr4: u64,
    cr8: u64,
    efer: u64,
    apic_base: u64,
    interrupt_bitmap: [u64; 4],
}
const _: () = assert!(size_of::<Sregs>() == 312);

/// Fixed structure size encoded by Linux _IOW/_IOR on x86-64.
const fn abi_size(request: usize) -> usize {
    (request >> 16) & 0x3fff
}

fn input<const REQUEST: usize, T>(value: &T) -> usize {
    const {
        assert!(size_of::<T>() == abi_size(REQUEST));
    }
    std::ptr::from_ref(value) as usize
}

fn set_irq(vm: &File, irq: [u32; 2]) -> io::Result<()> {
    ioctl(vm, KVM_IRQ_LINE, input::<KVM_IRQ_LINE, _>(&irq))?;
    Ok(())
}

/// Lowers and raises a line still asserted, the fresh edge an
/// edge-triggered 8259 needs to interrupt for a function still pending
/// after the guest acknowledged another (`virtio::reedge`).
fn reassert(vm: &File, [line, _]: [u32; 2]) -> io::Result<()> {
    set_irq(vm, [line, 0])?;
    set_irq(vm, [line, 1])
}

// One socket, one thread per core, densely numbered APIC IDs.
fn topology(entry: &mut [u32; 10], id: u8, count: u8) {
    let [leaf, index, _, eax, ebx, ecx, edx, _, _, _] = entry;
    let width = u32::from(count).next_power_of_two().trailing_zeros();
    let id = u32::from(id);
    let count = u32::from(count);
    match *leaf {
        1 => {
            *ebx = (*ebx & 0xffff) | (count << 16) | (id << 24);
            *edx |= 1 << 28;
        }
        0x8000_001d if *eax & 31 != 0 => *eax &= 0x3fff,
        4 if *eax & 31 != 0 => {
            *eax = (*eax & 0x3fff) | ((count - 1) << 26);
        }
        0xb | 0x1f => {
            (*eax, *ebx, *ecx) = match *index {
                0 => (0, 1, 1 << 8),
                1 => (width, count, (2 << 8) | 1),
                n => (0, 0, n & 255),
            };
            *edx = id;
        }
        0x8000_0008 => *ecx = (*ecx & !0xf0ff) | (width << 12) | (count - 1),
        0x8000_001e => {
            *eax = id;
            *ebx = id;
            *ecx = 0;
        }
        _ => {}
    }
}

/// CPUID.1:ECX[31], which older KVMs leave to the caller. Without it a guest
/// never looks for KVM's own leaves.
fn hypervisor(entry: &mut [u32; 10]) {
    let [leaf, _, _, _, _, ecx, _, _, _, _] = entry;
    if *leaf == 1 {
        *ecx |= 1 << 31;
    }
}

/// Turn KVM's supported leaves into those of vCPU `id` of `count`.
fn guest_cpuid(entries: &mut [[u32; 10]], id: u8, count: u8) {
    for entry in entries {
        hypervisor(entry);
        if count > 1 {
            topology(entry, id, count);
            continue;
        }
        // KVM's leaves can carry the host processor's initial APIC ID. OVMF
        // compares it with the sole LAPIC's across its PEI/DXE handoff, and
        // the MADT names that LAPIC 0.
        let [leaf, _, _, _, ebx, _, edx, _, _, _] = entry;
        match *leaf {
            1 => *ebx = (*ebx & 0xffff) | (1 << 16),
            0xb | 0x1f => *edx = 0,
            _ => {}
        }
    }
}

fn set_cpu(kvm: &File, cpu: &File, boot: &Boot, id: u8, count: u8) -> io::Result<()> {
    #[repr(C)]
    struct CpuId {
        count: u32,
        padding: u32,
        entries: [[u32; 10]; 256],
    }
    const _: () = assert!(std::mem::offset_of!(CpuId, entries) == 8);
    const _: () = assert!(size_of::<[u32; 10]>() == 40);
    const _: () = assert!(size_of::<CpuId>() == 8 + 256 * 40);
    let mut supported = CpuId {
        count: 0,
        padding: 0,
        entries: [[0; 10]; 256],
    };
    let capacity = u32::try_from(supported.entries.len()).map_err(|_| invalid("CPUID capacity"))?;
    supported.count = capacity;
    ioctl(kvm, KVM_GET_SUPPORTED_CPUID, (&raw mut supported) as usize)?;
    if supported.count > capacity {
        return Err(invalid("unsupported CPUID count"));
    }
    let entries = supported.entries.get_mut(..supported.count as usize);
    guest_cpuid(
        entries.ok_or_else(|| invalid("unsupported CPUID count"))?,
        id,
        count,
    );
    ioctl(cpu, KVM_SET_CPUID2, (&raw const supported) as usize)?;
    if id != 0 {
        // KVM starts application processors waiting for INIT/SIPI.
        return Ok(());
    }
    let Boot::Linux(entry) = boot else {
        // A newly created bootstrap vCPU is already at the x86 reset vector.
        return Ok(());
    };
    edit_sregs(cpu, |s| {
        s.cs = Segment::flat(16, 11);
        s.ds = Segment::flat(24, 3);
        s.es = s.ds;
        s.ss = s.ds;
        s.fs = s.ds;
        s.gs = s.ds;
        s.gdt = Table {
            base: boot::GDT as u64,
            limit: 31,
            ..Table::default()
        };
        s.cr0 |= 1;
    })?;
    set_regs(
        cpu,
        [
            0,
            0,
            0,
            0,
            boot::PARAMS as u64,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            *entry as u64,
            2,
        ],
    )
}

/// Reads the vCPU's special registers, applies `edit` and writes them
/// back.
fn edit_sregs(cpu: &File, edit: impl FnOnce(&mut Sregs)) -> io::Result<()> {
    let mut s = Sregs::default();
    ioctl(cpu, KVM_GET_SREGS, (&raw mut s) as usize)?;
    edit(&mut s);
    ioctl(cpu, KVM_SET_SREGS, input::<KVM_SET_SREGS, _>(&s))?;
    Ok(())
}

/// Sets RAX through R15, RIP and RFLAGS, in the kernel's order.
fn set_regs(cpu: &File, regs: [u64; 18]) -> io::Result<()> {
    ioctl(cpu, KVM_SET_REGS, input::<KVM_SET_REGS, _>(&regs))?;
    Ok(())
}

/// One synchronous entry into the guest.
fn enter(cpu: &File) -> io::Result<usize> {
    ioctl(cpu, KVM_RUN, 0)
}

pub(super) enum Boot {
    Linux(usize),
    Ovmf(crate::firmware::Image),
}

// Slot 3 exposes only a separately owned video buffer. A BAR move first
// removes the previous mapping; the owning buffer outlives the VM.
struct FirmwareDisplay {
    vram: Ram,
    card: crate::vbe::Card,
    mapped: Option<u32>,
}
impl FirmwareDisplay {
    fn update_mapping(&mut self, vm: &File) -> io::Result<()> {
        let next = self.card.address();
        if next != self.mapped {
            if let Some(old) = self.mapped {
                let region = [3u64, u64::from(old), 0, 0];
                ioctl(
                    vm,
                    KVM_SET_USER_MEMORY_REGION,
                    input::<KVM_SET_USER_MEMORY_REGION, _>(&region),
                )?;
            }
            if let Some(new) = next {
                let region = [
                    3u64,
                    u64::from(new),
                    crate::screen::RESERVATION as u64,
                    self.vram.0.address as u64,
                ];
                ioctl(
                    vm,
                    KVM_SET_USER_MEMORY_REGION,
                    input::<KVM_SET_USER_MEMORY_REGION, _>(&region),
                )?;
            }
            self.mapped = next;
        }
        Ok(())
    }
}

/// The PC's legacy port devices outside the PCI bus: COM1 and COM2, and
/// the CMOS real-time clock.
pub(super) struct Legacy {
    pub(super) serial: crate::serial::Port,
    pub(super) clock: crate::rtc::Clock,
}

pub(super) fn execute(
    ram: Ram,
    mut boot: Boot,
    mut bus: crate::virtio::Bus,
    endpoints: crate::endpoint::Endpoints<'_>,
    mut tpm: Option<crate::tpm::Device>,
    acpi: Option<u8>,
    legacy: Legacy,
) -> io::Result<()> {
    let count = acpi.unwrap_or(1);
    if !(1..=crate::MAX_CPUS).contains(&count) {
        return Err(invalid("invalid CPU count"));
    }
    let kvm = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(0x20000)
        .open("/dev/kvm")?;
    let metadata = kvm.metadata()?;
    if !metadata.file_type().is_char_device() || metadata.rdev() != 0xae8 {
        return Err(invalid("expected /dev/kvm character device 10:232"));
    }
    if ioctl(&kvm, KVM_GET_API_VERSION, 0)? != 12 {
        return Err(invalid("unsupported KVM API version"));
    }
    let len = ioctl(&kvm, KVM_GET_VCPU_MMAP_SIZE, 0)?;
    if !(4096..=1 << 20).contains(&len) {
        return Err(invalid("unexpected KVM run mapping size"));
    }
    let mut display = if matches!(boot, Boot::Ovmf(_)) && endpoints.screen.is_some() {
        let refused = |_| io::Error::from(io::ErrorKind::OutOfMemory);
        let budget = td_alloc::Budget::with_reservation_limit(1024, usize::MAX).map_err(refused)?;
        let mode = crate::screen::Mode::new(&budget, std::sync::atomic::AtomicU32::new(0))
            .map_err(refused)?;
        let vram = Ram::new(crate::screen::RESERVATION)?;
        Some(FirmwareDisplay {
            vram,
            card: crate::vbe::Card::new(mode, ram.0.len.min(crate::boot::LOW_LIMIT)),
            mapped: None,
        })
    } else {
        None
    };
    let vm = fresh(ioctl(&kvm, KVM_CREATE_VM, 0)?)?;
    ioctl(&vm, KVM_SET_TSS_ADDR, 0xff7fd000)?;
    let identity = 0xff7fc000u64;
    ioctl(
        &vm,
        KVM_SET_IDENTITY_MAP_ADDR,
        input::<KVM_SET_IDENTITY_MAP_ADDR, _>(&identity),
    )?;
    let low_end = ram.0.len.min(crate::boot::LOW_LIMIT);
    for (slot, start, length) in [
        (0, 0, low_end),
        (
            2,
            crate::boot::HIGH_BASE,
            ram.0.len.saturating_sub(crate::boot::HIGH_BASE),
        ),
    ] {
        if length != 0 {
            let region = [
                slot,
                start as u64,
                length as u64,
                ram.0.address.wrapping_add(start) as u64,
            ];
            ioctl(
                &vm,
                KVM_SET_USER_MEMORY_REGION,
                input::<KVM_SET_USER_MEMORY_REGION, _>(&region),
            )?;
        }
    }
    if let Boot::Ovmf(crate::firmware::Image { rom, .. }) = &boot {
        // Second slot, KVM_MEM_READONLY, ending immediately below 4 GiB.
        let region = [
            (2u64 << 32) | 1,
            (1u64 << 32) - rom.0.len as u64,
            rom.0.len as u64,
            rom.0.address as u64,
        ];
        ioctl(
            &vm,
            KVM_SET_USER_MEMORY_REGION,
            input::<KVM_SET_USER_MEMORY_REGION, _>(&region),
        )?;
    }
    ioctl(&vm, KVM_CREATE_IRQCHIP, 0)?;
    let pit = [0u32; 16];
    ioctl(&vm, KVM_CREATE_PIT2, input::<KVM_CREATE_PIT2, _>(&pit))?;

    let mut cpus: [Option<File>; crate::MAX_CPUS as usize] = std::array::from_fn(|_| None);
    for id in 0..count {
        let slot = cpus
            .get_mut(usize::from(id))
            .ok_or_else(|| invalid("too many CPUs"))?;
        let cpu = fresh(ioctl(&vm, KVM_CREATE_VCPU, usize::from(id))?)?;
        set_cpu(&kvm, &cpu, &boot, id, count)?;
        *slot = Some(cpu);
    }
    let mut cpus = cpus.into_iter().flatten();
    let cpu = cpus
        .next()
        .ok_or_else(|| invalid("missing bootstrap CPU"))?;

    if let Some(path) = &endpoints.control {
        crate::listen_control(path, &crate::firmware::POWER)?;
    }
    if let Some(path) = &endpoints.screen {
        if let Some(video) = &display {
            let mode = video
                .card
                .mode
                .try_clone()
                .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
            crate::screen::listen(path, video.vram.1.try_clone()?, 0, Some(mode))?;
        } else {
            crate::screen::listen(
                path,
                ram.1.try_clone()?,
                crate::screen::base(low_end)?,
                None,
            )?;
        }
    }
    let key_socket = endpoints
        .keyboard
        .as_ref()
        .map(crate::input_endpoint)
        .transpose()?;
    let serial_socket = endpoints
        .serial_input
        .as_ref()
        .map(crate::input_endpoint)
        .transpose()?;
    let receiver = bus.receiver()?;
    let router = bus.router();
    // The same private 0600 nonblocking listener as the VM port.
    let forward = endpoints
        .forward_ssh
        .as_ref()
        .map(crate::vm_port::listen)
        .transpose()?;
    let vm_listener = endpoints
        .vm_port
        .as_ref()
        .map(crate::vm_port::listen)
        .transpose()?;
    let pointer_socket = endpoints
        .pointer
        .as_ref()
        .map(crate::input_endpoint)
        .transpose()?;
    let slot_socket = endpoints
        .hotplug
        .as_ref()
        .map(crate::input_endpoint)
        .transpose()?;
    let usb_socket = endpoints
        .usb_port
        .as_ref()
        .map(crate::input_endpoint)
        .transpose()?;
    let has_sound = bus.sound.iter().any(Option::is_some);
    // Firmware boots always have the platform; a direct boot has it, and
    // its ACPI tables in reserved RAM, when asked.
    let firmware = match &mut boot {
        Boot::Ovmf(crate::firmware::Image { vars, .. }) => Some((
            crate::firmware::Platform::new(ram.0.len, bus.boot_order, tpm.take(), false, count)?,
            Some(vars),
        )),
        // main placed this boot's tables in RAM before registration.
        Boot::Linux(_) if acpi.is_some() => Some((
            crate::firmware::Platform::new(
                ram.0.len,
                None,
                tpm.take(),
                endpoints.control.is_some(),
                count,
            )?,
            None,
        )),
        Boot::Linux(_) => None,
    };
    let firmware = std::sync::Mutex::new(firmware);
    let shared = SharedBus {
        multicore: count > 1,
        bus: std::sync::Mutex::new(bus),
        power: &crate::firmware::POWER,
        serial: legacy.serial,
        clock: std::sync::Mutex::new(legacy.clock),
        keyboard: key_socket
            .as_ref()
            .map(|_| crate::keyboard::Keyboard::default()),
        consumed: std::sync::Condvar::new(),
        pointer_changed: std::sync::Condvar::new(),
        sound_changed: std::sync::Condvar::new(),
        storage_changed: std::sync::Condvar::new(),
        stopped: std::sync::atomic::AtomicBool::new(false),
    };
    let mem = &ram;
    std::thread::scope(|scope| {
        let _stop = StopReceivers(&shared);
        if let (Some(keys), Some(socket)) = (&shared.keyboard, key_socket) {
            std::thread::Builder::new().spawn_scoped(scope, || {
                if let Err(e) = keys.listen(socket, &shared.stopped, |level| {
                    set_irq(&vm, [1, u32::from(level)])
                }) {
                    eprintln!("td-vmm: keyboard receiver: {e}");
                    std::process::exit(1);
                }
            })?;
        }
        if let Some(socket) = serial_socket {
            std::thread::Builder::new().spawn_scoped(scope, || {
                if let Err(e) = shared.serial.listen(socket, &shared.stopped, |level| {
                    set_irq(&vm, [4, u32::from(level)])
                }) {
                    eprintln!("td-vmm: serial receiver: {e}");
                    std::process::exit(1);
                }
            })?;
        }
        if let Some(listener) = vm_listener {
            std::thread::Builder::new().spawn_scoped(scope, || {
                if let Err(e) = shared.vm_port(listener, &vm, mem) {
                    eprintln!("td-vmm: VM port: {e}");
                    std::process::exit(1);
                }
            })?;
        }
        if let Some(socket) = pointer_socket {
            std::thread::Builder::new().spawn_scoped(scope, || {
                if let Err(e) = shared.pointer(socket, &vm, mem) {
                    eprintln!("td-vmm: pointer: {e}");
                    std::process::exit(1);
                }
            })?;
        }
        if let Some(socket) = slot_socket {
            std::thread::Builder::new().spawn_scoped(scope, || {
                if let Err(e) = shared.hotplug(socket, &vm) {
                    eprintln!("td-vmm: PCIe hotplug: {e}");
                    std::process::exit(1);
                }
            })?;
        }
        if let Some(socket) = usb_socket {
            let mem = &ram.1;
            std::thread::Builder::new().spawn_scoped(scope, || {
                if let Err(e) = shared.usb_port(socket, &vm, mem) {
                    eprintln!("td-vmm: USB port: {e}");
                    std::process::exit(1);
                }
            })?;
        }
        if shared.lock()?.has_controllers() {
            let mem = &ram.1;
            std::thread::Builder::new().spawn_scoped(scope, || {
                if let Err(e) = crate::virtio::serve_controllers(
                    &shared.bus,
                    &shared.storage_changed,
                    &shared.stopped,
                    mem,
                    |level| set_irq(&vm, level),
                ) {
                    eprintln!("td-vmm: storage controller worker: {e}");
                    std::process::exit(1);
                }
            })?;
        }
        if shared.lock()?.has_virtio_disk() {
            std::thread::Builder::new().spawn_scoped(scope, || {
                let served = crate::virtio::serve_storage(
                    &shared.bus,
                    &shared.storage_changed,
                    &shared.stopped,
                    mem,
                    |level| set_irq(&vm, level),
                );
                // As the other workers do; the vCPU thread flushes the
                // console on every COM1 write, so no console tail is lost.
                if let Err(e) = served {
                    eprintln!("td-vmm: storage worker: {e}");
                    std::process::exit(1);
                }
            })?;
        }
        if has_sound {
            std::thread::Builder::new().spawn_scoped(scope, || {
                if let Err(e) = shared.sound_clock(&vm, mem) {
                    eprintln!("td-vmm: audio clock: {e}");
                    std::process::exit(1);
                }
            })?;
        }
        if let Some(socket) = receiver {
            std::thread::Builder::new().spawn_scoped(scope, || {
                if let Err(e) = shared.listen(socket, &vm) {
                    eprintln!("td-vmm: Ethernet receiver: {e}");
                    std::process::exit(1);
                }
            })?;
        }
        // The user network's router has no guest memory, bus or IRQ: only
        // its end of the wire (td-vmm/DESIGN.md, "User network").
        if let Some((socket, egress)) = router {
            let stopped = &shared.stopped;
            std::thread::Builder::new().spawn_scoped(scope, move || {
                if let Err(e) = crate::user_net::run(socket, egress, forward, stopped) {
                    eprintln!("td-vmm: user network router: {e}");
                    std::process::exit(1);
                }
            })?;
        }
        let (vm, shared, firmware) = (&vm, &shared, &firmware);
        let button = matches!(
            &*firmware.lock().map_err(|_| invalid("platform lock poisoned"))?,
            Some((platform, _)) if platform.has_power_button()
        );
        if button {
            std::thread::Builder::new().spawn_scoped(scope, || {
                if let Err(e) = power_button(vm, firmware, shared.power) {
                    eprintln!("td-vmm: power button: {e}");
                    std::process::exit(1);
                }
            })?;
        }
        // Serialize setup and entry failures with any exit already in progress.
        let finish = |result| -> ! {
            let _guard = firmware.lock().unwrap_or_else(|e| e.into_inner());
            end_machine(result)
        };
        for ap in cpus {
            let spawned = std::thread::Builder::new().spawn_scoped(scope, move || {
                finish(run_cpu(ap, vm, len, mem, shared, firmware, None))
            });
            if let Err(error) = spawned {
                finish(Err(error));
            }
        }
        let result = run_cpu(cpu, vm, len, mem, shared, firmware, display.as_mut());
        if count > 1 {
            finish(result);
        }
        result
    })
}

// Every exit from the scope body must release the threads it will join,
// including failure to start a second receiver.
struct StopReceivers<'a>(&'a SharedBus);
impl Drop for StopReceivers<'_> {
    fn drop(&mut self) {
        let guard = self.0.bus.lock().unwrap_or_else(|e| e.into_inner());
        self.0
            .stopped
            .store(true, std::sync::atomic::Ordering::Release);
        self.0.consumed.notify_all();
        self.0.sound_changed.notify_all();
        self.0.storage_changed.notify_all();
        drop(guard);
        self.0.power.stop_storage();
        self.0.power.stop_button();
    }
}

struct SharedBus {
    multicore: bool,
    serial: crate::serial::Port,
    /// Shared across vCPUs for port 0x70 and 0x71 accesses.
    clock: std::sync::Mutex<crate::rtc::Clock>,
    keyboard: Option<crate::keyboard::Keyboard>,
    bus: std::sync::Mutex<crate::virtio::Bus>,
    consumed: std::sync::Condvar,
    pointer_changed: std::sync::Condvar,
    sound_changed: std::sync::Condvar,
    /// New queue or controller work, completion or shutdown.
    storage_changed: std::sync::Condvar,
    stopped: std::sync::atomic::AtomicBool,
    /// Whether the guest is suspended, shared with the control socket.
    power: &'static crate::firmware::Power,
}
impl SharedBus {
    fn lock(&self) -> io::Result<std::sync::MutexGuard<'_, crate::virtio::Bus>> {
        self.bus
            .lock()
            .map_err(|_| invalid("virtio bus lock poisoned"))
    }
    fn vm_port(
        &self,
        listener: std::os::unix::net::UnixListener,
        vm: &File,
        mem: &Ram,
    ) -> io::Result<()> {
        let mut relay = crate::vm_port::Relay::new();
        while !self.stopped.load(std::sync::atomic::Ordering::Acquire) {
            {
                let bus = self.lock()?;
                let Some(port) = &bus.vm_port else {
                    return Ok(());
                };
                relay.synchronize(port);
            }
            relay.poll(&listener)?;
            let mut bus = self.lock()?;
            let before = bus.irq();
            let Some(port) = &mut bus.vm_port else {
                return Ok(());
            };
            let progress = relay.transfer(port, mem)?;
            if before != bus.irq() {
                set_irq(vm, bus.irq())?;
            }
            drop(bus);
            if !progress {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        Ok(())
    }
    fn pointer(
        &self,
        socket: std::os::unix::net::UnixDatagram,
        vm: &File,
        mem: &Ram,
    ) -> io::Result<()> {
        use std::sync::atomic::Ordering;
        let mut buf = [0; 7];
        while !self.stopped.load(Ordering::Acquire) {
            let Some(report) =
                crate::pointer::Report::parse(crate::receive_input(&socket, &mut buf)?)
            else {
                continue;
            };
            let mut bus = self.lock()?;
            let Some(generation) = bus.pointer.as_ref().map(|p| p.generation()) else {
                return Ok(());
            };
            loop {
                let before = bus.irq();
                let Some(pointer) = &mut bus.pointer else {
                    return Ok(());
                };
                if pointer.generation() != generation {
                    break;
                }
                let done = pointer.report(mem, report)?;
                if before != bus.irq() {
                    set_irq(vm, bus.irq())?;
                }
                if done || self.stopped.load(Ordering::Acquire) {
                    break;
                }
                bus = self
                    .pointer_changed
                    .wait_timeout(bus, crate::INPUT_WAIT)
                    .map_err(|_| invalid("tablet input lock poisoned"))?
                    .0;
            }
        }
        Ok(())
    }

    fn hotplug(&self, socket: std::os::unix::net::UnixDatagram, vm: &File) -> io::Result<()> {
        let mut buf = [0; 16];
        while !self.stopped.load(std::sync::atomic::Ordering::Acquire) {
            let present = match crate::receive_input(&socket, &mut buf)? {
                b"attach" => true,
                b"detach" => false,
                _ => continue,
            };
            let mut bus = self.lock()?;
            let before = bus.slot_irq();
            if let Some(port) = &mut bus.port_slot {
                port.set(present);
            }
            if before != bus.slot_irq() {
                set_irq(vm, bus.slot_irq())?;
            }
        }
        Ok(())
    }

    /// `attach` and `detach` move the USB stick. A sender that needs to know
    /// watches the guest, as with the sound slot.
    fn usb_port(
        &self,
        socket: std::os::unix::net::UnixDatagram,
        vm: &File,
        mem: &File,
    ) -> io::Result<()> {
        use std::sync::atomic::Ordering;
        let mut buf = [0; 16];
        while !self.stopped.load(Ordering::Acquire) {
            let present = match crate::receive_input(&socket, &mut buf)? {
                b"attach" => true,
                b"detach" => false,
                _ => continue,
            };
            let mut bus = self.lock()?;
            loop {
                let before = bus.sources();
                if bus.plug_stick(present, mem)? {
                    let after = bus.sources();
                    if (before == 0) != (after == 0) {
                        set_irq(vm, bus.irq())?;
                    } else if crate::virtio::reedge(before, after) {
                        set_irq(vm, [u32::from(crate::virtio::IRQ), 0])?;
                        set_irq(vm, bus.irq())?;
                    }
                    break;
                }
                if self.stopped.load(Ordering::Acquire) {
                    break;
                }
                bus = self
                    .storage_changed
                    .wait_timeout(bus, crate::INPUT_WAIT)
                    .map_err(|_| invalid("USB port lock poisoned"))?
                    .0;
            }
        }
        Ok(())
    }

    fn sound_clock(&self, vm: &File, mem: &Ram) -> io::Result<()> {
        use std::{sync::atomic::Ordering, time::Instant};
        let mut bus = self.lock()?;
        while !self.stopped.load(Ordering::Acquire) {
            if let Some(deadline) = bus.sound_deadline() {
                let now = Instant::now();
                if now >= deadline {
                    let before = bus.irq();
                    for sound in bus
                        .sound
                        .iter_mut()
                        .flatten()
                        .filter(|s| s.deadline().is_some_and(|due| due <= now))
                    {
                        sound.complete_period(mem)?;
                    }
                    if before != bus.irq() {
                        set_irq(vm, bus.irq())?;
                    }
                    continue;
                }
                bus = self
                    .sound_changed
                    .wait_timeout(bus, deadline - now)
                    .map_err(|_| invalid("audio timer lock poisoned"))?
                    .0;
            } else {
                bus = self
                    .sound_changed
                    .wait(bus)
                    .map_err(|_| invalid("audio timer lock poisoned"))?;
            }
        }
        Ok(())
    }

    fn listen(&self, socket: std::os::unix::net::UnixDatagram, vm: &File) -> io::Result<()> {
        use std::sync::atomic::Ordering;
        // One extra byte distinguishes an oversized datagram from an MTU-sized one.
        let mut frame = [0; crate::network::MAX_PACKET - crate::network::HEADER + 1];
        while !self.stopped.load(Ordering::Acquire) {
            let n = match socket.recv(&mut frame) {
                Ok(n) if n < frame.len() => n,
                Ok(_) => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                    ) =>
                {
                    continue
                }
                Err(e) => return Err(e),
            };
            let mut bus = self
                .consumed
                .wait_while(self.lock()?, |b| {
                    b.pending() && !self.stopped.load(Ordering::Acquire)
                })
                .map_err(|_| invalid("virtio bus lock poisoned"))?;
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
            let before = bus.irq();
            if let Some(bytes) = frame.get(..n) {
                bus.stage(bytes);
            }
            if before != bus.irq() {
                set_irq(vm, bus.irq())?;
            }
        }
        Ok(())
    }
}

// A peer can be inside KVM_RUN indefinitely, even before its first SIPI.
// Power off the whole machine together while all mappings are still live.
fn end_machine(result: io::Result<()>) -> ! {
    if let Err(error) = result {
        eprintln!("td-vmm: {error}");
        std::process::exit(1);
    }
    std::process::exit(0);
}

/// Latches each control-socket press into PM1 and drives the SCI under the
/// platform lock, which the vCPU's PM1 accesses also hold. The press is
/// taken under that lock, so presses queued while a vCPU holds it, as
/// through an S3 suspend, stay one, and none is latched once the machine
/// ends.
fn power_button(
    vm: &File,
    firmware: &std::sync::Mutex<Platform<'_>>,
    power: &crate::firmware::Power,
) -> io::Result<()> {
    while power.wait_for_button()? {
        let mut guard = firmware
            .lock()
            .map_err(|_| invalid("platform lock poisoned"))?;
        if !power.take_button()? {
            continue;
        }
        if let Some((platform, _)) = guard.as_mut() {
            platform.press_power_button();
            if let Some(level) = platform.sci_change() {
                set_irq(vm, [u32::from(crate::acpi::SCI_IRQ), u32::from(level)])?;
            }
        }
    }
    Ok(())
}

type Platform<'a> = Option<(
    crate::firmware::Platform,
    Option<&'a mut crate::firmware::Flash>,
)>;

fn run_cpu(
    cpu: File,
    vm: &File,
    len: usize,
    mem: &Ram,
    shared: &SharedBus,
    devices: &std::sync::Mutex<Platform<'_>>,
    mut display: Option<&mut FirmwareDisplay>,
) -> io::Result<()> {
    let mut run = Mapping::map(len, &cpu)?;
    loop {
        shared.power.before_entry()?;
        match enter(&cpu) {
            // A secondary processor can return EAGAIN while awaiting SIPI.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                continue
            }
            result => result?,
        };
        let mut guard = devices
            .lock()
            .map_err(|_| invalid("platform lock poisoned"))?;
        let result = match handle_exit(
            &cpu,
            vm,
            &mut run,
            mem,
            shared,
            &mut guard,
            display.as_deref_mut(),
        ) {
            Ok(false) => continue,
            Ok(true) => Ok(()),
            Err(error) => Err(error),
        };
        if shared.multicore {
            // Commit the terminal exit before another vCPU can service I/O.
            end_machine(result);
        }
        return result;
    }
}

fn handle_exit(
    cpu: &File,
    vm: &File,
    run: &mut Mapping,
    mem: &Ram,
    shared: &SharedBus,
    firmware: &mut Platform<'_>,
    mut display: Option<&mut FirmwareDisplay>,
) -> io::Result<bool> {
    let mut console = io::stdout().lock();
    let map = run.bytes();
    match u32::from_le_bytes(field(map, 8)?) {
        2 => {
            let [direction, width] = field(map, 32)?;
            let port = u16::from_le_bytes(field(map, 34)?);
            let count = u32::from_le_bytes(field(map, 36)?) as usize;
            let offset = usize::try_from(u64::from_le_bytes(field(map, 40)?))
                .map_err(|_| invalid("bad I/O offset"))?;
            if !matches!(width, 1 | 2 | 4) || direction > 1 {
                return Err(invalid("bad KVM I/O exit"));
            }
            let size = count
                .checked_mul(usize::from(width))
                .ok_or_else(|| invalid("bad I/O count"))?;
            let data = map
                .get_mut(offset..)
                .and_then(|b| b.get_mut(..size))
                .ok_or_else(|| invalid("bad I/O range"))?;
            for word in data.chunks_exact_mut(usize::from(width)) {
                if direction == 0 {
                    word.fill(0xff);
                }
                {
                    let mut bus = crate::virtio::wait_for_storage(
                        shared.lock()?,
                        &shared.storage_changed,
                        port,
                        direction == 0,
                    )?;
                    let pending = bus.pending();
                    let before = bus.irq();
                    let sources = bus.sources();
                    let deadline = bus.sound_deadline();
                    let slot_irq = bus.slot_irq();
                    bus.port(port, word, direction == 0, mem)?;
                    if slot_irq != bus.slot_irq() {
                        set_irq(vm, bus.slot_irq())?;
                    }
                    if deadline != bus.sound_deadline() {
                        shared.sound_changed.notify_one();
                    }
                    if let Some(display) = display.as_deref_mut() {
                        if let Some(offset) = bus.display_config(port) {
                            display.card.config(offset, word, direction == 0);
                            if direction == 1 {
                                display.update_mapping(vm)?;
                            }
                        } else {
                            display.card.port(port, word, direction == 0);
                        }
                    }
                    let irq = bus.irq();
                    if irq != before {
                        set_irq(vm, irq)?;
                    } else if crate::virtio::reedge(sources, bus.sources()) {
                        reassert(vm, irq)?;
                    }
                    if pending {
                        shared.consumed.notify_one();
                    }
                    if bus.disk_kicked() {
                        shared.storage_changed.notify_all();
                    }
                }
                if let Some((platform, _)) = firmware {
                    platform.port(port, word, direction == 0);
                    if let Some(level) = platform.sci_change() {
                        set_irq(vm, [u32::from(crate::acpi::SCI_IRQ), u32::from(level)])?;
                    }
                    // ACPI soft-off ends the machine as a reset does.
                    if platform.powered_off() {
                        return console.flush().map(|()| true);
                    }
                }
                if let [value] = word {
                    match port {
                        0x3f8..=0x3ff => {
                            shared.serial.port(
                                port,
                                direction == 0,
                                value,
                                &mut console,
                                |level| set_irq(vm, [4, u32::from(level)]),
                            )?;
                            // Each transmitted byte reaches standard
                            // output at once: a prompt ends no line.
                            if direction == 1 {
                                console.flush()?;
                            }
                            // A power cut lands here, before the guest
                            // runs one more instruction: what it wrote
                            // is already on the image and the TPM state.
                            if shared.serial.cut()? {
                                console.flush()?;
                                eprintln!("td-vmm: power cut at the console line");
                                std::process::exit(crate::serial::CUT_EXIT);
                            }
                        }
                        0x2f8..=0x2ff => {
                            shared.serial.side(port, direction == 0, value, |level| {
                                set_irq(vm, [3, u32::from(level)])
                            })?;
                        }
                        0x70 | 0x71 => {
                            let mut clock = shared
                                .clock
                                .lock()
                                .map_err(|_| invalid("real-time clock lock poisoned"))?;
                            match (port, direction) {
                                (0x70, 1) => clock.select(*value),
                                // Only firmware, which has the flash, reads memory sizing.
                                (0x71, 0) => {
                                    let index = clock.selected();
                                    *value = firmware
                                        .as_ref()
                                        .and_then(|(p, flash)| {
                                            flash.as_ref().and(p.memory_cmos(index))
                                        })
                                        .unwrap_or_else(|| clock.read());
                                }
                                (0x71, _) => clock.write(*value),
                                _ => {}
                            }
                        }
                        0x64 if direction == 1 && *value == 0xfe => {
                            return console.flush().map(|()| true)
                        }
                        0x60 | 0x64 => {
                            if let Some(keys) = &shared.keyboard {
                                keys.port(port, direction == 0, value, |level| {
                                    set_irq(vm, [1, u32::from(level)])
                                })?;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        6 => {
            let addr = u64::from_le_bytes(field(map, 32)?);
            let len = u32::from_le_bytes(field(map, 48)?) as usize;
            let [write] = field(map, 52)?;
            let data = map
                .get_mut(40..48)
                .and_then(|s| s.get_mut(..len))
                .ok_or_else(|| invalid("invalid MMIO size"))?;
            if write == 0 {
                data.fill(0xff);
            }
            {
                let mut bus = shared
                    .storage_changed
                    .wait_while(shared.lock()?, |bus| bus.waits_for_mmio(addr))
                    .map_err(|_| invalid("storage bus lock poisoned"))?;
                let before = bus.irq();
                let sources = bus.sources();
                let deadline = bus.sound_deadline();
                bus.sound_access(addr, data, write != 0, mem)?;
                if bus.storage_access(addr, data, write != 0, mem)? {
                    shared.storage_changed.notify_all();
                }
                if let Some(port) = &mut bus.vm_port {
                    port.access(addr, data, write != 0, mem)?;
                }
                if let Some(pointer) = &mut bus.pointer {
                    pointer.access(addr, data, write != 0, mem)?;
                    if write != 0 {
                        shared.pointer_changed.notify_one();
                    }
                }
                if bus.sound_deadline() != deadline {
                    shared.sound_changed.notify_one();
                }
                let irq = bus.irq();
                if irq != before {
                    set_irq(vm, irq)?;
                } else if crate::virtio::reedge(sources, bus.sources()) {
                    reassert(vm, irq)?;
                }
            }
            if let Some((platform, vars)) = firmware {
                if let Some(vars) = vars {
                    vars.access(addr, data, write != 0);
                }
                platform.mmio(addr, data, write != 0)?;
            }
        }
        8 => return Err(invalid("KVM guest shutdown (possible triple fault)")),
        reason => {
            eprintln!("td-vmm: KVM exit {reason}");
            return Err(invalid("unhandled KVM exit"));
        }
    }
    // S3: the machine waits for its wake, then resumes where firmware
    // would hand over, at the guest's real-mode waking vector.
    if let Some((platform, _)) = firmware {
        if platform.take_suspend() {
            console.flush()?;
            shared.power.suspend()?;
            // A host may resume immediately on seeing this line.
            let _ = writeln!(io::stderr(), "td-vmm: suspended to RAM");
            shared.power.wait_for_wake()?;
            platform.resumed();
            let vector = resume_real_mode(cpu, run, mem)?;
            shared.power.resumed()?;
            let _ = writeln!(
                io::stderr(),
                "td-vmm: resumed from S3 at waking vector {vector:#x}"
            );
        }
    }
    Ok(false)
}

impl Segment {
    fn real(selector: u16, kind: u8) -> Self {
        Self {
            base: u64::from(selector) << 4,
            limit: 0xffff,
            selector,
            kind,
            present: 1,
            s: 1,
            ..Self::default()
        }
    }
}

/// Restarts the vCPU in real mode at the direct boot's FACS waking
/// vector, with RAM and devices as the guest left them.
fn resume_real_mode(cpu: &File, run: &mut Mapping, mem: &File) -> io::Result<u32> {
    use std::os::unix::fs::FileExt;
    // One entry with immediate_exit set completes the guest's pending
    // port write before its registers are replaced.
    let immediate_exit = |run: &mut Mapping, value| {
        let flag = run
            .bytes()
            .get_mut(1)
            .ok_or_else(|| invalid("short KVM run mapping"))?;
        *flag = value;
        Ok::<(), io::Error>(())
    };
    immediate_exit(run, 1)?;
    let completed = enter(cpu);
    immediate_exit(run, 0)?;
    match completed {
        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
        other => {
            other?;
        }
    }
    let mut vector = [0; 4];
    mem.read_exact_at(&mut vector, crate::acpi::DIRECT_WAKING_VECTOR)?;
    let vector = u32::from_le_bytes(vector);
    let segment = u16::try_from(vector >> 4)
        .ok()
        .filter(|_| vector != 0)
        .ok_or_else(|| invalid("the guest left no real-mode waking vector"))?;
    edit_sregs(cpu, |s| {
        s.cs = Segment::real(segment, 11);
        s.ds = Segment::real(0, 3);
        s.es = s.ds;
        s.ss = s.ds;
        s.fs = s.ds;
        s.gs = s.ds;
        // A busy TSS and an LDT, both system descriptors, as at reset.
        s.tr = Segment {
            s: 0,
            ..Segment::real(0, 11)
        };
        s.ldt = Segment {
            s: 0,
            ..Segment::real(0, 2)
        };
        s.gdt = Table {
            limit: 0xffff,
            ..Table::default()
        };
        s.idt = s.gdt;
        // The architectural reset values: real mode, no paging, no long mode.
        (s.cr0, s.cr2, s.cr3, s.cr4, s.efer) = (0x6000_0010, 0, 0, 0, 0);
        // No interrupt is pending into a fresh real-mode start.
        s.interrupt_bitmap = [0; 4];
    })?;
    // General registers zero; RIP the vector's offset; RFLAGS its fixed bit.
    let mut regs = [0; 18];
    let [.., ip, flags] = &mut regs;
    (*ip, *flags) = (u64::from(vector & 0xf), 2);
    set_regs(cpu, regs)?;
    Ok(vector)
}

fn field<const N: usize>(bytes: &[u8], start: usize) -> io::Result<[u8; N]> {
    bytes
        .get(start..)
        .and_then(|b| b.get(..N))
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| invalid("short KVM run mapping"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_index_is_the_memory_files_own_aligned_word() -> io::Result<()> {
        use std::{os::unix::fs::FileExt, sync::atomic::Ordering};
        let ram = Ram::new(8192)?;
        ram.write_all_at(&[0xff, 0x27], 4098)?;
        let index = ram.index(4098)?;
        assert_eq!(index.load(Ordering::Acquire), 0x27ff);
        index.store(0x2800, Ordering::Release);
        assert_eq!(crate::virtio::read_at(&ram, 4096)?, [0, 0, 0, 0x28, 0, 0]);
        assert!(ram.index(8190).is_ok());
        for outside in [4097, 8191, 8192, u64::MAX] {
            assert!(ram.index(outside).is_err(), "{outside}");
        }
        Ok(())
    }

    #[test]
    fn only_the_feature_leaf_says_there_is_a_hypervisor() {
        for count in [1, 2] {
            for told in [0, 1 << 31] {
                let mut entries =
                    [0, 1, 7, 0x4000_0001].map(|leaf| [leaf, 0, 0, 5, 4, told | 2, 3, 0, 0, 0]);
                guest_cpuid(&mut entries, 0, count);
                assert_eq!(
                    entries.map(|entry| entry[5]),
                    [told | 2, 0x8000_0002, told | 2, told | 2]
                );
            }
        }
    }

    #[test]
    fn a_sole_vcpu_has_apic_id_zero_whatever_the_host_cpu() {
        let mut entries = [1, 0xb, 0x1f, 7].map(|leaf| [leaf, 0, 0, 5, 0x0710_0800, 0, 7, 0, 0, 0]);
        guest_cpuid(&mut entries, 0, 1);
        assert_eq!(
            entries.map(|entry| (entry[4], entry[6])),
            [
                (0x0001_0800, 7),
                (0x0710_0800, 0),
                (0x0710_0800, 0),
                (0x0710_0800, 7)
            ]
        );
    }

    #[test]
    fn topology_uses_guest_apic_ids_and_one_thread_per_core() {
        for count in 2u8..=crate::MAX_CPUS {
            for id in 0..count {
                let leaf = |function, index| {
                    let eax = if matches!(function, 4 | 0x8000_001d) {
                        0xffff_c001
                    } else {
                        1
                    };
                    let ecx = if function == 0x8000_0008 {
                        0x0001_f0ff
                    } else {
                        0
                    };
                    let mut entry = [function, index, 0, eax, u32::MAX, ecx, 0, 0, 0, 0];
                    topology(&mut entry, id, count);
                    [entry[3], entry[4], entry[5], entry[6]]
                };
                let width = u32::from(count).next_power_of_two().trailing_zeros();
                let id = u32::from(id);
                let count = u32::from(count);
                assert_eq!(
                    leaf(1, 0),
                    [1, (id << 24) | (count << 16) | 0xffff, 0, 1 << 28]
                );
                for number in [0xb, 0x1f] {
                    assert_eq!(leaf(number, 0), [0, 1, 0x100, id]);
                    assert_eq!(leaf(number, 1), [width, count, 0x201, id]);
                    assert_eq!(leaf(number, 2), [0, 0, 2, id]);
                }
                assert_eq!(leaf(4, 0)[0], ((count - 1) << 26) | 1);
                assert_eq!(leaf(0x8000_001d, 0)[0], 1);
                for cache in [4, 0x8000_001d] {
                    let mut end = [cache, 1, 0, 0, 0, 0, 0, 0, 0, 0];
                    topology(&mut end, id as u8, count as u8);
                    assert_eq!(end[3], 0);
                }
                assert_eq!(
                    leaf(0x8000_0008, 0)[2],
                    0x10000 | (width << 12) | (count - 1)
                );
                assert_eq!(leaf(0x8000_001e, 0), [id, id, 0, 0]);
            }
        }
    }
}
