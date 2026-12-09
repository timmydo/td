//! Legacy virtio PCI transport shared by disk and Ethernet functions.
use crate::{block::Block, invalid, network};
use std::{fs::File, io, os::unix::fs::FileExt, path::Path};
pub(super) const QUEUE: u16 = 128;
const BAR_SIZE: u16 = 64;
/// Every PCI INTx pin shares this line; the ACPI routing table names it.
pub(super) const IRQ: u8 = 11;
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
    slots: [Option<Device>; 3],
    pub(super) pointer: Option<crate::pointer::Device>,
    pub(super) port_slot: Option<crate::pcie::Port>,
    pub(super) sound: [Option<crate::sound::Device>; 2],
    storage: [Option<Storage>; 2],
    usb: Option<crate::xhci::Controller>,
}

/// The controller presenting the installer target and a raw disk ahead
/// of it instead of virtio.
#[derive(Clone, Copy)]
pub(super) enum Interface {
    Nvme,
    Ahci,
}

// At most two controllers live in place for the whole run.
#[allow(clippy::large_enum_variant)]
enum Storage {
    Nvme(crate::nvme::Controller),
    Ahci(crate::ahci::Controller),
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
        }
    }
    fn access(&mut self, addr: u64, data: &mut [u8], write: bool, mem: &File) -> io::Result<()> {
        match self {
            Self::Nvme(c) => c.access(addr, data, write, mem),
            Self::Ahci(c) => c.access(addr, data, write, mem),
        }
    }
    fn interrupt(&self) -> bool {
        match self {
            Self::Nvme(c) => c.interrupt(),
            Self::Ahci(c) => c.interrupt(),
        }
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
                0xe001_0000,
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
        Ok(Self {
            storage: controllers,
            usb,
            sound: [None, None],
            pointer: None,
            port_slot: None,
            address: 0,
            firmware: false,
            boot_order,
            incoming: [0; network::MAX_PACKET],
            pending: 0,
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

    pub(super) fn display_config(&self, port: u16) -> Option<usize> {
        ((0xcfc..=0xcff).contains(&port) && self.address & 0x80ffff00 == 0x80002800)
            .then(|| ((self.address & 0xfc) + u32::from(port - 0xcfc)) as usize)
    }

    pub(super) fn enable_firmware_chipset(&mut self) {
        self.firmware = true;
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

    // A receive thread can wake a halted vCPU. Only the vCPU thread
    // touches descriptor rings, when it exits to inspect the interrupt.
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

    fn deliver(&mut self, mem: &File) -> io::Result<()> {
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
        mem: &File,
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

    pub(super) fn storage_access(
        &mut self,
        addr: u64,
        data: &mut [u8],
        write: bool,
        mem: &File,
    ) -> io::Result<()> {
        for controller in self.storage.iter_mut().flatten() {
            controller.access(addr, data, write, mem)?;
        }
        if let Some(usb) = &mut self.usb {
            usb.access(addr, data, write, mem)?;
        }
        Ok(())
    }

    pub(super) fn slot_irq(&self) -> [u32; 2] {
        [
            crate::pcie::IRQ,
            u32::from(self.port_slot.as_ref().is_some_and(|port| port.interrupt())),
        ]
    }

    pub(super) fn irq(&self) -> [u32; 2] {
        let asserted = self.slots.iter().flatten().any(|d| {
            d.command & 0x400 == 0
                && (d.irq || (matches!(d.backend, Backend::Network(_)) && self.pending()))
        });
        [
            u32::from(IRQ),
            u32::from(
                asserted
                    || self.pointer.as_ref().is_some_and(|p| p.interrupt())
                    || self.sound.iter().flatten().any(|s| s.interrupt())
                    || self.storage.iter().flatten().any(|c| c.interrupt())
                    || self.usb.as_ref().is_some_and(|c| c.interrupt()),
            ),
        ]
    }

    pub(super) fn port(
        &mut self,
        port: u16,
        word: &mut [u8],
        read: bool,
        mem: &File,
    ) -> io::Result<()> {
        self.deliver(mem)?;
        if self.slots.iter().all(Option::is_none)
            && self.sound.iter().all(Option::is_none)
            && self.pointer.is_none()
            && self.storage.iter().all(Option::is_none)
            && self.usb.is_none()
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
                    if let Some(Some(controller)) = self.storage.get_mut(index) {
                        controller.config(offset, word, read)?;
                    } else if let Some(Some(device)) = self.slots.get_mut(index) {
                        device.config(offset, word, read)?;
                    }
                }
                0x80004800 => {
                    if let Some(usb) = &mut self.usb {
                        usb.config(offset, word, read)?;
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
        }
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
        mem: &File,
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
                        self.queues = [Queue::default(); 3];
                        self.queue_select = 0;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn notify(&mut self, index: u32, mem: &File) -> io::Result<()> {
        let [rx, tx, request] = &mut self.queues;
        match (&self.backend, index) {
            (Backend::Optical(_), 0) => {
                self.irq |= rx.drain(mem, QUEUE, |chain| {
                    crate::optical::Drive::control(mem, chain)
                })?;
            }
            (Backend::Optical(drive), 2) => {
                self.irq |= request.drain(mem, QUEUE, |chain| drive.request(mem, chain))?;
            }
            (Backend::Disk(disk), 0) => {
                self.irq |= rx.drain(mem, QUEUE, |c| disk.request(mem, c, self.negotiated))?
            }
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
        mem: &File,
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
        mem: &File,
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
        mem: &File,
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
        let end = u16::from_le_bytes(read_at(mem, avail + 2)?);
        let posted = end.wrapping_sub(self.avail);
        if posted > size {
            return Err(invalid("virtio queue overrun"));
        }
        let count = posted.min(limit);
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
            mem.write_all_at(&self.used.to_le_bytes(), used + 2)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn downstream_mmio_requires_an_open_bridge_window() -> io::Result<()> {
        let root = td_fs::TempDir::new("td-vmm-bridge-mmio")?;
        let mem = File::create_new(root.path().join("ram"))?;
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
        let root = td_fs::TempDir::new("virtio-suppression")?;
        let mem = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(root.path().join("ram"))?;
        mem.set_len(128)?;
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
    fn dma_accepts_each_ram_bank_and_rejects_the_aperture() {
        let low = crate::boot::LOW_LIMIT as u64;
        let high = crate::boot::HIGH_BASE as u64;
        let end = high + (1 << 30);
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
        let mem = File::create_new(dir.path().join("ram"))?;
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

    #[test]
    fn staged_frame_wakes_the_guest_then_dma_precedes_isr_acknowledgement() -> io::Result<()> {
        use std::os::unix::net::UnixDatagram;
        let (a, b) = UnixDatagram::pair()?;
        let server = network::Nic::paired(a, false)?;
        let client = network::Nic::paired(b, true)?;
        let mut frame = [0; 64];
        store(&mut frame, 0, server.mac())?;
        store(&mut frame, 6, client.mac())?;
        let dir = td_fs::TempDir::new("td-vmm-peer-rx")?;
        let mem = File::create_new(dir.path().join("ram"))?;
        mem.set_len(1 << 16)?;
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
        let mem = File::create_new(dir.path().join("ram"))?;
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
        let mem = File::create_new(dir.path().join("ram"))?;
        mem.set_len(8192)?;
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
        let mem = File::create_new(dir.path().join("ram"))?;
        let data = 300u64 << 20;
        mem.set_len(data + u64::from(size))?;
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
        device.notify(0, &mem)?;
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
        let mem = File::create_new(dir.path().join("ram"))?;
        mem.set_len(65536)?;
        let mut device = Device::new(Backend::Disk(Block::open(&disk, true)?), 0xc001);
        device.queues[0].pfn = 1;
        let table = 4096u64;
        let avail = table + u64::from(QUEUE) * 16;
        mem.write_all_at(&1u16.to_le_bytes(), avail + 2)?;
        // Descriptor zero links back to itself.
        mem.write_all_at(&1u16.to_le_bytes(), table + 12)?;
        assert!(device.notify(0, &mem).is_err());
        mem.write_all_at(&0u16.to_le_bytes(), table + 12)?;
        mem.write_all_at(&u64::MAX.to_le_bytes(), table)?;
        assert!(device.notify(0, &mem).is_err());
        mem.write_all_at(&(QUEUE + 1).to_le_bytes(), avail + 2)?;
        assert!(device.notify(0, &mem).is_err());
        assert_eq!(fs::read(&disk)?, [0xaa; 512]);
        Ok(())
    }
}
