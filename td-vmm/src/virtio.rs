//! Legacy virtio PCI transport shared by disk and Ethernet functions.
use crate::disk_health::Health;
use crate::{block::Block, invalid, kvm::Ram, network};
use std::{fs::File, io, os::unix::fs::FileExt, path::Path, sync::atomic::Ordering};
pub(super) const QUEUE: u16 = 128;
const BAR_SIZE: u16 = 64;
/// Every PCI INTx pin shares this line; the ACPI routing table names it.
pub(super) const IRQ: u8 = 11;
/// The USB host controller's memory BAR.
const USB_BAR: u32 = 0xe001_0000;
/// The USB host in `Bus::storage`, and the first of the further SATA disks
/// behind it, at PCI devices 11 and 12.
const USB_SLOT: usize = 2;
const SATA_SLOT: usize = 3;
/// Their memory BARs, a page each: past the two an installer target and a
/// disk ahead of it have as AHCI adapters.
const SATA_BAR: u32 = 0xe000_e000;
pub(super) enum Medium {
    Disk(Block),
    InstallSource(Block),
    Optical(crate::optical::Drive),
    /// A USB storage device on its own xHCI controller.
    Usb(Block),
    /// An ATAPI drive on its own AHCI adapter.
    SataOptical(crate::optical::Drive),
}
pub(super) enum Companion {
    Seed(std::ffi::OsString),
    InstallTarget(Block),
}
enum Backend {
    Disk(Block),
    Optical(crate::optical::Drive),
    Network(network::Nic),
}
struct Device {
    backend: Backend,
    command: u16,
    bar: u32,
    queue_select: u16,
    queues: [Queue; 3],
    negotiated: u32,
    status: u8,
    irq: bool,
    /// A disk's queue notified since the storage worker last took it.
    kicked: bool,
    /// The storage worker serves this disk's queue with the bus unlocked.
    busy: bool,
}

/// A disk queue taken by the storage worker: its ring and cursor as the
/// bus held them, the features the driver negotiated, and the disk over
/// its own descriptor, so requests, a flush included, run with the bus
/// unlocked and the vCPU running.
pub(super) struct DiskWork {
    slot: usize,
    queue: Queue,
    negotiated: u32,
    medium: QueueMedium,
}

enum QueueMedium {
    Disk(Block),
    Optical(crate::optical::Drive),
}

/// The storage worker: serves notified disk queues until `stopped`,
/// which the monitor sets under the bus lock before waking `changed`.
/// Each queue is taken under the lock, served with it released, and
/// handed back under it; `irq` drives a changed interrupt level.
pub(super) fn serve_storage(
    bus: &std::sync::Mutex<Bus>,
    changed: &std::sync::Condvar,
    stopped: &std::sync::atomic::AtomicBool,
    mem: &Ram,
    mut irq: impl FnMut([u32; 2]) -> io::Result<()>,
) -> io::Result<()> {
    use std::sync::atomic::Ordering;
    let poisoned = || invalid("virtio bus lock poisoned");
    let mut guard = bus.lock().map_err(|_| poisoned())?;
    loop {
        if stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        let Some(mut work) = guard.take_disk_work()? else {
            guard = changed.wait(guard).map_err(|_| poisoned())?;
            continue;
        };
        drop(guard);
        let interrupt = work.run(mem)?;
        guard = bus.lock().map_err(|_| poisoned())?;
        let before = guard.irq();
        guard.finish_disk_work(&work, interrupt);
        if before != guard.irq() {
            irq(guard.irq())?;
        }
        changed.notify_all();
    }
}

/// The vCPU side: before a port access the storage worker must finish
/// first, waits for it with the lock released. The worker outlives the
/// vCPU loop, and a worker error ends the process, so it always finishes.
pub(super) fn wait_for_storage<'a>(
    mut guard: std::sync::MutexGuard<'a, Bus>,
    changed: &std::sync::Condvar,
    port: u16,
    read: bool,
) -> io::Result<std::sync::MutexGuard<'a, Bus>> {
    while guard.waits_for_storage(port, read) {
        guard = changed
            .wait(guard)
            .map_err(|_| invalid("virtio bus lock poisoned"))?;
    }
    Ok(guard)
}

impl DiskWork {
    /// Serves every request posted so far; whether the driver wants the
    /// interrupt.
    pub(super) fn run(&mut self, mem: &Ram) -> io::Result<bool> {
        self.queue.drain(mem, QUEUE, |chain| match &self.medium {
            QueueMedium::Disk(disk) => disk.request(mem, chain, self.negotiated),
            QueueMedium::Optical(drive) => drive.request(mem, chain),
        })
    }
}
#[derive(Clone, Copy, Default)]
struct Queue {
    pfn: u32,
    cursor: Cursor,
}
#[derive(Clone, Copy, Default)]
pub(super) struct Cursor {
    avail: u16,
    used: u16,
}

pub(super) struct Bus {
    address: u32,
    firmware: bool,
    pub(super) boot_order: Option<&'static crate::firmware::BootOrder>,
    incoming: [u8; network::MAX_PACKET],
    pending: usize,
    /// The slot after the disk the storage worker last took, where its
    /// next search starts, so a busy disk cannot starve another.
    next_disk: usize,
    slots: [Option<Device>; 3],
    pub(super) pointer: Option<crate::pointer::Device>,
    pub(super) vm_port: Option<crate::vm_port::Device>,
    pub(super) port_slot: Option<crate::pcie::Port>,
    pub(super) sound: [Option<crate::sound::Device>; 2],
    storage: [ControllerSlot; 5],
}

/// The controller presenting the installer target and a raw disk ahead
/// of it instead of virtio.
#[derive(Clone, Copy)]
pub(super) enum Interface {
    Nvme,
    Ahci,
}

// Slots zero and one present installer disks, slot two the USB host and the
// last two further SATA disks.
#[allow(clippy::large_enum_variant)]
enum Storage {
    Nvme(crate::nvme::Controller),
    Ahci(crate::ahci::Controller),
    Usb(crate::xhci::Controller),
}

impl Storage {
    fn new(interface: Interface, disk: Block, low_end: usize, slot: u32) -> Self {
        match interface {
            Interface::Nvme => Self::Nvme(crate::nvme::Controller::new(
                disk,
                low_end,
                0xe000_4000 + slot * 0x4000,
            )),
            Interface::Ahci => Self::Ahci(crate::ahci::Controller::new(
                disk,
                low_end,
                0xe000_c000 + slot * 0x1000,
            )),
        }
    }
    fn config(&mut self, offset: usize, data: &mut [u8], read: bool) -> io::Result<()> {
        match self {
            Self::Nvme(c) => c.config(offset, data, read),
            Self::Ahci(c) => c.config(offset, data, read),
            Self::Usb(c) => c.config(offset, data, read),
        }
    }
    fn access(&mut self, addr: u64, data: &mut [u8], write: bool, mem: &File) -> io::Result<()> {
        match self {
            Self::Nvme(c) => c.access(addr, data, write, mem),
            Self::Ahci(c) => c.access(addr, data, write, mem),
            Self::Usb(c) => c.access(addr, data, write, mem),
        }
    }
    fn defer_write(&mut self, offset: usize, data: &[u8]) -> io::Result<bool> {
        match self {
            Self::Nvme(c) => c.defer_write(offset, data),
            Self::Ahci(c) => Ok(c.defer_write(offset)),
            Self::Usb(_) => Ok(crate::xhci::Controller::defer_write(offset, data.len())),
        }
    }
    fn window(&self) -> Option<std::ops::Range<u64>> {
        match self {
            Self::Nvme(c) => c.window(),
            Self::Ahci(c) => c.window(),
            Self::Usb(c) => c.window(),
        }
    }
    fn interrupt(&self) -> bool {
        match self {
            Self::Nvme(c) => c.interrupt(),
            Self::Ahci(c) => c.interrupt(),
            Self::Usb(c) => c.interrupt(),
        }
    }
}

pub(super) fn storage_window(
    command: u16,
    low_end: usize,
    bar: u32,
    bytes: u32,
) -> Option<std::ops::Range<u64>> {
    if command & 2 == 0 || (bar as usize) < low_end || bar >= 0xfec0_0000 {
        return None;
    }
    let start = u64::from(bar);
    Some(start..start + u64::from(bytes))
}

struct ControllerSlot {
    device: Option<Storage>,
    posted: Option<Posted>,
}

// A vCPU may reuse the exit page as soon as it posts the write. The
// decoded BAR and INTx level stay visible until the worker hands back
// the controller, including when another device samples the shared line.
struct Posted {
    window: std::ops::Range<u64>,
    interrupt: bool,
    addr: u64,
    bytes: [u8; 8],
    len: usize,
}

impl ControllerSlot {
    fn interrupt(&self) -> bool {
        match &self.posted {
            Some(write) => write.interrupt,
            None => self.device.as_ref().is_some_and(Storage::interrupt),
        }
    }
}

pub(super) fn serve_controllers(
    bus: &std::sync::Mutex<Bus>,
    changed: &std::sync::Condvar,
    stopped: &std::sync::atomic::AtomicBool,
    mem: &File,
    mut irq: impl FnMut([u32; 2]) -> io::Result<()>,
) -> io::Result<()> {
    let poisoned = || invalid("storage bus lock poisoned");
    let mut guard = bus.lock().map_err(|_| poisoned())?;
    let mut next = 0;
    loop {
        let count = guard.storage.len();
        let pending = guard
            .storage
            .iter_mut()
            .enumerate()
            .skip(next)
            .find(|(_, slot)| slot.posted.is_some());
        let Some((index, slot)) = pending else {
            if next != 0 {
                next = 0;
                continue;
            }
            if stopped.load(std::sync::atomic::Ordering::Acquire) {
                return Ok(());
            }
            guard = changed.wait(guard).map_err(|_| poisoned())?;
            continue;
        };
        next = (index + 1) % count;
        let write = slot
            .posted
            .as_ref()
            .ok_or_else(|| invalid("missing controller write"))?;
        let (addr, mut payload, len) = (write.addr, write.bytes, write.len);
        let mut controller = slot
            .device
            .take()
            .ok_or_else(|| invalid("missing controller"))?;
        drop(guard);
        let bytes = payload
            .get_mut(..len)
            .ok_or_else(|| invalid("MMIO width"))?;
        controller.access(addr, bytes, true, mem)?;
        guard = bus.lock().map_err(|_| poisoned())?;
        let before = guard.sources();
        let slot = guard
            .storage
            .get_mut(index)
            .ok_or_else(|| invalid("missing controller slot"))?;
        slot.device = Some(controller);
        slot.posted = None;
        let after = guard.sources();
        if (before == 0) != (after == 0) {
            irq(guard.irq())?;
        } else if reedge(before, after) {
            irq([u32::from(IRQ), 0])?;
            irq(guard.irq())?;
        }
        changed.notify_all();
    }
}

impl Interface {
    fn boot_order(self, secondary: bool) -> &'static crate::firmware::BootOrder {
        use crate::firmware::{AHCI_PRIMARY, AHCI_SECONDARY, NVME_PRIMARY, NVME_SECONDARY};
        match (self, secondary) {
            (Self::Nvme, false) => NVME_PRIMARY,
            (Self::Nvme, true) => NVME_SECONDARY,
            (Self::Ahci, false) => AHCI_PRIMARY,
            (Self::Ahci, true) => AHCI_SECONDARY,
        }
    }
}

impl Bus {
    #[cfg(test)]
    pub(super) fn new(
        primary: Option<Medium>,
        companion: Option<Companion>,
        nic: Option<network::Nic>,
    ) -> io::Result<Self> {
        Self::with_storage(primary, companion, nic, None, 256 << 20)
    }

    /// A SATA optical medium sits on an AHCI adapter in the primary slot.
    /// With `storage`, the installer target and a raw disk ahead of it are
    /// NVMe or AHCI controllers in their PCI slots. Memory BARs below
    /// `low_end`, the end of low guest RAM, are ignored.
    pub(super) fn with_storage(
        mut primary: Option<Medium>,
        companion: Option<Companion>,
        nic: Option<network::Nic>,
        storage: Option<Interface>,
        low_end: usize,
    ) -> io::Result<Self> {
        let mut boot_order = None;
        let installing = matches!(companion, Some(Companion::InstallTarget(_)));
        let mut secondary = match companion {
            Some(Companion::Seed(path)) if matches!(primary, Some(Medium::Disk(_))) => {
                let mut disk = Block::open(Path::new(&path), false)?;
                disk.set_seed_id();
                Some(disk)
            }
            Some(Companion::Seed(_)) => return Err(invalid("--seed-ro needs a primary disk")),
            Some(Companion::InstallTarget(target)) => match primary {
                None => {
                    boot_order = Some(crate::firmware::PRIMARY_DISK);
                    primary = Some(Medium::Disk(target));
                    None
                }
                Some(Medium::Disk(_)) => {
                    boot_order = Some(crate::firmware::SECONDARY_DISK);
                    Some(target)
                }
                Some(Medium::InstallSource(_)) => {
                    boot_order = Some(crate::firmware::PRIMARY_DISK);
                    Some(target)
                }
                Some(Medium::Optical(_)) => {
                    boot_order = Some(crate::firmware::OPTICAL);
                    Some(target)
                }
                Some(Medium::SataOptical(_)) => {
                    boot_order = Some(crate::firmware::SATA_OPTICAL);
                    Some(target)
                }
                Some(Medium::Usb(_)) => {
                    boot_order = Some(crate::firmware::USB);
                    Some(target)
                }
            },
            None if matches!(primary, Some(Medium::InstallSource(_))) => {
                return Err(invalid("--install-source-ro requires an installer target"));
            }
            None => None,
        };
        let mut controllers = [None, None];
        let [first, second] = &mut controllers;
        if let Some(Medium::SataOptical(drive)) =
            primary.take_if(|m| matches!(m, Medium::SataOptical(_)))
        {
            *first = Some(Storage::Ahci(crate::ahci::Controller::optical(
                drive,
                low_end,
                0xe000_c000,
            )));
        }
        let usb = match primary.take_if(|m| matches!(m, Medium::Usb(_))) {
            Some(Medium::Usb(disk)) => Some(crate::xhci::Controller::new(
                crate::usb_storage::Storage::new(disk),
                low_end,
                USB_BAR,
            )),
            _ => None,
        };
        if let Some(interface) = storage {
            if !installing {
                return Err(invalid("--install-bus requires an installer target"));
            }
            if let Some(Medium::Disk(disk)) = primary.take_if(|m| matches!(m, Medium::Disk(_))) {
                *first = Some(Storage::new(interface, disk, low_end, 0));
                if boot_order == Some(crate::firmware::PRIMARY_DISK) {
                    boot_order = Some(interface.boot_order(false));
                }
            }
            if let Some(target) = secondary.take() {
                *second = Some(Storage::new(interface, target, low_end, 1));
                if boot_order == Some(crate::firmware::SECONDARY_DISK) {
                    boot_order = Some(interface.boot_order(true));
                }
            }
        }
        let [first, second] = controllers;
        Ok(Self {
            storage: [first, second, usb.map(Storage::Usb), None, None].map(|device| {
                ControllerSlot {
                    device,
                    posted: None,
                }
            }),
            sound: [None, None],
            pointer: None,
            vm_port: None,
            port_slot: None,
            address: 0,
            firmware: false,
            boot_order,
            incoming: [0; network::MAX_PACKET],
            pending: 0,
            next_disk: 0,
            slots: [
                primary.and_then(|medium| {
                    Some(Device::new(
                        match medium {
                            Medium::Disk(b) | Medium::InstallSource(b) => Backend::Disk(b),
                            Medium::Optical(d) => Backend::Optical(d),
                            Medium::Usb(_) | Medium::SataOptical(_) => return None,
                        },
                        0xc001,
                    ))
                }),
                secondary.map(|b| Device::new(Backend::Disk(b), 0xc041)),
                nic.map(|n| Device::new(Backend::Network(n), 0xc081)),
            ],
        })
    }

    /// A virtio disk after the others, in the slot a network device takes.
    pub(super) fn data_disk(&mut self, mut disk: Block) -> io::Result<()> {
        match self.slots.last_mut() {
            Some(slot @ None) => {
                disk.set_data_id();
                *slot = Some(Device::new(Backend::Disk(disk), 0xc081));
                Ok(())
            }
            _ => Err(invalid("--data-disk-rw does not go with --net")),
        }
    }

    /// A writable SATA disk behind its own AHCI adapter, beside whatever
    /// else the machine has: the first of the two free places.
    pub(super) fn sata_disk(&mut self, mut disk: Block, low_end: usize) -> io::Result<()> {
        let ids: [&'static [u8; 20]; 2] = [b"td-vmm-sata000000001", b"td-vmm-sata000000002"];
        for ((number, slot), id) in (0..).zip(self.storage.iter_mut().skip(SATA_SLOT)).zip(ids) {
            if slot.device.is_none() {
                disk.set_id(id);
                slot.device = Some(Storage::Ahci(crate::ahci::Controller::new(
                    disk,
                    low_end,
                    SATA_BAR + number * 0x1000,
                )));
                return Ok(());
            }
        }
        Err(invalid("--sata-disk-rw attaches at most two disks"))
    }

    /// Give every NVMe and SATA disk this made-up health.
    pub(super) fn disk_health(&mut self, health: Health) -> io::Result<()> {
        let mut any = false;
        for slot in &mut self.storage {
            any |= match &mut slot.device {
                Some(Storage::Nvme(disk)) => {
                    disk.set_health(health);
                    true
                }
                Some(Storage::Ahci(disk)) => disk.set_health(health),
                _ => false,
            };
        }
        any.then_some(())
            .ok_or_else(|| invalid("--disk-health needs an NVMe or SATA disk"))
    }

    /// A writable USB stick beside the other media, which `plug_stick` pulls
    /// and puts back.
    pub(super) fn usb_stick(&mut self, disk: Block, low_end: usize) -> io::Result<()> {
        match self.storage.get_mut(USB_SLOT) {
            Some(slot) if slot.device.is_none() => {
                slot.device = Some(Storage::Usb(crate::xhci::Controller::new(
                    crate::usb_storage::Storage::new(disk),
                    low_end,
                    USB_BAR,
                )));
                Ok(())
            }
            _ => Err(invalid("--usb-stick does not go with --usb-ro")),
        }
    }

    /// Pull the stick or put it back; false while the worker holds its
    /// controller, when the caller waits and asks again.
    pub(super) fn plug_stick(&mut self, present: bool, mem: &File) -> io::Result<bool> {
        match self.storage.get_mut(USB_SLOT) {
            Some(ControllerSlot {
                device: Some(Storage::Usb(controller)),
                posted: None,
            }) => controller.plug(present, mem).map(|()| true),
            _ => Ok(false),
        }
    }

    pub(super) fn display_config(&self, port: u16) -> Option<usize> {
        ((0xcfc..=0xcff).contains(&port) && self.address & 0x80ffff00 == 0x80002800)
            .then(|| ((self.address & 0xfc) + u32::from(port - 0xcfc)) as usize)
    }

    pub(super) fn enable_firmware_chipset(&mut self) {
        self.firmware = true;
    }

    /// The user network router's end of the wire and what it may reach.
    pub(super) fn router(
        &mut self,
    ) -> Option<(std::os::unix::net::UnixDatagram, crate::user_net::Egress)> {
        for device in self.slots.iter_mut().flatten() {
            if let Backend::Network(nic) = &mut device.backend {
                return nic.router();
            }
        }
        None
    }

    pub(super) fn receiver(&self) -> io::Result<Option<std::os::unix::net::UnixDatagram>> {
        for device in self.slots.iter().flatten() {
            if let Backend::Network(nic) = &device.backend {
                return nic.receiver();
            }
        }
        Ok(None)
    }

    pub(super) fn sound_deadline(&self) -> Option<std::time::Instant> {
        self.sound
            .iter()
            .flatten()
            .filter_map(|s| s.deadline())
            .min()
    }

    pub(super) fn pending(&self) -> bool {
        self.pending != 0
    }

    /// Whether a disk queue waits for the storage worker.
    pub(super) fn disk_kicked(&self) -> bool {
        self.slots.iter().flatten().any(|d| d.kicked && !d.busy)
    }

    /// The block and virtio-scsi request queues share a worker.
    pub(super) fn has_virtio_disk(&self) -> bool {
        self.slots
            .iter()
            .flatten()
            .any(|d| matches!(d.backend, Backend::Disk(_) | Backend::Optical(_)))
    }

    /// The next notified disk queue, taken for the storage worker, searched
    /// from the slot after the last one taken.
    pub(super) fn take_disk_work(&mut self) -> io::Result<Option<DiskWork>> {
        let count = self.slots.len();
        for step in 0..count {
            let slot = (self.next_disk + step) % count;
            if let Some(Some(device)) = self.slots.get_mut(slot) {
                if let Some(work) = device.take_disk(slot)? {
                    self.next_disk = (slot + 1) % count;
                    return Ok(Some(work));
                }
            }
        }
        Ok(None)
    }

    /// The storage worker's queue back in its device.
    pub(super) fn finish_disk_work(&mut self, work: &DiskWork, interrupt: bool) {
        if let Some(Some(device)) = self.slots.get_mut(work.slot) {
            device.finish_disk(work, interrupt);
        }
    }

    /// Whether this port access must wait for the storage worker: a write
    /// that resets a disk the worker is serving or moves its queue, which
    /// would leave the worker's ring and cursor stale, or a PCI command
    /// write that could clear its bus mastering or I/O decode, after which
    /// the guest expects no more DMA from it.
    pub(super) fn waits_for_storage(&self, port: u16, read: bool) -> bool {
        if (0xcfc..=0xcff).contains(&port)
            && self
                .controller_index()
                .and_then(|i| self.storage.get(i))
                .is_some_and(|slot| slot.posted.is_some())
        {
            return true;
        }
        if read {
            return false;
        }
        if (0xcfc..=0xcff).contains(&port) {
            let offset = (self.address & 0xfc) + u32::from(port - 0xcfc);
            let first = if self.firmware { 2 } else { 1 };
            let slot = match self.address & 0x80ffff00 {
                slot @ (0x80000800 | 0x80001000 | 0x80001800 | 0x80002000) => {
                    (((slot >> 11) & 0x1f) as usize).checked_sub(first)
                }
                _ => None,
            };
            return matches!(offset, 4..=5)
                && slot
                    .and_then(|index| self.slots.get(index))
                    .is_some_and(|d| d.as_ref().is_some_and(|d| d.busy));
        }
        self.slots.iter().flatten().any(|d| {
            let base = d.bar & !u32::from(BAR_SIZE - 1);
            d.busy
                && d.command & 1 != 0
                && u32::from(port)
                    .checked_sub(base)
                    .is_some_and(|offset| matches!(offset, 8..=11 | 18))
        })
    }

    // A receive thread can wake a halted vCPU. It never touches the
    // network's descriptor rings: the vCPU thread does, when it exits to
    // inspect the interrupt. The pointer, sound, VM port and storage
    // workers serve their own devices' rings.
    pub(super) fn stage(&mut self, frame: &[u8]) {
        let Some(Some(device)) = self.slots.last() else {
            return;
        };
        let Backend::Network(nic) = &device.backend else {
            return;
        };
        if device.status & 0xc4 != 4 || device.command & 4 == 0 || !nic.accepts(frame) {
            return;
        }
        if let Some(dst) = self
            .incoming
            .get_mut(network::HEADER..)
            .and_then(|b| b.get_mut(..frame.len()))
        {
            dst.copy_from_slice(frame);
            self.pending = network::HEADER + frame.len();
        }
    }

    fn deliver(&mut self, mem: &Ram) -> io::Result<()> {
        let len = std::mem::take(&mut self.pending);
        if len != 0 {
            let Some(Some(device)) = self.slots.last_mut() else {
                return Ok(());
            };
            let packet = self
                .incoming
                .get(..len)
                .ok_or_else(|| invalid("incoming frame size"))?;
            let [rx, _, _] = &mut device.queues;
            device.irq |= rx.drain(mem, 1, |chain| network::receive(mem, chain, packet))?;
        }
        Ok(())
    }

    pub(super) fn sound_access(
        &mut self,
        addr: u64,
        data: &mut [u8],
        write: bool,
        mem: &Ram,
    ) -> io::Result<()> {
        let [primary, secondary] = &mut self.sound;
        if let Some(card) = primary {
            card.access(addr, data, write, mem)?;
        }
        if self
            .port_slot
            .as_ref()
            .is_none_or(|p| p.forwards(addr, data.len()))
        {
            if let Some(card) = secondary {
                card.access(addr, data, write, mem)?;
            }
        }
        Ok(())
    }

    pub(super) fn has_controllers(&self) -> bool {
        self.storage
            .iter()
            .any(|s| s.device.is_some() || s.posted.is_some())
    }

    fn controller_index(&self) -> Option<usize> {
        let first = if self.firmware { 2 } else { 1 };
        match self.address & 0x80ffff00 {
            0x80004800 => Some(USB_SLOT),
            0x80005800 => Some(SATA_SLOT),
            0x80006000 => Some(SATA_SLOT + 1),
            slot @ (0x80000800 | 0x80001000 | 0x80001800) => (((slot >> 11) & 0x1f) as usize)
                .checked_sub(first)
                .filter(|i| *i < 2),
            _ => None,
        }
    }

    pub(super) fn waits_for_mmio(&self, addr: u64) -> bool {
        self.storage.iter().any(|slot| {
            slot.posted
                .as_ref()
                .is_some_and(|w| w.window.contains(&addr))
        })
    }

    pub(super) fn storage_access(
        &mut self,
        addr: u64,
        data: &mut [u8],
        write: bool,
        mem: &Ram,
    ) -> io::Result<bool> {
        if self.waits_for_mmio(addr) {
            return Err(invalid("pending storage controller access"));
        }
        let mut posted = false;
        for slot in &mut self.storage {
            let Some(controller) = &mut slot.device else {
                continue;
            };
            let Some(window) = controller.window().filter(|w| w.contains(&addr)) else {
                continue;
            };
            if write && controller.defer_write((addr - window.start) as usize, data)? {
                let mut bytes = [0; 8];
                store(&mut bytes, 0, data)?;
                slot.posted = Some(Posted {
                    window,
                    interrupt: controller.interrupt(),
                    addr,
                    bytes,
                    len: data.len(),
                });
                posted = true;
            } else {
                controller.access(addr, data, write, mem)?;
            }
        }
        Ok(posted)
    }

    pub(super) fn slot_irq(&self) -> [u32; 2] {
        [
            crate::pcie::IRQ,
            u32::from(self.port_slot.as_ref().is_some_and(|port| port.interrupt())),
        ]
    }

    pub(super) fn irq(&self) -> [u32; 2] {
        [u32::from(IRQ), u32::from(self.sources() != 0)]
    }

    /// The functions asserting the shared line, one bit each: the line is
    /// high exactly while any is set.
    pub(super) fn sources(&self) -> u64 {
        let mut bits = 0;
        let mut next = 1;
        let mut source = |on: bool| {
            if on {
                bits |= next;
            }
            next <<= 1;
        };
        // Every slot, sound card and controller has its bit whether present
        // or not, so a source's bit never moves between two samples.
        for d in &self.slots {
            source(d.as_ref().is_some_and(|d| {
                d.command & 0x400 == 0
                    && (d.irq || (matches!(d.backend, Backend::Network(_)) && self.pending()))
            }));
        }
        source(self.pointer.as_ref().is_some_and(|p| p.interrupt()));
        for s in &self.sound {
            source(s.as_ref().is_some_and(|s| s.interrupt()));
        }
        for c in &self.storage {
            source(c.interrupt());
        }
        source(self.vm_port.as_ref().is_some_and(|p| p.interrupt()));
        bits
    }

    pub(super) fn port(
        &mut self,
        port: u16,
        word: &mut [u8],
        read: bool,
        mem: &Ram,
    ) -> io::Result<()> {
        self.deliver(mem)?;
        if self.slots.iter().all(Option::is_none)
            && self.sound.iter().all(Option::is_none)
            && self.pointer.is_none()
            && self.vm_port.is_none()
            && !self.has_controllers()
        {
            return Ok(());
        }
        if port == 0xcf8 && word.len() == 4 {
            if read {
                word.copy_from_slice(&self.address.to_le_bytes());
            } else {
                self.address = value(word)?;
            }
        } else if (0xcfc..=0xcff).contains(&port) {
            let offset = ((self.address & 0xfc) + u32::from(port - 0xcfc)) as usize;
            if let Some(slot) = self
                .controller_index()
                .and_then(|i| self.storage.get_mut(i))
            {
                if slot.posted.is_some() {
                    return Err(invalid("pending storage controller config access"));
                }
                if let Some(controller) = slot.device.as_mut() {
                    return controller.config(offset, word, read);
                }
            }
            match self.address & 0x80ffff00 {
                0x80000000 if read => {
                    let mut config = [0; 256];
                    store(&mut config, 0, &0x12378086u32.to_le_bytes())?;
                    store(&mut config, 8, &0x06000000u32.to_le_bytes())?;
                    read_config(&config, offset, word);
                }
                function @ (0x80000800 | 0x80000b00) if self.firmware && read => {
                    let config = crate::firmware::bridge_config(function == 0x80000b00);
                    read_config(&config, offset, word);
                }
                slot @ (0x80000800 | 0x80001000 | 0x80001800 | 0x80002000) => {
                    let first = if self.firmware { 2 } else { 1 };
                    let Some(index) = (((slot >> 11) & 0x1f) as usize).checked_sub(first) else {
                        return Ok(());
                    };
                    if let Some(Some(device)) = self.slots.get_mut(index) {
                        device.config(offset, word, read)?;
                    }
                }
                0x80005000 => {
                    if let Some(port) = &mut self.vm_port {
                        port.config(offset, word, read, mem)?;
                    }
                }
                0x80004000 => {
                    if let Some(pointer) = &mut self.pointer {
                        pointer.config(offset, word, read, mem)?;
                    }
                }
                0x80003800 if self.port_slot.is_some() => {
                    if let Some(port) = &mut self.port_slot {
                        let active = port.active();
                        port.config(offset, word, read)?;
                        if active && !port.active() {
                            if let Some(Some(sound)) = self.sound.get_mut(1) {
                                sound.detach();
                            }
                        }
                    }
                }
                function
                    if self
                        .port_slot
                        .as_ref()
                        .is_some_and(|port| port.downstream(function)) =>
                {
                    if let Some(Some(sound)) = self.sound.get_mut(1) {
                        sound.config(offset, word, read, mem)?;
                    }
                }
                slot @ (0x80003000 | 0x80003800) => {
                    let index = usize::from(slot == 0x80003800);
                    if let Some(Some(sound)) = self.sound.get_mut(index) {
                        sound.config(offset, word, read, mem)?;
                    }
                }
                _ => {}
            }
        } else {
            for device in self
                .slots
                .iter_mut()
                .flatten()
                .filter(|d| d.command & 1 != 0)
            {
                let base = device.bar & !u32::from(BAR_SIZE - 1);
                if let Some(offset) = u32::from(port)
                    .checked_sub(base)
                    .filter(|n| *n < u32::from(BAR_SIZE))
                {
                    device.register(offset as usize, word, read, mem)?;
                    break;
                }
            }
        }
        Ok(())
    }
}

fn read_config(config: &[u8], offset: usize, word: &mut [u8]) {
    if let Some(part) = config.get(offset..).and_then(|b| b.get(..word.len())) {
        word.copy_from_slice(part);
    }
}

impl Device {
    fn new(backend: Backend, bar: u32) -> Self {
        Self {
            backend,
            command: 0,
            bar,
            queue_select: 0,
            queues: [Queue::default(); 3],
            negotiated: 0,
            status: 0,
            irq: false,
            kicked: false,
            busy: false,
        }
    }

    /// The disk queue for the storage worker, once notified and not
    /// already being served.
    fn take_disk(&mut self, slot: usize) -> io::Result<Option<DiskWork>> {
        if !self.kicked || self.busy {
            return Ok(None);
        }
        self.kicked = false;
        // Only a driver that is ready and lets the device master the bus
        // gets DMA; a notify left from before either was withdrawn is
        // dropped.
        if self.status & 0xc4 != 4 || self.command & 4 == 0 {
            return Ok(None);
        }
        let Some(queue) = self
            .queues
            .get(self.request_index())
            .copied()
            .filter(|q| q.pfn != 0)
        else {
            return Ok(None);
        };
        let work = DiskWork {
            slot,
            queue,
            negotiated: self.negotiated,
            medium: match &self.backend {
                Backend::Disk(disk) => QueueMedium::Disk(disk.duplicate()?),
                Backend::Optical(drive) => QueueMedium::Optical(drive.duplicate()?),
                Backend::Network(_) => return Ok(None),
            },
        };
        self.busy = true;
        Ok(Some(work))
    }

    fn request_index(&self) -> usize {
        if matches!(self.backend, Backend::Optical(_)) {
            2
        } else {
            0
        }
    }

    /// The worker's cursor back in the queue, and its interrupt raised.
    fn finish_disk(&mut self, work: &DiskWork, interrupt: bool) {
        self.busy = false;
        let index = self.request_index();
        if let Some(queue) = self.queues.get_mut(index) {
            queue.cursor = work.queue.cursor;
        }
        self.irq |= interrupt;
    }

    fn config(&mut self, offset: usize, word: &mut [u8], read: bool) -> io::Result<()> {
        if !read {
            match (offset, word.len()) {
                (4, 2 | 4) => self.command = (value(word)? as u16) & 0x405,
                (0x10, 4) => self.bar = (value(word)? & !u32::from(BAR_SIZE - 1)) | 1,
                _ => {}
            }
            return Ok(());
        }
        let mut config = [0; 256];
        let (device, class, subsystem): (u32, u32, u32) = match self.backend {
            Backend::Disk(_) => (0x10011af4, 0x01000000, 0x00021af4),
            Backend::Optical(_) => (0x10041af4, 0x01000000, 0x00081af4),
            Backend::Network(_) => (0x10001af4, 0x02000000, 0x00011af4),
        };
        store(&mut config, 0, &device.to_le_bytes())?;
        store(&mut config, 4, &self.command.to_le_bytes())?;
        store(&mut config, 8, &class.to_le_bytes())?;
        store(&mut config, 0x10, &self.bar.to_le_bytes())?;
        store(&mut config, 0x2c, &subsystem.to_le_bytes())?;
        store(&mut config, 0x3c, &[IRQ, 1])?;
        read_config(&config, offset, word);
        Ok(())
    }

    fn register(
        &mut self,
        offset: usize,
        word: &mut [u8],
        read: bool,
        mem: &Ram,
    ) -> io::Result<()> {
        let (features, count) = match &self.backend {
            Backend::Disk(disk) => (disk.features(), 1),
            Backend::Optical(_) => (0, 3),
            Backend::Network(_) => (1 << 5, 2), // VIRTIO_NET_F_MAC
        };
        let queues = self
            .queues
            .get_mut(..count)
            .ok_or_else(|| invalid("invalid queue count"))?;
        if read {
            let mut regs = [0; 64];
            store(&mut regs, 0, &features.to_le_bytes())?;
            store(&mut regs, 4, &self.negotiated.to_le_bytes())?;
            if let Some(queue) = queues.get(usize::from(self.queue_select)) {
                store(&mut regs, 8, &queue.pfn.to_le_bytes())?;
                store(&mut regs, 12, &QUEUE.to_le_bytes())?;
            }
            store(&mut regs, 14, &self.queue_select.to_le_bytes())?;
            store(&mut regs, 18, &[self.status, u8::from(self.irq)])?;
            match &self.backend {
                Backend::Optical(_) => {
                    for (offset, value) in [
                        (20, 1u32),
                        (24, u32::from(QUEUE) - 2),
                        (28, crate::optical::MAX_SECTORS),
                        (32, 1),
                        (36, 16),
                        (40, 96),
                        (44, 32),
                    ] {
                        store(&mut regs, offset, &value.to_le_bytes())?;
                    }
                }
                Backend::Disk(disk) => {
                    store(&mut regs, 20, &disk.sectors().to_le_bytes())?;
                    store(&mut regs, 40, &disk.sector_size().to_le_bytes())?;
                }
                Backend::Network(nic) => store(&mut regs, 20, nic.mac())?,
            }
            if let Some(b) = regs.get(offset..).and_then(|s| s.get(..word.len())) {
                word.copy_from_slice(b);
            }
            if (offset..offset + word.len()).contains(&19) {
                self.irq = false;
            }
        } else {
            match (offset, word.len()) {
                (4, 4) => self.negotiated = value(word)? & features,
                (8, 4) => {
                    if let Some(q) = queues.get_mut(usize::from(self.queue_select)) {
                        *q = Queue {
                            pfn: value(word)?,
                            ..Queue::default()
                        };
                    }
                }
                (14, 2) => self.queue_select = value(word)? as u16,
                (16, 2) if self.status & 0xc4 == 4 && self.command & 4 != 0 => {
                    self.notify(value(word)?, mem)?;
                }
                (18, 1) => {
                    self.status = value(word)? as u8;
                    if self.status == 0 {
                        self.negotiated = 0;
                        self.irq = false;
                        self.kicked = false;
                        self.queues = [Queue::default(); 3];
                        self.queue_select = 0;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn notify(&mut self, index: u32, mem: &Ram) -> io::Result<()> {
        let [rx, tx, _] = &mut self.queues;
        match (&self.backend, index) {
            (Backend::Optical(_), 0) => {
                self.irq |= rx.drain(mem, QUEUE, |chain| {
                    crate::optical::Drive::control(mem, chain)
                })?;
            }
            (Backend::Optical(_), 2) | (Backend::Disk(_), 0) => self.kicked = true,
            (Backend::Network(nic), 1) => {
                let mut frame = [0; network::MAX_PACKET];
                let mut reply = [0; network::MAX_PACKET];
                let mut received = false;
                let sent = tx.drain(mem, QUEUE, |chain| {
                    if let Some(answer) =
                        network::transmit(nic, mem, chain, &mut frame, &mut reply)?
                    {
                        received |=
                            rx.drain(mem, 1, |chain| network::receive(mem, chain, answer))?;
                    }
                    Ok(0)
                })?;
                self.irq |= sent || received;
            }
            _ => {}
        }
        Ok(())
    }
}
impl Queue {
    fn drain(
        &mut self,
        mem: &Ram,
        limit: u16,
        service: impl FnMut(&[Descriptor]) -> io::Result<u32>,
    ) -> io::Result<bool> {
        if self.pfn == 0 {
            return Ok(false);
        }

        let table = u64::from(self.pfn) << 12;
        let avail = table + u64::from(QUEUE) * 16;
        let used = (avail + 6 + u64::from(QUEUE) * 2 + 4095) & !4095;
        self.cursor.drain(
            mem,
            Ring {
                table,
                avail,
                used,
                size: QUEUE,
            },
            limit,
            service,
        )
    }
}

#[derive(Clone, Copy)]
pub(super) struct Ring {
    pub(super) table: u64,
    pub(super) avail: u64,
    pub(super) used: u64,
    pub(super) size: u16,
}

impl Cursor {
    pub(super) fn drain(
        &mut self,
        mem: &Ram,
        ring: Ring,
        limit: u16,
        service: impl FnMut(&[Descriptor]) -> io::Result<u32>,
    ) -> io::Result<bool> {
        Ok(self
            .drain_batch(mem, ring, 0, limit, service)?
            .unwrap_or(false))
    }

    pub(super) fn drain_batch(
        &mut self,
        mem: &Ram,
        ring: Ring,
        min: u16,
        limit: u16,
        mut service: impl FnMut(&[Descriptor]) -> io::Result<u32>,
    ) -> io::Result<Option<bool>> {
        let Ring {
            table,
            avail,
            used,
            size,
        } = ring;
        if size == 0 || !size.is_power_of_two() || size > QUEUE {
            return Err(invalid("invalid virtio queue size"));
        }
        let ram_size = mem.metadata()?.len();
        checked(ram_size, table, usize::from(size) * 16)?;
        checked(ram_size, avail, 6 + usize::from(size) * 2)?;
        checked(ram_size, used, 6 + usize::from(size) * 8)?;
        // Both before any request is served: a ring td-vmm cannot publish
        // to serves none.
        let posted = mem.index(avail + 2)?;
        let published = mem.index(used + 2)?;
        let end = posted.load(Ordering::Acquire);
        let waiting = end.wrapping_sub(self.avail);
        if waiting > size {
            return Err(invalid("virtio queue overrun"));
        }
        let count = waiting.min(limit);
        if count < min {
            return Ok(None);
        }
        for _ in 0..count {
            let head =
                u16::from_le_bytes(read_at(mem, avail + 4 + u64::from(self.avail % size) * 2)?);
            let mut chain = [Descriptor::default(); QUEUE as usize];
            let mut index = head;
            let mut n = 0usize;
            loop {
                if index >= size || n >= usize::from(size) {
                    return Err(invalid("virtio descriptor index outside queue"));
                }
                let raw: [u8; 16] = read_at(mem, table + u64::from(index) * 16)?;
                let desc = Descriptor {
                    addr: u64::from_le_bytes(part(&raw, 0)?),
                    len: u32::from_le_bytes(part(&raw, 8)?),
                    flags: u16::from_le_bytes(part(&raw, 12)?),
                };
                checked(ram_size, desc.addr, desc.len as usize)?;
                if desc.flags & !3 != 0 {
                    return Err(invalid("unnegotiated descriptor flag"));
                }
                *chain
                    .get_mut(n)
                    .ok_or_else(|| invalid("virtio descriptor chain too long"))? = desc;
                n += 1;
                if desc.flags & 1 == 0 {
                    break;
                }
                index = u16::from_le_bytes(part(&raw, 14)?);
            }
            let chain = chain
                .get(..n)
                .ok_or_else(|| invalid("invalid chain size"))?;
            let len = service(chain)?;
            let item = used + 4 + u64::from(self.used % size) * 8;

            mem.write_all_at(&u32::from(head).to_le_bytes(), item)?;
            mem.write_all_at(&len.to_le_bytes(), item + 4)?;
            self.avail = self.avail.wrapping_add(1);
            self.used = self.used.wrapping_add(1);
            published.store(self.used, Ordering::Release);
        }
        if count == 0 {
            return Ok(Some(false));
        }
        // A running driver can unmask interrupts and recheck used.idx while
        // the audio clock is servicing its request.
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        Ok(Some(u16::from_le_bytes(read_at(mem, avail)?) & 1 == 0))
    }
}
#[derive(Clone, Copy, Default)]
pub(super) struct Descriptor {
    pub(super) addr: u64,
    pub(super) len: u32,
    pub(super) flags: u16,
}

/// Whether a guest access that took the shared line's sources from `before`
/// to `after` needs the line lowered and raised again. Without firmware to
/// program the ELCR, a guest on the 8259 sees IRQ 11 edge-triggered: once
/// it acknowledges one function while another still holds the line, no
/// further edge comes and the other function's interrupt is lost for good.
pub(super) fn reedge(before: u64, after: u64) -> bool {
    after != 0 && before & !after != 0
}

pub(super) fn checked(ram_size: u64, addr: u64, n: usize) -> io::Result<()> {
    if addr.checked_add(n as u64).is_none_or(|end| {
        end > ram_size
            || (end > crate::boot::LOW_LIMIT as u64 && addr < crate::boot::HIGH_BASE as u64)
    }) {
        Err(invalid("virtio address outside guest RAM"))
    } else {
        Ok(())
    }
}
pub(super) fn read_at<const N: usize>(mem: &File, addr: u64) -> io::Result<[u8; N]> {
    let mut b = [0; N];
    mem.read_exact_at(&mut b, addr)?;
    Ok(b)
}
/// Write a 16-byte ring entry that a polling guest takes once the low bit
/// of its byte `owner` changes. The kernel may copy one call's bytes singly
/// and in any order, so the entry goes first with that bit as the last lap
/// left it, then the byte alone: x86-64 keeps the two calls' stores in order.
pub(super) fn publish(
    mem: &impl FileExt,
    at: u64,
    mut entry: [u8; 16],
    owner: usize,
) -> io::Result<()> {
    let byte = entry
        .get_mut(owner)
        .ok_or_else(|| invalid("ring entry owner byte"))?;
    let given = *byte;
    *byte ^= 1;
    mem.write_all_at(&entry, at)?;
    mem.write_all_at(&[given], at + owner as u64)
}
pub(super) fn store(b: &mut [u8], start: usize, data: &[u8]) -> io::Result<()> {
    b.get_mut(start..)
        .and_then(|b| b.get_mut(..data.len()))
        .ok_or_else(|| invalid("PCI register out of range"))?
        .copy_from_slice(data);
    Ok(())
}
pub(super) fn part<const N: usize>(b: &[u8], start: usize) -> io::Result<[u8; N]> {
    b.get(start..)
        .and_then(|r| r.get(..N))
        .and_then(|r| r.try_into().ok())
        .ok_or_else(|| invalid("short device register"))
}
pub(super) fn value(b: &[u8]) -> io::Result<u32> {
    let mut v = [0; 4];
    store(&mut v, 0, b)?;
    Ok(u32::from_le_bytes(v))
}

/// Guest memory for tests of what each side sees while the other's store or
/// copy is under way. Positioned I/O promises no order inside one call, so
/// each double takes the worst one.
#[cfg(test)]
pub(super) mod torn {
    use std::{
        cell::{Cell, RefCell},
        io,
        os::unix::fs::FileExt,
    };

    /// Whether the bit that gives a 16-byte entry away is set.
    fn owned(byte: Option<&u8>) -> bool {
        byte.is_some_and(|b| b & 1 != 0)
    }

    /// Memory a guest polls while td-vmm writes it: before each call ends, the
    /// guest looks with any one of its bytes stored ahead of the others.
    pub(crate) struct Polled {
        ram: RefCell<Vec<u8>>,
        /// The address of the byte whose low bit the guest polls, and the value
        /// it waits for.
        waiting: Cell<(usize, bool)>,
        taken: RefCell<Vec<Vec<u8>>>,
    }

    impl Polled {
        pub(crate) fn new(len: usize) -> Self {
            Self {
                ram: RefCell::new(vec![0; len]),
                waiting: Cell::new((0, true)),
                taken: RefCell::default(),
            }
        }

        pub(crate) fn wait(&self, owner: u64, bit: bool) {
            self.waiting.set((owner as usize, bit));
            self.taken.borrow_mut().clear();
        }

        /// The entry the guest waited for, if every look that found it given
        /// away found it whole.
        pub(crate) fn whole(&self) -> Option<Vec<u8>> {
            self.look(&self.ram.borrow());
            let taken = self.taken.borrow();
            let last = taken.last()?;
            taken.iter().all(|t| t == last).then(|| last.clone())
        }

        fn look(&self, ram: &[u8]) {
            let (owner, bit) = self.waiting.get();
            let entry = owner & !15;
            if owned(ram.get(owner)) == bit {
                let seen = ram.get(entry..entry + 16).unwrap_or_default();
                self.taken.borrow_mut().push(seen.to_vec());
            }
        }
    }

    impl FileExt for Polled {
        fn read_at(&self, _: &mut [u8], _: u64) -> io::Result<usize> {
            Err(io::ErrorKind::Unsupported.into())
        }

        fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
            let mut ram = self.ram.borrow_mut();
            let range = offset as usize..offset as usize + buf.len();
            for (at, byte) in range.clone().zip(buf) {
                let slot = ram.get_mut(at).ok_or(io::ErrorKind::InvalidInput)?;
                let before = std::mem::replace(slot, *byte);
                self.look(&ram);
                if let Some(slot) = ram.get_mut(at) {
                    *slot = before;
                }
            }
            ram.get_mut(range)
                .ok_or(io::ErrorKind::InvalidInput)?
                .copy_from_slice(buf);
            self.look(&ram);
            Ok(buf.len())
        }
    }

    /// One entry at address zero that a guest gives away during the read
    /// numbered `during`: that read finds the new owner byte and, everywhere
    /// else, the old entry.
    pub(crate) struct Posted {
        pub(crate) old: [u8; 16],
        pub(crate) new: [u8; 16],
        pub(crate) owner: usize,
        pub(crate) during: usize,
        pub(crate) reads: Cell<usize>,
    }

    impl FileExt for Posted {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            let read = self.reads.replace(self.reads.get() + 1);
            for (at, byte) in (offset as usize..).zip(buf.iter_mut()) {
                let new = read > self.during || read == self.during && at == self.owner;
                let entry = if new { &self.new } else { &self.old };
                *byte = *entry.get(at).ok_or(io::ErrorKind::InvalidInput)?;
            }
            Ok(buf.len())
        }

        fn write_at(&self, _: &[u8], _: u64) -> io::Result<usize> {
            Err(io::ErrorKind::Unsupported.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// The disk queue's notify and the storage worker's steps, in order.
    fn serve(device: &mut Device, mem: &Ram) -> io::Result<()> {
        device.command |= 5;
        device.status = 4;
        device.notify(0, mem)?;
        let Some(mut work) = device.take_disk(0)? else {
            return Ok(());
        };
        let result = work.run(mem);
        device.finish_disk(&work, *result.as_ref().unwrap_or(&false));
        result.map(|_| ())
    }

    /// One read of the disk's only sector posted on a queue at page 1.
    fn post_read(mem: &File) -> io::Result<()> {
        let table = 4096u64;
        for (index, (addr, len, flags, next)) in [
            (0x4000u64, 16u32, 1u16, 1u16),
            (0x5000, 512, 3, 2),
            (0x4010, 1, 2, 0),
        ]
        .into_iter()
        .enumerate()
        {
            let entry = table + index as u64 * 16;
            mem.write_all_at(&addr.to_le_bytes(), entry)?;
            mem.write_all_at(&len.to_le_bytes(), entry + 8)?;
            mem.write_all_at(&flags.to_le_bytes(), entry + 12)?;
            mem.write_all_at(&next.to_le_bytes(), entry + 14)?;
        }
        mem.write_all_at(&[255], 0x4010)?;
        mem.write_all_at(&1u16.to_le_bytes(), table + u64::from(QUEUE) * 16 + 2)
    }

    #[test]
    fn optical_reads_return_the_request_cursor_and_leave_control_alone() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-optical-worker")?;
        let image = dir.path().join("iso");
        fs::write(&image, [0x53; 2048])?;
        let mem = Ram::new(65536)?;
        let drive = crate::optical::Drive::open(&image)?;
        let mut bus = Bus::new(Some(Medium::Optical(drive)), None, None)?;
        assert!(bus.has_virtio_disk());
        let device = bus.slots[0]
            .as_mut()
            .ok_or_else(|| invalid("no optical drive"))?;
        device.command = 5;
        device.status = 4;
        device.queues[2].pfn = 1;
        for (index, (addr, len, flags, next)) in [
            (0x4000u64, 51u32, 1u16, 1u16),
            (0x4100, 108, 3, 2),
            (0x5000, 2048, 2, 0),
        ]
        .into_iter()
        .enumerate()
        {
            let entry = 4096 + index as u64 * 16;
            mem.write_all_at(&addr.to_le_bytes(), entry)?;
            mem.write_all_at(&len.to_le_bytes(), entry + 8)?;
            mem.write_all_at(&flags.to_le_bytes(), entry + 12)?;
            mem.write_all_at(&next.to_le_bytes(), entry + 14)?;
        }
        mem.write_all_at(&[1, 0, 0x40, 0, 0, 0, 0, 0], 0x4000)?;
        mem.write_all_at(&[0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0], 0x4000 + 19)?;
        mem.write_all_at(&1u16.to_le_bytes(), 4096 + u64::from(QUEUE) * 16 + 2)?;
        device.notify(2, &mem)?;
        let mut work = bus.take_disk_work()?.ok_or_else(|| invalid("no work"))?;
        assert_eq!(read_at::<4>(&mem, 0x5000)?, [0; 4]);
        bus.address = 0x80000804;
        assert!(bus.waits_for_storage(0xcfc, false));
        let interrupt = work.run(&mem)?;
        bus.finish_disk_work(&work, interrupt);
        assert!(!bus.waits_for_storage(0xcfc, false));
        let device = bus.slots[0]
            .as_ref()
            .ok_or_else(|| invalid("no optical drive"))?;
        assert!(device.irq);
        assert_eq!(device.queues[0].cursor.avail, 0);
        assert_eq!(device.queues[2].cursor.avail, 1);
        assert_eq!(read_at::<2048>(&mem, 0x5000)?, [0x53; 2048]);
        Ok(())
    }

    #[test]
    fn posted_controller_writes_own_the_bytes_and_fence_only_their_device() -> io::Result<()> {
        use std::sync::{atomic::AtomicBool, Condvar, Mutex};
        let dir = td_fs::TempDir::new("td-vmm-controller-worker")?;
        let image = dir.path().join("image");
        fs::write(&image, [0; 512])?;
        let mem = Ram::new(4096)?;
        for (interface, config, addr, value, submit) in [
            (
                Some(Interface::Nvme),
                0x80000804,
                0xe0004024,
                0x30003u32,
                0xe0004014,
            ),
            (
                Some(Interface::Ahci),
                0x80000804,
                0xe000c100,
                0x4000,
                0xe000c138,
            ),
            (None, 0x80004804, 0xe0010054, 0xbeef, 0xe0012004),
        ] {
            let disk = Block::open(&image, true)?;
            let (primary, companion) = match interface {
                Some(_) => (None, Some(Companion::InstallTarget(disk))),
                None => (Some(Medium::Usb(disk)), None),
            };
            let mut bus = Bus::with_storage(primary, companion, None, interface, 256 << 20)?;
            bus.address = config;
            bus.port(0xcfc, &mut 6u16.to_le_bytes(), false, &mem)?;
            let mut data = value.to_le_bytes();
            assert!(!bus.storage_access(addr, &mut data, true, &mem)?);
            if matches!(interface, Some(Interface::Ahci)) {
                assert!(!bus.storage_access(0xe000c118, &mut 1u32.to_le_bytes(), true, &mem)?);
            }
            data = 0u32.to_le_bytes();
            assert!(bus.storage_access(submit, &mut data, true, &mem)?);
            data.fill(0xff);
            assert!(bus.port(0xcfc, &mut [0; 2], false, &mem).is_err());
            assert!(bus.waits_for_mmio(addr & !0xfff));
            assert!(!bus.waits_for_mmio(0xe0020000));
            assert!(bus.storage_access(addr, &mut data, true, &mem).is_err());
            assert!(bus.waits_for_storage(0xcfc, true));
            assert!(bus.waits_for_storage(0xcfc, false));
            assert!(!bus.waits_for_storage(0x3f8, false));
            bus.address = 0x80001004;
            assert!(!bus.waits_for_storage(0xcfc, true));
            // A stop must still drain writes whose posting the guest observed.
            let shared = Mutex::new(bus);
            serve_controllers(
                &shared,
                &Condvar::new(),
                &AtomicBool::new(true),
                &mem,
                |_| Ok(()),
            )?;
            let mut bus = shared
                .into_inner()
                .map_err(|_| invalid("bus lock poisoned"))?;
            bus.address = config;
            assert!(!bus.waits_for_storage(0xcfc, false));
            assert!(!bus.waits_for_mmio(addr));
            assert!(!bus.storage_access(addr, &mut data, false, &mem)?);
            assert_eq!(u32::from_le_bytes(data), value);
        }
        Ok(())
    }

    #[test]
    fn nvme_worker_publishes_both_completions_and_acknowledges_before_eoi() -> io::Result<()> {
        use std::sync::{atomic::AtomicBool, Condvar, Mutex};
        let dir = td_fs::TempDir::new("td-vmm-worker-irq")?;
        let mem = Ram::new(65536)?;
        let disk = |name: &str| -> io::Result<Block> {
            let image = dir.join(name);
            fs::write(&image, [0; 512])?;
            Block::open(&image, true)
        };
        let mut bus = Bus::with_storage(
            Some(Medium::Disk(disk("first")?)),
            Some(Companion::InstallTarget(disk("second")?)),
            None,
            Some(Interface::Nvme),
            256 << 20,
        )?;
        bus.enable_firmware_chipset();
        let controllers = [
            (0x80001004, 0xe0004000u64, 0x1000u32),
            (0x80001804, 0xe0008000, 0x3000),
        ];
        let drain = |bus: Bus| -> io::Result<(Bus, Vec<[u32; 2]>)> {
            let shared = Mutex::new(bus);
            let changed = Condvar::new();
            let mut levels = Vec::new();
            std::thread::scope(|scope| -> io::Result<()> {
                let guard = shared.lock().map_err(|_| invalid("bus poisoned"))?;
                let worker = scope.spawn(|| {
                    serve_controllers(&shared, &changed, &AtomicBool::new(true), &mem, |irq| {
                        levels.push(irq);
                        Ok(())
                    })
                });
                let guard = wait_for_storage(guard, &changed, 0xcfc, true)?;
                assert!(!guard.waits_for_mmio(0xe0008000));
                drop(guard);
                worker
                    .join()
                    .map_err(|_| invalid("controller worker panicked"))?
            })?;
            Ok((
                shared.into_inner().map_err(|_| invalid("bus poisoned"))?,
                levels,
            ))
        };
        for (config, bar, sq) in controllers {
            bus.address = config;
            bus.port(0xcfc, &mut 6u16.to_le_bytes(), false, &mem)?;
            for (offset, value) in [
                (0x24, 0x10001),
                (0x28, sq),
                (0x30, sq + 4096),
                (0x14, 1 | 6 << 16 | 4 << 20),
            ] {
                assert_eq!(
                    bus.storage_access(bar + offset, &mut value.to_le_bytes(), true, &mem)?,
                    offset == 0x14
                );
            }
            assert!(bus.waits_for_storage(0xcfc, true));
        }
        let (mut bus, levels) = drain(bus)?;
        assert!(levels.is_empty());
        for (_, bar, sq) in controllers {
            mem.write_all_at(&(8 | sq << 16).to_le_bytes(), u64::from(sq))?;
            let mut bytes = 1u32.to_le_bytes();
            assert!(bus.storage_access(bar + 0x1000, &mut bytes, true, &mem)?);
            bytes.fill(0);
        }
        let (mut bus, levels) = drain(bus)?;
        assert_eq!(levels, [[11, 1]]);
        for (i, (_, bar, sq)) in controllers.into_iter().enumerate() {
            assert_eq!(
                read_at::<2>(&mem, u64::from(sq) + 4096 + 12)?,
                (sq as u16).to_le_bytes()
            );
            let before = bus.sources();
            assert!(!bus.storage_access(bar + 0x1004, &mut 1u32.to_le_bytes(), true, &mem)?);
            assert_eq!(reedge(before, bus.sources()), i == 0);
        }
        assert_eq!(bus.irq(), [11, 0]);
        Ok(())
    }

    /// A disk notify on the vCPU thread does no I/O: it only marks the
    /// queue for the storage worker, which takes it once, serves it with
    /// its own descriptor and hands back the cursor and interrupt. A
    /// reset clears a notify the worker has not taken.
    #[test]
    fn a_disk_notify_leaves_its_requests_to_the_storage_worker() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-storage-worker")?;
        let image = dir.path().join("disk");
        fs::write(&image, [0x5a; 512])?;
        let mem = Ram::new(65536)?;
        let mut device = Device::new(Backend::Disk(Block::open(&image, true)?), 0xc001);
        device.queues[0].pfn = 1;
        device.command = 5;
        device.status = 4;
        post_read(&mem)?;
        assert!(device.take_disk(0)?.is_none(), "nothing notified");
        device.notify(0, &mem)?;
        assert!(device.kicked && !device.irq);
        assert_eq!(read_at::<1>(&mem, 0x4010)?, [255], "no I/O at the notify");
        let mut work = device.take_disk(0)?.ok_or_else(|| invalid("no work"))?;
        assert!(device.busy && !device.kicked);
        // A notify while it is served waits for the next take.
        device.notify(0, &mem)?;
        assert!(device.take_disk(0)?.is_none(), "taken twice");
        let interrupt = work.run(&mem)?;
        assert_eq!(read_at::<1>(&mem, 0x4010)?, [0]);
        assert_eq!(read_at::<4>(&mem, 0x5000)?, [0x5a; 4]);
        device.finish_disk(&work, interrupt);
        assert!(!device.busy && device.irq);
        // The cursor came back: the same request is not served again.
        let mut again = device.take_disk(0)?.ok_or_else(|| invalid("no rerun"))?;
        mem.write_all_at(&[255], 0x4010)?;
        assert!(!again.run(&mem)?);
        assert_eq!(read_at::<1>(&mem, 0x4010)?, [255]);
        device.finish_disk(&again, false);
        // A reset drops a notify not yet taken.
        device.command = 5;
        device.status = 4;
        device.notify(0, &mem)?;
        device.register(18, &mut [0], false, &mem)?;
        assert!(!device.kicked && device.take_disk(0)?.is_none());
        Ok(())
    }

    /// While the worker serves a disk, the vCPU waits before a write that
    /// resets it or moves its queue, and only then.
    #[test]
    fn a_reset_or_queue_move_waits_for_the_storage_worker() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-storage-wait")?;
        let image = dir.path().join("disk");
        fs::write(&image, [0; 512])?;
        let mut bus = Bus::new(Some(Medium::Disk(Block::open(&image, true)?)), None, None)?;
        let base = {
            let Some(Some(device)) = bus.slots.first_mut() else {
                return Err(invalid("no disk slot"));
            };
            device.command = 5;
            device.status = 4;
            device.queues[0].pfn = 1;
            device.kicked = true;
            (device.bar & !u32::from(BAR_SIZE - 1)) as u16
        };
        assert!(bus.disk_kicked());
        assert!(!bus.waits_for_storage(base + 18, false), "not yet taken");
        let work = bus.take_disk_work()?.ok_or_else(|| invalid("no work"))?;
        assert!(!bus.disk_kicked());
        for offset in [8, 18] {
            assert!(bus.waits_for_storage(base + offset, false), "{offset}");
            assert!(!bus.waits_for_storage(base + offset, true), "read {offset}");
        }
        for offset in [0, 14, 16, 19] {
            assert!(!bus.waits_for_storage(base + offset, false), "{offset}");
        }
        // The disk's PCI command register, which can clear bus mastering
        // or I/O decode, waits too; its other registers and other
        // functions do not.
        bus.address = 0x80000804;
        assert!(bus.waits_for_storage(0xcfc, false));
        assert!(bus.waits_for_storage(0xcfd, false));
        assert!(!bus.waits_for_storage(0xcfc, true));
        bus.address = 0x80000810;
        assert!(!bus.waits_for_storage(0xcfc, false), "BAR");
        bus.address = 0x80001004;
        assert!(!bus.waits_for_storage(0xcfc, false), "another slot");
        bus.address = 0x80000804;
        bus.finish_disk_work(&work, true);
        assert!(!bus.waits_for_storage(base + 18, false));
        assert!(!bus.waits_for_storage(0xcfc, false));
        assert_eq!(bus.irq()[1], 1);
        Ok(())
    }

    /// The worker takes a queue only from a driver that is ready and lets
    /// the device master the bus, dropping a notify that outlived either.
    #[test]
    fn the_storage_worker_needs_driver_ok_and_bus_mastering() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-storage-master")?;
        let image = dir.path().join("disk");
        fs::write(&image, [0; 512])?;
        let mut device = Device::new(Backend::Disk(Block::open(&image, true)?), 0xc001);
        device.queues[0].pfn = 1;
        for (command, status) in [(1, 4), (5, 0), (5, 0x84), (5, 0x44)] {
            device.command = command;
            device.status = status;
            device.kicked = true;
            assert!(device.take_disk(0)?.is_none(), "{command} {status}");
            assert!(!device.kicked && !device.busy);
        }
        device.command = 5;
        device.status = 4;
        device.kicked = true;
        assert!(device.take_disk(0)?.is_some());
        Ok(())
    }

    /// A busy disk cannot starve the other: each take starts after the
    /// slot last taken.
    #[test]
    fn the_storage_worker_takes_disks_in_turn() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-storage-turn")?;
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        let third = dir.path().join("third");
        for image in [&first, &second, &third] {
            fs::write(image, [0; 512])?;
        }
        let mut bus = Bus::new(
            Some(Medium::Disk(Block::open(&first, true)?)),
            Some(Companion::InstallTarget(Block::install_target(
                &second, true,
            )?)),
            None,
        )?;
        bus.data_disk(Block::open(&third, true)?)?;
        // No fourth, and none where the network device is.
        let spare = dir.path().join("spare");
        fs::write(&spare, [0; 512])?;
        assert!(bus.data_disk(Block::open(&spare, true)?).is_err());
        let mut wired = Bus::new(None, None, Some(network::Nic::isolated()))?;
        assert!(wired.data_disk(Block::open(&spare, true)?).is_err());
        let disks: Vec<usize> = bus
            .slots
            .iter()
            .enumerate()
            .filter(|(_, d)| {
                d.as_ref()
                    .is_some_and(|d| matches!(d.backend, Backend::Disk(_)))
            })
            .map(|(slot, _)| slot)
            .collect();
        assert_eq!(disks, [0, 1, 2]);
        let kick = |bus: &mut Bus| {
            for device in bus.slots.iter_mut().flatten() {
                device.command = 5;
                device.status = 4;
                device.queues[0].pfn = 1;
                device.kicked = true;
            }
        };
        let mut served = Vec::new();
        for _ in 0..6 {
            kick(&mut bus);
            let work = bus.take_disk_work()?.ok_or_else(|| invalid("no work"))?;
            served.push(work.slot);
            bus.finish_disk_work(&work, false);
        }
        assert_eq!(served, [disks.as_slice(), disks.as_slice()].concat());
        Ok(())
    }

    /// Threaded: a reset on the vCPU side blocks while the worker serves
    /// the disk and proceeds once it hands the queue back, the interrupt
    /// raised by the request and then lowered by the reset; and the real
    /// worker loop serves a notified request, raises IRQ 11 and stops.
    #[test]
    fn the_vcpu_waits_for_the_worker_and_the_worker_serves_and_stops() -> io::Result<()> {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Condvar, Mutex};
        let dir = td_fs::TempDir::new("td-vmm-storage-threads")?;
        let image = dir.path().join("disk");
        fs::write(&image, [0x5a; 512])?;
        let mem = Ram::new(65536)?;
        let mut bus = Bus::new(Some(Medium::Disk(Block::open(&image, true)?)), None, None)?;
        let base = {
            let Some(Some(device)) = bus.slots.first_mut() else {
                return Err(invalid("no disk slot"));
            };
            device.command = 5;
            device.status = 4;
            device.queues[0].pfn = 1;
            device.kicked = true;
            (device.bar & !u32::from(BAR_SIZE - 1)) as u16
        };
        post_read(&mem)?;
        let mut work = bus.take_disk_work()?.ok_or_else(|| invalid("no work"))?;
        let (bus, changed, stopped) = (Mutex::new(bus), Condvar::new(), AtomicBool::new(false));
        let reset = AtomicBool::new(false);
        std::thread::scope(|scope| -> io::Result<()> {
            let vcpu = scope.spawn(|| -> io::Result<()> {
                let guard = bus.lock().map_err(|_| invalid("poisoned"))?;
                let mut guard = wait_for_storage(guard, &changed, base + 18, false)?;
                guard.port(base + 18, &mut [0], false, &mem)?;
                reset.store(true, Ordering::Release);
                Ok(())
            });
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(!reset.load(Ordering::Acquire), "the reset did not wait");
            let interrupt = work.run(&mem)?;
            {
                let mut guard = bus.lock().map_err(|_| invalid("poisoned"))?;
                guard.finish_disk_work(&work, interrupt);
                assert_eq!(guard.irq()[1], 1, "the request's interrupt");
                changed.notify_all();
            }
            vcpu.join().map_err(|_| invalid("vCPU thread panicked"))??;
            Ok(())
        })?;
        assert!(reset.load(Ordering::Acquire));
        assert_eq!(read_at::<1>(&mem, 0x4010)?, [0]);
        {
            let guard = bus.lock().map_err(|_| invalid("poisoned"))?;
            assert_eq!(guard.irq()[1], 0, "the reset lowers it");
        }
        // The worker loop itself: a notify through the BAR, served on the
        // worker's thread, its interrupt driven, then a stop.
        let mem = Ram::new(65536)?;
        post_read(&mem)?;
        let levels = Mutex::new(Vec::new());
        std::thread::scope(|scope| -> io::Result<()> {
            let worker = scope.spawn(|| {
                serve_storage(&bus, &changed, &stopped, &mem, |level| {
                    levels.lock().map_err(|_| invalid("poisoned"))?.push(level);
                    Ok(())
                })
            });
            {
                let mut guard = bus.lock().map_err(|_| invalid("poisoned"))?;
                for (offset, value) in [(18u16, 0u32), (8, 1), (18, 4)] {
                    let mut word = value.to_le_bytes();
                    let width = if offset == 18 { 1 } else { 4 };
                    let word = word.get_mut(..width).ok_or_else(|| invalid("width"))?;
                    guard.port(base + offset, word, false, &mem)?;
                }
                let mut word = 0u16.to_le_bytes();
                guard.port(base + 16, &mut word, false, &mem)?;
                assert!(guard.disk_kicked());
                changed.notify_all();
            }
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while read_at::<1>(&mem, 0x4010)? != [0] {
                assert!(std::time::Instant::now() < until, "the worker never served");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            {
                let _guard = bus.lock().map_err(|_| invalid("poisoned"))?;
                stopped.store(true, Ordering::Release);
                changed.notify_all();
            }
            worker.join().map_err(|_| invalid("worker panicked"))??;
            Ok(())
        })?;
        assert_eq!(
            *levels.lock().map_err(|_| invalid("poisoned"))?,
            [[u32::from(IRQ), 1]]
        );
        Ok(())
    }

    #[test]
    fn downstream_mmio_requires_an_open_bridge_window() -> io::Result<()> {
        let mem = Ram::new(4096)?;
        let mut bus = Bus::new(None, None, None)?;
        let mut port = crate::pcie::Port::new();
        port.set(true);
        port.config(0x58, &mut [0, 0], false)?;
        port.config(0x20, &mut [0, 0xe0, 0, 0xe0], false)?;
        let mut card = crate::sound::Device::new(None, 0x10000000, 0xe0000000)?;
        card.config(4, &mut [2, 0], false, &mem)?;
        bus.port_slot = Some(port);
        bus.sound = [None, Some(card)];
        let sample = |bus: &mut Bus| -> io::Result<u8> {
            let mut byte = [0xff];
            bus.sound_access(0xe0000014, &mut byte, false, &mem)?;
            Ok(byte[0])
        };
        assert_eq!(sample(&mut bus)?, 0xff);
        bus.port(0xcf8, &mut 0x80003804u32.to_le_bytes(), false, &mem)?;
        bus.port(0xcfc, &mut [2], false, &mem)?;
        assert_eq!(sample(&mut bus)?, 0);
        bus.port(0xcf8, &mut 0x80003820u32.to_le_bytes(), false, &mem)?;
        bus.port(0xcfd, &mut [0xe1], false, &mem)?;
        assert_eq!(sample(&mut bus)?, 0xff);
        // A cycle crossing the bridge bus/window boundary cannot stop the guest.
        bus.port(0xcf8, &mut 0x80003818u32.to_le_bytes(), false, &mem)?;
        bus.port(0xcff, &mut [0; 4], false, &mem)?;
        Ok(())
    }

    #[test]
    fn interrupt_suppression_is_sampled_after_completion() -> io::Result<()> {
        let mem = Ram::new(128)?;
        let ring = Ring {
            table: 0,
            avail: 32,
            used: 64,
            size: 1,
        };
        mem.write_all_at(&[1, 0, 1, 0], 32)?;
        assert!(Cursor::default().drain(&mem, ring, 1, |_| {
            mem.write_all_at(&[0, 0], 32)?;
            Ok(0)
        })?);
        assert_eq!(read_at::<2>(&mem, 66)?, [1, 0]);
        Ok(())
    }

    #[test]
    fn a_ring_at_an_odd_address_refuses_before_it_serves() -> io::Result<()> {
        let mem = Ram::new(4096)?;
        for (avail, used) in [(32, 65), (33, 64)] {
            mem.write_all_at(&[1, 0], avail + 2)?;
            let ring = Ring {
                table: 0,
                avail,
                used,
                size: 1,
            };
            let mut cursor = Cursor::default();
            let mut served = 0;
            let result = cursor.drain(&mem, ring, 1, |_| {
                served += 1;
                Ok(0)
            });
            assert!(result.is_err());
            assert_eq!((served, cursor.avail, cursor.used), (0, 0, 0));
        }
        Ok(())
    }

    #[test]
    fn dma_accepts_each_ram_bank_and_rejects_the_aperture() {
        let low = crate::boot::LOW_LIMIT as u64;
        let high = crate::boot::HIGH_BASE as u64;
        let end = high + (9 << 30);
        for (address, count) in [(low - 1, 1), (high, 4096), (end - 4096, 4096)] {
            assert!(checked(end, address, count).is_ok());
        }
        for (address, count) in [
            (low - 1, 2),
            (low, 1),
            (high - 1, 2),
            (end, 1),
            (u64::MAX, 2),
        ] {
            assert!(checked(end, address, count).is_err());
        }
    }

    #[test]
    fn installer_controllers_keep_their_slots_and_firmware_boot_entries() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-storage-slots")?;
        let mem = Ram::new(4096)?;
        let (decoy, target, iso) = (
            dir.path().join("decoy"),
            dir.path().join("target"),
            dir.path().join("iso"),
        );
        fs::write(&decoy, [0; 512])?;
        fs::write(&target, [0; 512])?;
        fs::write(&iso, [0; 2048])?;
        let class = |bus: &mut Bus, slot: u32| -> io::Result<u32> {
            bus.port(
                0xcf8,
                &mut (0x80000008 | slot << 11).to_le_bytes(),
                false,
                &mem,
            )?;
            let mut word = [0; 4];
            bus.port(0xcfc, &mut word, true, &mem)?;
            Ok(u32::from_le_bytes(word))
        };
        use crate::firmware::{AHCI_PRIMARY, AHCI_SECONDARY, NVME_PRIMARY, NVME_SECONDARY};
        for (interface, code, primary_order, secondary_order) in [
            (Interface::Nvme, 0x0108_0200, NVME_PRIMARY, NVME_SECONDARY),
            (Interface::Ahci, 0x0106_0102, AHCI_PRIMARY, AHCI_SECONDARY),
        ] {
            let attach = |primary: Option<Medium>| -> io::Result<Bus> {
                let mut bus = Bus::with_storage(
                    primary,
                    Some(Companion::InstallTarget(Block::install_target(
                        &target, true,
                    )?)),
                    None,
                    Some(interface),
                    256 << 20,
                )?;
                bus.enable_firmware_chipset();
                Ok(bus)
            };
            let mut bus = attach(None)?;
            assert_eq!(bus.boot_order, Some(primary_order));
            assert_eq!(class(&mut bus, 2)?, code);
            drop(bus);
            let mut bus = attach(Some(Medium::Disk(Block::open(&decoy, false)?)))?;
            assert_eq!(bus.boot_order, Some(secondary_order));
            assert_eq!(class(&mut bus, 2)?, code);
            assert_eq!(class(&mut bus, 3)?, code);
            drop(bus);
            let mut bus = attach(Some(Medium::InstallSource(Block::open(&decoy, false)?)))?;
            assert_eq!(bus.boot_order, Some(crate::firmware::PRIMARY_DISK));
            assert_eq!(class(&mut bus, 2)?, 0x0100_0000);
            assert_eq!(class(&mut bus, 3)?, code);
            drop(bus);
            let mut bus = attach(Some(Medium::Optical(crate::optical::Drive::open(&iso)?)))?;
            assert_eq!(bus.boot_order, Some(crate::firmware::OPTICAL));
            assert_eq!(class(&mut bus, 3)?, code);
            drop(bus);
            // A SATA CD-ROM keeps its adapter in slot 2 beside the target.
            let mut bus = attach(Some(Medium::SataOptical(crate::optical::Drive::open(
                &iso,
            )?)))?;
            assert_eq!(bus.boot_order, Some(crate::firmware::SATA_OPTICAL));
            assert_eq!(class(&mut bus, 2)?, 0x0106_0102);
            assert_eq!(class(&mut bus, 3)?, code);
            drop(bus);
            assert!(Bus::with_storage(
                Some(Medium::Disk(Block::open(&decoy, true)?)),
                None,
                None,
                Some(interface),
                256 << 20
            )
            .is_err());
        }
        Ok(())
    }

    /// Two more SATA disks fit beside an installation and its medium, each
    /// with its own place, window and serial number; a third does not.
    #[test]
    fn further_sata_disks_stand_beside_an_installation() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-sata-disks")?;
        let mem = Ram::new(4096)?;
        let disk = |name: &str| -> io::Result<Block> {
            let image = dir.join(name);
            fs::write(&image, [0; 512])?;
            Block::open(&image, true)
        };
        let mut bus = Bus::with_storage(
            Some(Medium::Usb(disk("medium")?)),
            Some(Companion::InstallTarget(disk("target")?)),
            Some(network::Nic::isolated()),
            Some(Interface::Ahci),
            256 << 20,
        )?;
        bus.enable_firmware_chipset();
        assert_eq!(bus.boot_order, Some(crate::firmware::USB));
        for name in ["first", "second"] {
            bus.sata_disk(disk(name)?, 256 << 20)?;
        }
        assert!(bus.sata_disk(disk("third")?, 256 << 20).is_err());
        assert_eq!(bus.boot_order, Some(crate::firmware::USB));
        let mut windows = Vec::new();
        for (slot, code) in [
            (3u32, 0x0106_0102u32),
            (9, 0x0c03_3000),
            (11, 0x0106_0102),
            (12, 0x0106_0102),
        ] {
            let function = 0x80000000 | slot << 11;
            bus.address = function | 8;
            let mut word = [0; 4];
            bus.port(0xcfc, &mut word, true, &mem)?;
            assert_eq!(u32::from_le_bytes(word) & 0xffff_ff00, code & 0xffff_ff00);
            bus.address = function | 4;
            bus.port(0xcfc, &mut 6u16.to_le_bytes(), false, &mem)?;
            assert!(bus.controller_index().is_some());
        }
        for slot in bus.storage.iter().filter_map(|s| s.device.as_ref()) {
            windows.push(slot.window().ok_or_else(|| invalid("no window"))?);
        }
        assert_eq!(windows.len(), 4);
        windows.sort_by_key(|w| w.start);
        assert!(windows.is_sorted_by(|a, b| a.end <= b.start), "{windows:?}");
        let mut serials: Vec<Vec<u8>> = Vec::new();
        for slot in bus.storage.iter().skip(SATA_SLOT) {
            let Some(Storage::Ahci(disk)) = &slot.device else {
                return Err(invalid("no SATA disk"));
            };
            let mut page = [0; 512];
            disk.identify(&mut page)?;
            // ATA text has the bytes of each word exchanged.
            let words = page.as_chunks::<2>().0.iter().skip(10).take(10);
            serials.push(words.flat_map(|word| word.iter().rev().copied()).collect());
        }
        let expected: [&[u8]; 2] = [b"td-vmm-sata000000001", b"td-vmm-sata000000002"];
        assert_eq!(serials, expected.map(<[u8]>::to_vec));
        Ok(())
    }

    #[test]
    fn staged_frame_wakes_the_guest_then_dma_precedes_isr_acknowledgement() -> io::Result<()> {
        use std::os::unix::net::UnixDatagram;
        let (a, b) = UnixDatagram::pair()?;
        let server = network::Nic::paired(a, false)?;
        let client = network::Nic::paired(b, true)?;
        let mut frame = [0; 64];
        store(&mut frame, 0, server.mac())?;
        store(&mut frame, 6, client.mac())?;
        let mem = Ram::new(1 << 16)?;
        let mut bus = Bus::new(None, None, Some(server))?;
        bus.stage(&frame);
        assert!(!bus.pending());
        bus.port(0xcf8, &mut 0x80001804u32.to_le_bytes(), false, &mem)?;
        bus.port(0xcfc, &mut 5u16.to_le_bytes(), false, &mem)?;
        bus.port(0xc088, &mut 1u32.to_le_bytes(), false, &mem)?;
        bus.port(0xc092, &mut [4], false, &mem)?;
        // First RX descriptor at 0x1000, avail ring at 0x1800, used at 0x2000.
        mem.write_all_at(&0x4000u64.to_le_bytes(), 0x1000)?;
        mem.write_all_at(&128u32.to_le_bytes(), 0x1008)?;
        mem.write_all_at(&2u16.to_le_bytes(), 0x100c)?;
        mem.write_all_at(&1u16.to_le_bytes(), 0x1802)?;
        bus.stage(&frame);
        assert_eq!(bus.irq(), [11, 1]);
        assert_eq!(read_at::<2>(&mem, 0x2002)?, [0, 0]);
        let mut isr = [0];
        bus.port(0xc093, &mut isr, true, &mem)?;
        assert_eq!(isr, [1]);
        assert_eq!(bus.irq(), [11, 0]);
        assert!(!bus.pending());
        assert_eq!(read_at::<2>(&mem, 0x2002)?, [1, 0]);
        assert_eq!(read_at::<64>(&mem, 0x4000 + network::HEADER as u64)?, frame);
        Ok(())
    }

    /// The line falls when the last function is acknowledged, and needs a
    /// fresh edge only when one is acknowledged while another holds it.
    #[test]
    fn an_acknowledgement_leaving_another_function_pending_reasserts() {
        assert!(!reedge(0, 0));
        assert!(!reedge(0b01, 0b01));
        assert!(!reedge(0b01, 0));
        assert!(!reedge(0, 0b01));
        assert!(!reedge(0b01, 0b11));
        assert!(reedge(0b11, 0b10));
        assert!(reedge(0b01, 0b10));
    }

    /// Two functions share IRQ 11: the guest reading the network's ISR
    /// clears its source while the sound card's stays, so the line stays
    /// high and must be re-edged for a guest on the 8259.
    #[test]
    fn a_shared_line_keeps_the_other_functions_interrupt() -> io::Result<()> {
        use std::os::unix::net::UnixDatagram;
        let (a, b) = UnixDatagram::pair()?;
        let server = network::Nic::paired(a, false)?;
        let client = network::Nic::paired(b, true)?;
        let mut frame = [0; 64];
        store(&mut frame, 0, server.mac())?;
        store(&mut frame, 6, client.mac())?;
        let mem = Ram::new(1 << 16)?;
        let mut bus = Bus::new(None, None, Some(server))?;
        bus.port(0xcf8, &mut 0x80001804u32.to_le_bytes(), false, &mem)?;
        bus.port(0xcfc, &mut 5u16.to_le_bytes(), false, &mem)?;
        bus.port(0xc088, &mut 1u32.to_le_bytes(), false, &mem)?;
        bus.port(0xc092, &mut [4], false, &mem)?;
        mem.write_all_at(&0x4000u64.to_le_bytes(), 0x1000)?;
        mem.write_all_at(&128u32.to_le_bytes(), 0x1008)?;
        mem.write_all_at(&2u16.to_le_bytes(), 0x100c)?;
        mem.write_all_at(&1u16.to_le_bytes(), 0x1802)?;
        let mut card = crate::sound::Device::new(None, 0x10000000, 0xe0000000)?;
        card.raise();
        bus.sound = [Some(card), None];
        bus.stage(&frame);
        let before = bus.sources();
        assert_eq!(before.count_ones(), 2);
        assert_eq!(bus.irq(), [11, 1]);
        let mut isr = [0];
        bus.port(0xc093, &mut isr, true, &mem)?;
        assert_eq!(isr, [1]);
        let after = bus.sources();
        assert_eq!(after.count_ones(), 1);
        assert_eq!(bus.irq(), [11, 1], "the sound card still holds the line");
        assert!(reedge(before, after));
        Ok(())
    }

    #[test]
    fn read_only_source_and_reordered_installations_boot_different_disks() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-installer-boot-order")?;
        let source = dir.path().join("source");
        let dest = dir.path().join("target");
        fs::write(&source, [0; 512])?;
        fs::write(&dest, [0; 512])?;
        for (primary, expected) in [
            (
                Medium::InstallSource as fn(Block) -> Medium,
                crate::firmware::PRIMARY_DISK,
            ),
            (Medium::Disk, crate::firmware::SECONDARY_DISK),
        ] {
            let bus = Bus::new(
                Some(primary(Block::open(&source, false)?)),
                Some(Companion::InstallTarget(Block::install_target(
                    &dest, true,
                )?)),
                None,
            )?;
            assert_eq!(bus.boot_order, Some(expected));
        }
        assert!(Bus::new(
            Some(Medium::InstallSource(Block::open(&source, false)?)),
            None,
            None
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn the_seed_has_independent_registers_and_shares_the_irq_level() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-two-disks")?;
        let image = dir.path().join("image");
        let seed = dir.path().join("seed");
        fs::write(&image, [0; 512])?;
        fs::write(&seed, [1; 1024])?;
        let mem = Ram::new(4096)?;
        let mut bus = Bus::new(
            Some(Medium::Disk(Block::open(&image, true)?)),
            Some(Companion::Seed(seed.clone().into_os_string())),
            None,
        )?;
        assert!(Block::open(&seed, true).is_err());
        assert!(Bus::new(
            None,
            Some(Companion::Seed(seed.clone().into_os_string())),
            None
        )
        .is_err());

        for (slot, base, features) in [(1, 0xc000, 1 << 9), (2, 0xc040, (1 << 9) | (1 << 5))] {
            let address = 0x80000004u32 | slot << 11;
            bus.port(0xcf8, &mut address.to_le_bytes(), false, &mem)?;
            bus.port(0xcfc, &mut 5u16.to_le_bytes(), false, &mem)?;
            let mut buf = [0; 4];
            bus.port(base, &mut buf, true, &mem)?;
            assert_eq!(u32::from_le_bytes(buf), features);
        }
        for device in bus.slots.iter_mut().flatten() {
            device.irq = true;
        }
        for (port, level) in [(0xc013, 1), (0xc053, 0)] {
            let mut status = [0];
            bus.port(port, &mut status, true, &mem)?;
            assert_eq!(status, [1]);
            assert_eq!(bus.irq(), [11, level]);
        }
        Ok(())
    }

    #[test]
    fn four_kn_reports_logical_geometry_and_addresses_in_512_byte_sectors() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-4kn")?;
        let image = dir.path().join("disk");
        let backing = File::create_new(&image)?;
        backing.set_len(4608)?;
        let mut disk = Block::install_target(&image, false)?;
        assert!(disk.set_sector_size(4096).is_err());
        drop(disk);
        backing.set_len(8192)?;
        backing.write_all_at(b"last block", 4096)?;
        let mut disk = Block::install_target(&image, false)?;
        disk.set_sector_size(4096)?;
        let mem = Ram::new(8192)?;
        let mut device = Device::new(Backend::Disk(disk), 0xc001);
        for (offset, expected) in [(0, (1 << 9) | (1 << 6) | (1 << 5)), (20, 16), (40, 4096)] {
            let mut word = [0; 4];
            device.register(offset, &mut word, true, &mem)?;
            assert_eq!(u32::from_le_bytes(word), expected);
        }
        let Backend::Disk(disk) = device.backend else {
            return Err(invalid("expected block device"));
        };
        mem.write_all_at(&8u64.to_le_bytes(), 8)?;
        let chain = [
            Descriptor {
                addr: 0,
                len: 16,
                flags: 0,
            },
            Descriptor {
                addr: 4096,
                len: 4096,
                flags: 2,
            },
            Descriptor {
                addr: 16,
                len: 1,
                flags: 2,
            },
        ];
        assert_eq!(disk.request(&mem, &chain, 1 << 6)?, 4097);
        assert_eq!(read_at::<10>(&mem, 4096)?, *b"last block");
        assert_eq!(read_at::<1>(&mem, 16)?, [0]);
        Ok(())
    }

    #[test]
    fn large_queue_request_can_target_ram_above_the_default_machine_size() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-large-io")?;
        let disk = dir.path().join("disk");
        let size = (8 << 20) + 512u32;
        let image = File::create_new(&disk)?;
        image.set_len(u64::from(size))?;
        image.write_all_at(b"last sector", u64::from(size) - 512)?;
        let data = 300u64 << 20;
        let mem = Ram::new((data + u64::from(size)) as usize)?;
        let mut device = Device::new(Backend::Disk(Block::open(&disk, false)?), 0xc001);
        device.queues[0].pfn = 1;
        let table = 4096u64;
        let status = 0x4010;
        for (index, (addr, len, flags, next)) in [
            (0x4000u64, 16u32, 1u16, 1u16),
            (data, size, 3, 2),
            (status, 1, 2, 0),
        ]
        .into_iter()
        .enumerate()
        {
            let entry = table + index as u64 * 16;
            mem.write_all_at(&addr.to_le_bytes(), entry)?;
            mem.write_all_at(&len.to_le_bytes(), entry + 8)?;
            mem.write_all_at(&flags.to_le_bytes(), entry + 12)?;
            mem.write_all_at(&next.to_le_bytes(), entry + 14)?;
        }
        mem.write_all_at(&[255], status)?;
        mem.write_all_at(&1u16.to_le_bytes(), table + u64::from(QUEUE) * 16 + 2)?;
        serve(&mut device, &mem)?;
        assert_eq!(read_at::<1>(&mem, status)?, [0]);
        assert_eq!(
            read_at::<11>(&mem, data + u64::from(size) - 512)?,
            *b"last sector"
        );
        assert_eq!(read_at::<4>(&mem, 8192 + 8)?, (size + 1).to_le_bytes());
        assert!(device.irq);
        Ok(())
    }

    #[test]
    fn malformed_guest_rings_fail_before_disk_io() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-ring")?;
        let disk = dir.path().join("image");
        fs::write(&disk, [0xaa; 512])?;
        let mem = Ram::new(65536)?;
        let mut device = Device::new(Backend::Disk(Block::open(&disk, true)?), 0xc001);
        device.queues[0].pfn = 1;
        let table = 4096u64;
        let avail = table + u64::from(QUEUE) * 16;
        mem.write_all_at(&1u16.to_le_bytes(), avail + 2)?;
        // Descriptor zero links back to itself.
        mem.write_all_at(&1u16.to_le_bytes(), table + 12)?;
        assert!(serve(&mut device, &mem).is_err());
        mem.write_all_at(&0u16.to_le_bytes(), table + 12)?;
        mem.write_all_at(&u64::MAX.to_le_bytes(), table)?;
        assert!(serve(&mut device, &mem).is_err());
        mem.write_all_at(&(QUEUE + 1).to_le_bytes(), avail + 2)?;
        assert!(serve(&mut device, &mem).is_err());
        assert_eq!(fs::read(&disk)?, [0xaa; 512]);
        Ok(())
    }
}
