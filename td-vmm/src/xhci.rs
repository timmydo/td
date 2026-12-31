//! xHCI 1.2 host controller with one USB 2.0 port holding a storage device.
use crate::{
    invalid,
    usb_storage::{Ready, Storage},
    virtio::{checked, publish, read_at, store, value},
};
use std::{fs::File, io, os::unix::fs::FileExt};

const BAR_BYTES: u32 = 0x4000;
const OPERATIONAL: usize = 0x40;
const PORT: usize = OPERATIONAL + 0x400;
const RUNTIME: usize = 0x1000;
const DOORBELL: usize = 0x2000;
const SLOTS: usize = 4;
const CONTEXT: u64 = 32;
const TD_TRBS: usize = 512;
const CHUNK: usize = 4096;
// USBCMD run/stop, reset and interrupt enable; USBSTS halted, host system
// error, event interrupt and port change.
const RUN: u32 = 1;
const RESET: u32 = 2;
const INTE: u32 = 4;
const HALTED: u32 = 1;
const HSE: u32 = 4;
const EINT: u32 = 8;
const PCD: u32 = 0x10;
// PORTSC.
const CCS: u32 = 1;
const PED: u32 = 2;
const PR: u32 = 1 << 4;
const PLS: u32 = 0xf << 5;
const PP: u32 = 1 << 9;
const HIGH_SPEED: u32 = 3 << 10;
const LWS: u32 = 1 << 16;
const CSC: u32 = 1 << 17;
const PRC: u32 = 1 << 21;
const PLC: u32 = 1 << 22;
const CHANGES: u32 = 0x00fe_0000;
/// The port with its device: connected, powered and polling.
const PLUGGED: u32 = CCS | PP | CSC | 7 << 5 | HIGH_SPEED;
/// The powered port without one, looking for a receiver.
const EMPTY: u32 = PP | 5 << 5;
const WAKE: u32 = 7 << 25;
// TRB types.
const NORMAL: u32 = 1;
const SETUP: u32 = 2;
const DATA: u32 = 3;
const STATUS_STAGE: u32 = 4;
const LINK: u32 = 6;
const TRANSFER_EVENT: u32 = 32;
const COMMAND_EVENT: u32 = 33;
const PORT_EVENT: u32 = 34;
// TRB control bits: chain, interrupt on short packet and completion,
// immediate data.
const ISP: u32 = 1 << 2;
const CH: u32 = 1 << 4;
const IOC: u32 = 1 << 5;
const IDT: u32 = 1 << 6;
// Completion codes.
const SUCCESS: u32 = 1;
const TRANSACTION: u32 = 4;
const TRB_ERROR: u32 = 5;
const STALL: u32 = 6;
const NO_SLOTS: u32 = 9;
const SLOT_NOT_ENABLED: u32 = 11;
const SHORT: u32 = 13;
const PARAMETER: u32 = 17;
const CONTEXT_STATE: u32 = 19;
const RING_STOPPED: u32 = 24;
// Endpoint states and the device's bulk endpoint context indices.
const DISABLED: u32 = 0;
const RUNNING: u32 = 1;
const HALTED_EP: u32 = 2;
const STOPPED: u32 = 3;
const BULK_IN: usize = 3;
const BULK_OUT: usize = 4;

#[derive(Clone, Copy, Default)]
struct Trb {
    param: u64,
    status: u32,
    control: u32,
}

impl Trb {
    fn kind(self) -> u32 {
        self.control >> 10 & 0x3f
    }
    fn len(self) -> u32 {
        self.status & 0x1_ffff
    }
}

#[derive(Clone, Copy, Default)]
struct Ring {
    dequeue: u64,
    cycle: bool,
}

#[derive(Clone, Copy, Default)]
struct Endpoint {
    state: u32,
    ring: Ring,
}

#[derive(Clone, Copy, Default)]
struct Slot {
    enabled: bool,
    /// Endpoint contexts by index; the device uses 1, 3 and 4.
    endpoints: [Endpoint; 5],
}

pub(super) struct Controller {
    device: Storage,
    /// Whether the device is in the port.
    plugged: bool,
    low_end: usize,
    command: u16,
    bar: u32,
    usbcmd: u32,
    usbsts: u32,
    dnctrl: u32,
    config: u32,
    commands: Ring,
    commands_running: bool,
    /// The last CRCR write stopped or aborted the ring.
    stopping: bool,
    dcbaap: u64,
    portsc: u32,
    iman: u32,
    imod: u32,
    erstsz: u32,
    erstba: u64,
    erdp: u64,
    /// The single event ring segment, its next slot and producer cycle.
    events: Option<(u64, u32)>,
    enqueue: u32,
    producer: bool,
    slots: [Slot; SLOTS],
}

/// One transfer descriptor's TRBs and the bytes each moved.
struct Td {
    trbs: [(u64, Trb); TD_TRBS],
    moved: [u32; TD_TRBS],
    count: usize,
}

impl Td {
    fn new() -> Self {
        Self {
            trbs: [(0, Trb::default()); TD_TRBS],
            moved: [0; TD_TRBS],
            count: 0,
        }
    }
    fn trbs(&self) -> impl Iterator<Item = (usize, u64, Trb)> + '_ {
        self.trbs
            .iter()
            .take(self.count)
            .enumerate()
            .map(|(n, (addr, trb))| (n, *addr, *trb))
    }
}

fn trb(mem: &impl FileExt, addr: u64) -> io::Result<Trb> {
    let mut raw = [0; 16];
    mem.read_exact_at(&mut raw, addr)?;
    let word = |at: usize| -> u32 {
        let mut bytes = [0; 4];
        if let Some(part) = raw.get(at..at + 4) {
            bytes.copy_from_slice(part);
        }
        u32::from_le_bytes(bytes)
    };
    Ok(Trb {
        param: u64::from(word(0)) | u64::from(word(4)) << 32,
        status: word(8),
        control: word(12),
    })
}

/// The next TRB the producer owns, following links; Err(()) outside RAM.
fn next(
    mem: &impl FileExt,
    ram: u64,
    ring: &mut Ring,
) -> io::Result<Result<Option<(u64, Trb)>, ()>> {
    for _ in 0..4 {
        if checked(ram, ring.dequeue, 16).is_err() {
            return Ok(Err(()));
        }
        // The producer stores the word with the cycle bit last, perhaps
        // now, and one call may copy its bytes in any order. So the byte
        // with the bit is read alone, then the entry it gives away: x86-64
        // keeps the two calls' loads in order.
        let mut owner = [0; 1];
        mem.read_exact_at(&mut owner, ring.dequeue + 12)?;
        let [owner] = owner;
        if (owner & 1 != 0) != ring.cycle {
            return Ok(Ok(None));
        }
        let entry = trb(mem, ring.dequeue)?;
        if entry.kind() == LINK {
            ring.dequeue = entry.param & !0xf;
            if entry.control & 2 != 0 {
                ring.cycle = !ring.cycle;
            }
            continue;
        }
        let addr = ring.dequeue;
        ring.dequeue += 16;
        return Ok(Ok(Some((addr, entry))));
    }
    Ok(Err(()))
}

impl Controller {
    pub(super) fn new(device: Storage, low_end: usize, bar: u32) -> Self {
        let mut controller = Self {
            device,
            plugged: true,
            low_end,
            command: 0,
            bar,
            usbcmd: 0,
            usbsts: HALTED,
            dnctrl: 0,
            config: 0,
            commands: Ring::default(),
            commands_running: false,
            stopping: false,
            dcbaap: 0,
            portsc: 0,
            iman: 0,
            imod: 0,
            erstsz: 0,
            erstba: 0,
            erdp: 0,
            events: None,
            enqueue: 0,
            producer: true,
            slots: [Slot::default(); SLOTS],
        };
        controller.reset();
        controller
    }

    fn reset(&mut self) {
        self.usbcmd = 0;
        self.usbsts = HALTED;
        self.dnctrl = 0;
        self.config = 0;
        self.commands = Ring::default();
        self.stopping = false;
        self.commands_running = false;
        self.dcbaap = 0;
        self.iman = 0;
        self.imod = 0;
        self.erstsz = 0;
        self.erstba = 0;
        self.erdp = 0;
        self.events = None;
        self.enqueue = 0;
        self.producer = true;
        self.slots = [Slot::default(); SLOTS];
        self.device.reset();
        self.portsc = if self.plugged { PLUGGED } else { EMPTY };
    }

    /// Put the device in the port or pull it out. A pulled device's open
    /// transfers stay unanswered until the driver, told of the change,
    /// stops their endpoints.
    pub(super) fn plug(&mut self, present: bool, mem: &File) -> io::Result<()> {
        if self.plugged == present {
            return Ok(());
        }
        self.plugged = present;
        self.device.reset();
        let kept = self.portsc & (WAKE | CHANGES);
        let state = if present { PLUGGED } else { EMPTY };
        self.portsc = state | kept | CSC;
        // As in `port_write`, only a newly set change bit raises an event.
        if kept & CSC == 0 {
            self.port_event(mem)?;
        }
        Ok(())
    }

    pub(super) fn interrupt(&self) -> bool {
        self.command & 0x400 == 0 && self.usbcmd & INTE != 0 && self.iman & 3 == 3
    }

    pub(super) fn config(&mut self, offset: usize, data: &mut [u8], read: bool) -> io::Result<()> {
        if !read {
            match (offset, data.len()) {
                (4 | 5, 1) | (4, 2 | 4) => {
                    let mut bytes = self.command.to_le_bytes();
                    let count = data.len().min(2);
                    store(
                        &mut bytes,
                        offset - 4,
                        data.get(..count)
                            .ok_or_else(|| invalid("PCI command length"))?,
                    )?;
                    self.command = u16::from_le_bytes(bytes) & 0x406;
                }
                (0x10, 4) => self.bar = value(data)? & !(BAR_BYTES - 1),
                _ => (),
            }
            return Ok(());
        }
        let mut cfg = [0; 256];
        store(&mut cfg, 0, &0x000d_1b36u32.to_le_bytes())?;
        store(&mut cfg, 4, &self.command.to_le_bytes())?;
        store(
            &mut cfg,
            6,
            &(u16::from(self.usbcmd & INTE != 0 && self.iman & 3 == 3) << 3).to_le_bytes(),
        )?;
        store(&mut cfg, 8, &0x0c03_3000u32.to_le_bytes())?;
        store(&mut cfg, 0x10, &self.bar.to_le_bytes())?;
        store(&mut cfg, 0x2c, &0x1100_1af4u32.to_le_bytes())?;
        store(&mut cfg, 0x3c, &[crate::virtio::IRQ, 1])?;
        // USB 3.0 serial bus release number and the default frame length.
        store(&mut cfg, 0x60, &[0x30, 0x20])?;
        if let Some(slice) = cfg.get(offset..).and_then(|b| b.get(..data.len())) {
            data.copy_from_slice(slice);
        }
        Ok(())
    }

    pub(super) fn defer_write(offset: usize, len: usize) -> bool {
        // One eight-byte MMIO access can write two adjacent registers.
        offset + len > DOORBELL
    }

    pub(super) fn window(&self) -> Option<std::ops::Range<u64>> {
        crate::virtio::storage_window(self.command, self.low_end, self.bar, BAR_BYTES)
    }

    pub(super) fn access(
        &mut self,
        addr: u64,
        data: &mut [u8],
        write: bool,
        mem: &File,
    ) -> io::Result<()> {
        let Some(window) = self.window() else {
            return Ok(());
        };
        if addr < window.start
            || addr
                .checked_add(data.len() as u64)
                .is_none_or(|end| end > window.end)
        {
            return Ok(());
        }
        let offset = addr - window.start;
        let offset = offset as usize;
        // Firmware reads CAPLENGTH and HCIVERSION as bytes and words.
        if !write && matches!(data.len(), 1 | 2) && offset % 4 + data.len() <= 4 {
            let word = self.read(offset & !3).to_le_bytes();
            let part = word
                .get(offset % 4..offset % 4 + data.len())
                .ok_or_else(|| invalid("register part"))?;
            data.copy_from_slice(part);
            return Ok(());
        }
        if !offset.is_multiple_of(4) || !matches!(data.len(), 4 | 8) {
            data.fill(0);
            return Ok(());
        }
        for (n, word) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            if write {
                self.write(offset + n * 4, value(word.as_slice())?, mem)?;
            } else {
                word.copy_from_slice(&self.read(offset + n * 4).to_le_bytes());
            }
        }
        Ok(())
    }

    fn read(&self, offset: usize) -> u32 {
        let low = |field: u64| field as u32;
        let high = |field: u64| (field >> 32) as u32;
        match offset {
            // Operational registers at 0x40, interface version 1.0.
            0x00 => 0x0100_0040,
            0x04 => SLOTS as u32 | 1 << 8 | 1 << 24,
            // 64-bit addressing; extended capabilities at 0x80.
            0x10 => 1 | 0x20 << 16,
            0x14 => DOORBELL as u32,
            0x18 => RUNTIME as u32,
            // A USB 2.0 protocol capability covering port 1.
            0x80 => 0x0200_0002,
            0x84 => u32::from_le_bytes(*b"USB "),
            0x88 => 0x0000_0101,
            0x40 => self.usbcmd,
            0x44 => self.usbsts,
            0x48 => 1,
            0x54 => self.dnctrl,
            0x58 => u32::from(self.commands_running) << 3,
            0x70 => low(self.dcbaap),
            0x74 => high(self.dcbaap),
            0x78 => self.config,
            PORT => self.portsc,
            0x1020 => self.iman,
            0x1024 => self.imod,
            0x1028 => self.erstsz,
            0x1030 => low(self.erstba),
            0x1034 => high(self.erstba),
            0x1038 => low(self.erdp),
            0x103c => high(self.erdp),
            _ => 0,
        }
    }

    fn write(&mut self, offset: usize, value: u32, mem: &File) -> io::Result<()> {
        let low = |field: u64, mask: u32| (field & !0xffff_ffff) | u64::from(value & mask);
        let high = |field: u64| (field & 0xffff_ffff) | u64::from(value) << 32;
        match offset {
            0x40 => self.usbcmd_write(value, mem)?,
            0x44 => self.usbsts &= !(value & (HSE | EINT | PCD)),
            0x54 => self.dnctrl = value & 0xffff,
            // A stop or abort carries no pointer, and neither does the
            // high half written with it.
            0x58 if value & 6 != 0 => {
                self.stopping = true;
                if self.commands_running {
                    self.commands_running = false;
                    let stopped = Trb {
                        param: self.commands.dequeue,
                        status: RING_STOPPED << 24,
                        control: COMMAND_EVENT << 10,
                    };
                    self.post(mem, stopped)?;
                }
            }
            0x58 if !self.commands_running => {
                self.stopping = false;
                self.commands.dequeue = low(self.commands.dequeue, !0x3f);
                self.commands.cycle = value & 1 != 0;
            }
            0x5c if self.stopping => self.stopping = false,
            0x5c if !self.commands_running => {
                self.commands.dequeue = high(self.commands.dequeue);
            }
            0x70 => self.dcbaap = low(self.dcbaap, !0x3f),
            0x74 => self.dcbaap = high(self.dcbaap),
            0x78 => self.config = value & 0x3ff,
            PORT => self.port_write(value, mem)?,
            0x1020 => self.iman = (self.iman & !(value & 1)) & 1 | value & 2,
            0x1024 => self.imod = value,
            0x1028 => self.erstsz = value & 0xffff,
            0x1030 => {
                self.erstba = low(self.erstba, !0x3f);
                self.event_ring(mem)?;
            }
            0x1034 => {
                self.erstba = high(self.erstba);
                self.event_ring(mem)?;
            }
            0x1038 => {
                // The event handler busy bit clears when written as one.
                let busy = self.erdp & 8 & !u64::from(value & 8);
                self.erdp = low(self.erdp, !0xf) | busy;
            }
            0x103c => self.erdp = high(self.erdp),
            _ if offset >= DOORBELL => self.doorbell((offset - DOORBELL) / 4, value, mem)?,
            _ => (),
        }
        Ok(())
    }

    fn usbcmd_write(&mut self, value: u32, mem: &File) -> io::Result<()> {
        if value & RESET != 0 {
            self.reset();
            return Ok(());
        }
        let was = self.usbcmd & RUN != 0;
        self.usbcmd = value & 0x3f0d;
        match (was, value & RUN != 0) {
            (false, true) => {
                self.usbsts &= !HALTED;
                self.port_event(mem)?;
            }
            (true, false) => {
                self.usbsts |= HALTED;
                self.commands_running = false;
            }
            _ => (),
        }
        Ok(())
    }

    fn port_write(&mut self, value: u32, mem: &File) -> io::Result<()> {
        self.portsc &= !(value & CHANGES);
        let pending = self.portsc & CHANGES;
        if value & PED != 0 {
            self.portsc &= !PED;
        }
        self.portsc = (self.portsc & !WAKE) | value & WAKE;
        if value & PR != 0 && self.plugged {
            // A bus reset enables the port in U0 at high speed.
            self.device.reset();
            self.portsc = (self.portsc & !PLS) | PED | PRC;
        } else if value & LWS != 0 && self.plugged {
            let before = self.portsc & PLS;
            let after = value & PLS;
            self.portsc = (self.portsc & !PLS) | after;
            if after == 0 && before != 0 {
                self.portsc |= PLC;
            }
        }
        // Only a newly set change bit raises an event.
        if self.portsc & CHANGES & !pending != 0 {
            self.port_event(mem)?;
        }
        Ok(())
    }

    fn port_event(&mut self, mem: &File) -> io::Result<()> {
        if self.usbcmd & RUN == 0 || self.portsc & CHANGES == 0 {
            return Ok(());
        }
        self.usbsts |= PCD;
        let event = Trb {
            param: 1 << 24,
            status: SUCCESS << 24,
            control: PORT_EVENT << 10,
        };
        self.post(mem, event)
    }

    fn event_ring(&mut self, mem: &File) -> io::Result<()> {
        self.events = None;
        self.enqueue = 0;
        self.producer = true;
        let ram = mem.metadata()?.len();
        if self.erstsz == 0 || checked(ram, self.erstba, 16).is_err() {
            return Ok(());
        }
        let entry: [u8; 16] = read_at(mem, self.erstba)?;
        let mut base = [0; 8];
        base.copy_from_slice(entry.get(..8).ok_or_else(|| invalid("ERST"))?);
        let base = u64::from_le_bytes(base) & !0x3f;
        let size = u32::from(u16::from_le_bytes([
            entry.get(8).copied().unwrap_or_default(),
            entry.get(9).copied().unwrap_or_default(),
        ]));
        if size >= 16 && checked(ram, base, size as usize * 16).is_ok() {
            self.events = Some((base, size));
        }
        Ok(())
    }

    fn fault(&mut self) {
        self.usbsts |= HSE | HALTED;
        self.usbcmd &= !RUN;
        self.commands_running = false;
    }

    /// Post an event; a full ring drops it.
    fn post(&mut self, mem: &impl FileExt, event: Trb) -> io::Result<()> {
        let Some((base, size)) = self.events else {
            return Ok(());
        };
        let next = base + u64::from((self.enqueue + 1) % size) * 16;
        if next == self.erdp & !0xf {
            return Ok(());
        }
        let mut bytes = [0; 16];
        store(&mut bytes, 0, &event.param.to_le_bytes())?;
        store(&mut bytes, 8, &event.status.to_le_bytes())?;
        let control = event.control & !1 | u32::from(self.producer);
        store(&mut bytes, 12, &control.to_le_bytes())?;
        // A polling guest may consume the event as soon as cycle flips.
        publish(mem, base + u64::from(self.enqueue) * 16, bytes, 12)?;
        self.enqueue += 1;
        if self.enqueue == size {
            self.enqueue = 0;
            self.producer = !self.producer;
        }
        self.iman |= 1;
        self.usbsts |= EINT;
        self.erdp |= 8;
        Ok(())
    }

    fn doorbell(&mut self, index: usize, value: u32, mem: &File) -> io::Result<()> {
        if self.usbcmd & RUN == 0 || self.usbsts & HSE != 0 {
            return Ok(());
        }
        let target = (value & 0xff) as usize;
        match index {
            0 if target == 0 => self.run_commands(mem),
            1..=SLOTS => {
                self.transfers(index, target, mem)?;
                // Data the command produced may complete an IN transfer
                // already queued; a stopped IN ring waits for its doorbell.
                let waiting = self
                    .slots
                    .get(index - 1)
                    .and_then(|s| s.endpoints.get(BULK_IN))
                    .is_some_and(|e| e.state == RUNNING);
                if target == BULK_OUT && waiting {
                    self.transfers(index, BULK_IN, mem)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn run_commands(&mut self, mem: &File) -> io::Result<()> {
        self.commands_running = true;
        let ram = mem.metadata()?.len();
        for _ in 0..256 {
            let (addr, command) = match next(mem, ram, &mut self.commands)? {
                Ok(Some(found)) => found,
                Ok(None) => break,
                Err(()) => {
                    self.fault();
                    break;
                }
            };
            let (code, slot) = self.execute(command, mem, ram)?;
            let event = Trb {
                param: addr,
                status: code << 24,
                control: COMMAND_EVENT << 10 | (slot as u32) << 24,
            };
            self.post(mem, event)?;
        }
        Ok(())
    }

    /// The output device context of an enabled slot.
    fn output(&self, mem: &File, ram: u64, slot: usize) -> io::Result<Option<u64>> {
        let entry = self.dcbaap + slot as u64 * 8;
        if checked(ram, entry, 8).is_err() {
            return Ok(None);
        }
        let context = u64::from_le_bytes(read_at(mem, entry)?) & !0x3f;
        Ok((checked(ram, context, CONTEXT as usize * 32).is_ok()).then_some(context))
    }

    fn execute(&mut self, command: Trb, mem: &File, ram: u64) -> io::Result<(u32, usize)> {
        let id = (command.control >> 24) as usize;
        let dci = (command.control >> 16 & 0x1f) as usize;
        let flag = command.control & 1 << 9 != 0;
        if command.kind() == 9 {
            let Some(free) = self.slots.iter().position(|s| !s.enabled) else {
                return Ok((NO_SLOTS, 0));
            };
            if let Some(slot) = self.slots.get_mut(free) {
                *slot = Slot {
                    enabled: true,
                    ..Slot::default()
                };
            }
            return Ok((SUCCESS, free + 1));
        }
        if command.kind() == 23 {
            return Ok((SUCCESS, 0));
        }
        if !matches!(command.kind(), 10..=17) || id == 0 {
            return Ok((TRB_ERROR, id));
        }
        if !self.slots.get(id - 1).is_some_and(|s| s.enabled) {
            return Ok((SLOT_NOT_ENABLED, id));
        }
        if command.kind() == 10 {
            if let Some(slot) = self.slots.get_mut(id - 1) {
                *slot = Slot::default();
            }
            return Ok((SUCCESS, id));
        }
        let Some(output) = self.output(mem, ram, id)? else {
            return Ok((PARAMETER, id));
        };
        // Address Device speaks to the device.
        if command.kind() == 11 && !self.plugged {
            return Ok((TRANSACTION, id));
        }
        let code = match command.kind() {
            11 => self.address(mem, ram, id, output, command.param & !0xf, flag)?,
            12 => self.configure(mem, ram, id, output, command.param & !0xf, flag)?,
            13 => self.evaluate(mem, ram, output, command.param & !0xf)?,
            14..=16 => {
                let Some(endpoint) = self
                    .slots
                    .get_mut(id - 1)
                    .and_then(|s| s.endpoints.get_mut(dci))
                    .filter(|e| e.state != DISABLED)
                else {
                    return Ok((CONTEXT_STATE, id));
                };
                match command.kind() {
                    14 if endpoint.state != HALTED_EP => return Ok((CONTEXT_STATE, id)),
                    15 if endpoint.state == HALTED_EP => return Ok((CONTEXT_STATE, id)),
                    16 if endpoint.state != STOPPED => return Ok((CONTEXT_STATE, id)),
                    16 => {
                        endpoint.ring = Ring {
                            dequeue: command.param & !0xf,
                            cycle: command.param & 1 != 0,
                        };
                    }
                    _ => (),
                }
                endpoint.state = STOPPED;
                let endpoint = *endpoint;
                endpoint_context(mem, output, dci, endpoint)?;
                SUCCESS
            }
            _ => {
                // Reset Device returns the slot to the default state.
                if let Some(slot) = self.slots.get_mut(id - 1) {
                    for endpoint in slot.endpoints.iter_mut().skip(2) {
                        endpoint.state = DISABLED;
                    }
                }
                for dci in 2..=4 {
                    endpoint_context(mem, output, dci, Endpoint::default())?;
                }
                slot_state(mem, output, 1, 0)?;
                SUCCESS
            }
        };
        Ok((code, id))
    }

    fn address(
        &mut self,
        mem: &File,
        ram: u64,
        id: usize,
        output: u64,
        input: u64,
        block: bool,
    ) -> io::Result<u32> {
        if checked(ram, input, CONTEXT as usize * 3).is_err() {
            return Ok(PARAMETER);
        }
        let add = u32::from_le_bytes(read_at(mem, input + 4)?);
        if add & 3 != 3 {
            return Ok(PARAMETER);
        }
        let slot: [u8; 32] = read_at(mem, input + CONTEXT)?;
        let control: [u8; 32] = read_at(mem, input + CONTEXT * 2)?;
        mem.write_all_at(&slot, output)?;
        mem.write_all_at(&control, output + CONTEXT)?;
        let endpoint = Endpoint {
            state: RUNNING,
            ring: ring_of(&control),
        };
        if let Some(e) = self
            .slots
            .get_mut(id - 1)
            .and_then(|s| s.endpoints.get_mut(1))
        {
            *e = endpoint;
        }
        endpoint_context(mem, output, 1, endpoint)?;
        // Without a SET_ADDRESS, the slot stays at the default address.
        if block {
            slot_state(mem, output, 1, 0)?;
        } else {
            slot_state(mem, output, 2, id as u32)?;
        }
        Ok(SUCCESS)
    }

    fn configure(
        &mut self,
        mem: &File,
        ram: u64,
        id: usize,
        output: u64,
        input: u64,
        deconfigure: bool,
    ) -> io::Result<u32> {
        let address = id as u32;
        if deconfigure {
            for dci in 2..=4 {
                self.set_endpoint(mem, output, id, dci, Endpoint::default())?;
            }
            slot_state(mem, output, 2, address)?;
            return Ok(SUCCESS);
        }
        if checked(ram, input, CONTEXT as usize * 32).is_err() {
            return Ok(PARAMETER);
        }
        let drop = u32::from_le_bytes(read_at(mem, input)?);
        let add = u32::from_le_bytes(read_at(mem, input + 4)?);
        if (add | drop) & !0x1d != 0 {
            return Ok(PARAMETER);
        }
        for dci in 2..=4 {
            if drop & 1 << dci != 0 {
                self.set_endpoint(mem, output, id, dci, Endpoint::default())?;
            }
            if add & 1 << dci != 0 {
                let at = input + CONTEXT * (dci as u64 + 1);
                let context: [u8; 32] = read_at(mem, at)?;
                mem.write_all_at(&context, output + CONTEXT * dci as u64)?;
                let endpoint = Endpoint {
                    state: RUNNING,
                    ring: ring_of(&context),
                };
                self.set_endpoint(mem, output, id, dci, endpoint)?;
            }
        }
        if add & 1 != 0 {
            let slot: [u8; 12] = read_at(mem, input + CONTEXT)?;
            mem.write_all_at(&slot, output)?;
        }
        let configured = self
            .slots
            .get(id - 1)
            .is_some_and(|s| s.endpoints.iter().skip(2).any(|e| e.state != DISABLED));
        slot_state(mem, output, if configured { 3 } else { 2 }, address)?;
        Ok(SUCCESS)
    }

    fn set_endpoint(
        &mut self,
        mem: &File,
        output: u64,
        id: usize,
        dci: usize,
        endpoint: Endpoint,
    ) -> io::Result<()> {
        if let Some(e) = self
            .slots
            .get_mut(id - 1)
            .and_then(|s| s.endpoints.get_mut(dci))
        {
            *e = endpoint;
        }
        endpoint_context(mem, output, dci, endpoint)
    }

    fn evaluate(&mut self, mem: &File, ram: u64, output: u64, input: u64) -> io::Result<u32> {
        if checked(ram, input, CONTEXT as usize * 3).is_err() {
            return Ok(PARAMETER);
        }
        let add = u32::from_le_bytes(read_at(mem, input + 4)?);
        if add & 1 != 0 {
            let slot: [u8; 12] = read_at(mem, input + CONTEXT)?;
            mem.write_all_at(&slot, output)?;
        }
        if add & 2 != 0 {
            // Only the default control endpoint's packet size changes.
            let control: [u8; 4] = read_at(mem, input + CONTEXT * 2 + 4)?;
            mem.write_all_at(&control, output + CONTEXT + 4)?;
        }
        Ok(SUCCESS)
    }

    fn transfers(&mut self, id: usize, dci: usize, mem: &File) -> io::Result<()> {
        if !self.plugged {
            return Ok(());
        }
        let ram = mem.metadata()?.len();
        for _ in 0..64 {
            let Some(endpoint) = self
                .slots
                .get(id - 1)
                .filter(|s| s.enabled)
                .and_then(|s| s.endpoints.get(dci))
                .copied()
                .filter(|e| matches!(e.state, RUNNING | STOPPED))
            else {
                return Ok(());
            };
            // Ringing a stopped endpoint restarts it.
            if let Some(e) = self
                .slots
                .get_mut(id - 1)
                .and_then(|s| s.endpoints.get_mut(dci))
            {
                e.state = RUNNING;
            }
            if dci == BULK_IN && self.device.ready() == Ready::Pending {
                return Ok(());
            }
            let mut ring = endpoint.ring;
            let mut td = Td::new();
            loop {
                let (addr, entry) = match next(mem, ram, &mut ring)? {
                    Ok(Some(found)) => found,
                    Ok(None) => return Ok(()),
                    Err(()) => {
                        self.fault();
                        return Ok(());
                    }
                };
                let Some(slot) = td.trbs.get_mut(td.count) else {
                    self.fault();
                    return Ok(());
                };
                *slot = (addr, entry);
                td.count += 1;
                let end = if dci == 1 {
                    entry.kind() == STATUS_STAGE
                } else {
                    entry.control & CH == 0
                };
                if end {
                    break;
                }
            }
            let completed = match dci {
                1 => self.control_td(mem, ram, &mut td)?,
                BULK_OUT => self.out_td(mem, ram, &mut td)?,
                BULK_IN => self.in_td(mem, ram, &mut td)?,
                _ => None,
            };
            let Some(short) = completed else {
                // A stall halts the endpoint at this descriptor.
                self.halt(mem, id, dci, &td)?;
                return Ok(());
            };
            if let Some(e) = self
                .slots
                .get_mut(id - 1)
                .and_then(|s| s.endpoints.get_mut(dci))
            {
                e.ring = ring;
            }
            self.report(mem, id, dci, &td, short)?;
        }
        Ok(())
    }

    fn halt(&mut self, mem: &File, id: usize, dci: usize, td: &Td) -> io::Result<()> {
        let Some((addr, _)) = td.trbs.first().copied() else {
            return Ok(());
        };
        if let Some(e) = self
            .slots
            .get_mut(id - 1)
            .and_then(|s| s.endpoints.get_mut(dci))
        {
            e.state = HALTED_EP;
            let endpoint = *e;
            let ram = mem.metadata()?.len();
            if let Some(output) = self.output(mem, ram, id)? {
                endpoint_context(mem, output, dci, endpoint)?;
            }
        }
        let event = Trb {
            param: addr,
            status: STALL << 24,
            control: TRANSFER_EVENT << 10 | (dci as u32) << 16 | (id as u32) << 24,
        };
        self.post(mem, event)
    }

    /// Transfer events for the TRBs that ask for one. After a short packet
    /// the remaining TRBs moved nothing.
    fn report(
        &mut self,
        mem: &File,
        id: usize,
        dci: usize,
        td: &Td,
        short: bool,
    ) -> io::Result<()> {
        let mut shorted = false;
        for (n, addr, entry) in td.trbs() {
            let kind = entry.kind();
            let length = if matches!(kind, NORMAL | DATA) {
                entry.len()
            } else {
                0
            };
            let moved = td.moved.get(n).copied().unwrap_or_default();
            let residual = length - moved.min(length);
            let short_here = short && residual != 0 && !shorted;
            let code = if (shorted || short_here) && kind != STATUS_STAGE {
                SHORT
            } else {
                SUCCESS
            };
            if entry.control & IOC != 0 || short_here && entry.control & ISP != 0 {
                let event = Trb {
                    param: addr,
                    status: code << 24 | residual,
                    control: TRANSFER_EVENT << 10 | (dci as u32) << 16 | (id as u32) << 24,
                };
                self.post(mem, event)?;
            }
            shorted |= short_here;
        }
        Ok(())
    }

    /// A control descriptor; None stalls, Some(short) completes.
    fn control_td(&mut self, mem: &File, ram: u64, td: &mut Td) -> io::Result<Option<bool>> {
        let Some((_, setup)) = td.trbs.first().copied() else {
            return Ok(None);
        };
        if setup.kind() != SETUP || setup.control & IDT == 0 {
            return Ok(None);
        }
        let mut reply = [0; 256];
        let Some(available) = self.device.control(&setup.param.to_le_bytes(), &mut reply) else {
            return Ok(None);
        };
        let mut given = 0usize;
        let mut requested = 0usize;
        for n in 1..td.count {
            let Some((_, entry)) = td.trbs.get(n).copied() else {
                break;
            };
            if !matches!(entry.kind(), DATA | NORMAL) {
                continue;
            }
            let length = entry.len() as usize;
            requested += length;
            // Control OUT data is accepted and ignored.
            let count = if setup.param & 0x80 != 0 {
                let count = length.min(available - given.min(available));
                let part = reply
                    .get(given..given + count)
                    .ok_or_else(|| invalid("control data"))?;
                if checked(ram, entry.param, count).is_err() {
                    return Ok(None);
                }
                mem.write_all_at(part, entry.param)?;
                count
            } else {
                length
            };
            given += count;
            if let Some(moved) = td.moved.get_mut(n) {
                *moved = count as u32;
            }
        }
        Ok(Some(given < requested))
    }

    fn out_td(&mut self, mem: &File, ram: u64, td: &mut Td) -> io::Result<Option<bool>> {
        let mut chunk = [0; CHUNK];
        for n in 0..td.count {
            let Some((_, entry)) = td.trbs.get(n).copied() else {
                break;
            };
            if entry.kind() != NORMAL {
                continue;
            }
            let length = entry.len() as usize;
            if entry.control & IDT != 0 {
                let bytes = entry.param.to_le_bytes();
                let part = bytes.get(..length.min(8)).unwrap_or_default();
                if !self.device.receive(part)? {
                    return Ok(None);
                }
            } else {
                if checked(ram, entry.param, length).is_err() {
                    return Ok(None);
                }
                let mut done = 0;
                while done < length {
                    let count = (length - done).min(CHUNK);
                    let part = chunk.get_mut(..count).ok_or_else(|| invalid("chunk"))?;
                    mem.read_exact_at(part, entry.param + done as u64)?;
                    if !self.device.receive(part)? {
                        return Ok(None);
                    }
                    done += count;
                }
            }
            if let Some(moved) = td.moved.get_mut(n) {
                *moved = length as u32;
            }
        }
        self.device.received()?;
        Ok(Some(false))
    }

    fn in_td(&mut self, mem: &File, ram: u64, td: &mut Td) -> io::Result<Option<bool>> {
        if self.device.ready() == Ready::Stall {
            return Ok(None);
        }
        let mut chunk = [0; CHUNK];
        let mut ended = false;
        for n in 0..td.count {
            let Some((_, entry)) = td.trbs.get(n).copied() else {
                break;
            };
            if entry.kind() != NORMAL {
                continue;
            }
            let length = entry.len() as usize;
            if checked(ram, entry.param, length).is_err() {
                return Ok(None);
            }
            let mut done = 0;
            while done < length && !ended {
                let count = (length - done).min(CHUNK);
                let part = chunk.get_mut(..count).ok_or_else(|| invalid("chunk"))?;
                let produced = self.device.send(part)?;
                let filled = part.get(..produced).ok_or_else(|| invalid("chunk"))?;
                mem.write_all_at(filled, entry.param + done as u64)?;
                done += produced;
                ended = produced < count;
            }
            if let Some(moved) = td.moved.get_mut(n) {
                *moved = done as u32;
            }
        }
        self.device.sent();
        Ok(Some(ended))
    }
}

fn ring_of(context: &[u8; 32]) -> Ring {
    let mut bytes = [0; 8];
    if let Some(part) = context.get(8..16) {
        bytes.copy_from_slice(part);
    }
    let pointer = u64::from_le_bytes(bytes);
    Ring {
        dequeue: pointer & !0xf,
        cycle: pointer & 1 != 0,
    }
}

/// Write an endpoint's state and dequeue pointer into the output context.
fn endpoint_context(mem: &File, output: u64, dci: usize, endpoint: Endpoint) -> io::Result<()> {
    let at = output + CONTEXT * dci as u64;
    let first = u32::from_le_bytes(read_at(mem, at)?);
    mem.write_all_at(&((first & !7) | endpoint.state).to_le_bytes(), at)?;
    let pointer = endpoint.ring.dequeue | u64::from(endpoint.ring.cycle);
    mem.write_all_at(&pointer.to_le_bytes(), at + 8)
}

/// Write the slot state and device address into the output slot context.
fn slot_state(mem: &File, output: u64, state: u32, address: u32) -> io::Result<()> {
    let at = output + 12;
    mem.write_all_at(&(state << 27 | address & 0xff).to_le_bytes(), at)
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::block::Block;
    use std::fs;

    const BAR: u64 = 0xe001_0000;
    const DCBAA: u64 = 0x1000;
    const COMMANDS: u64 = 0x2000;
    const ERST: u64 = 0x3000;
    const EVENTS: u64 = 0x4000;
    const OUTPUT: u64 = 0x5000;
    const INPUT: u64 = 0x6000;
    const EP0: u64 = 0x7000;
    const RING_OUT: u64 = 0x8000;
    const RING_IN: u64 = 0x9000;
    const BUFFER: u64 = 0xa000;

    struct Rig {
        _dir: td_fs::TempDir,
        mem: File,
        hc: Controller,
        command: u64,
        event: u64,
        consumer: bool,
        rings: [u64; 5],
    }

    impl Rig {
        fn new() -> io::Result<Self> {
            let dir = td_fs::TempDir::new("td-vmm-xhci")?;
            let image = dir.path().join("disk");
            fs::write(
                &image,
                (0..8192).map(|n| (n / 512) as u8).collect::<Vec<_>>(),
            )?;
            let mem = File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(dir.path().join("ram"))?;
            mem.set_len(1 << 20)?;
            let device = Storage::new(Block::open(&image, false)?);
            let mut hc = Controller::new(device, 0x10_0000, BAR as u32);
            hc.config(4, &mut 6u16.to_le_bytes(), false)?;
            let mut rig = Self {
                _dir: dir,
                mem,
                hc,
                command: COMMANDS,
                event: EVENTS,
                consumer: true,
                rings: [0, EP0, 0, RING_IN, RING_OUT],
            };
            rig.mem.write_all_at(&OUTPUT.to_le_bytes(), DCBAA + 8)?;
            rig.mem.write_all_at(&EVENTS.to_le_bytes(), ERST)?;
            rig.mem.write_all_at(&16u32.to_le_bytes(), ERST + 8)?;
            rig.write(0x78, SLOTS as u32)?;
            rig.write(0x70, DCBAA as u32)?;
            rig.write(0x58, COMMANDS as u32 | 1)?;
            rig.write(0x1028, 1)?;
            rig.write(0x1038, EVENTS as u32)?;
            rig.write(0x1030, ERST as u32)?;
            rig.write(0x1020, 2)?;
            Ok(rig)
        }

        fn write(&mut self, offset: u64, value: u32) -> io::Result<()> {
            self.hc
                .access(BAR + offset, &mut value.to_le_bytes(), true, &self.mem)
        }

        fn read(&mut self, offset: u64) -> io::Result<u32> {
            let mut word = [0; 4];
            self.hc.access(BAR + offset, &mut word, false, &self.mem)?;
            Ok(u32::from_le_bytes(word))
        }

        fn put(&self, at: u64, param: u64, status: u32, control: u32) -> io::Result<()> {
            self.mem.write_all_at(&param.to_le_bytes(), at)?;
            self.mem.write_all_at(&status.to_le_bytes(), at + 8)?;
            self.mem.write_all_at(&(control | 1).to_le_bytes(), at + 12)
        }

        /// The next event, consumed and acknowledged.
        fn event(&mut self) -> io::Result<Option<Trb>> {
            let event = trb(&self.mem, self.event)?;
            if (event.control & 1 != 0) != self.consumer {
                return Ok(None);
            }
            self.event += 16;
            if self.event == EVENTS + 16 * 16 {
                self.event = EVENTS;
                self.consumer = !self.consumer;
            }
            self.write(0x1038, self.event as u32 | 8)?;
            Ok(Some(event))
        }

        fn command(&mut self, param: u64, control: u32) -> io::Result<Trb> {
            self.put(self.command, param, 0, control)?;
            self.command += 16;
            self.write(0x2000, 0)?;
            self.event()?.ok_or_else(|| invalid("no command event"))
        }

        /// Queue a TRB on an endpoint ring.
        fn queue(&mut self, dci: usize, param: u64, status: u32, control: u32) -> io::Result<u64> {
            let at = self.rings[dci];
            self.put(at, param, status, control)?;
            self.rings[dci] += 16;
            Ok(at)
        }

        fn endpoint_input(&self, dci: u64, kind: u32, ring: u64) -> io::Result<()> {
            let at = INPUT + CONTEXT * (dci + 1);
            self.mem
                .write_all_at(&((kind << 3 | 3 << 1) | 512 << 16).to_le_bytes(), at + 4)?;
            self.mem.write_all_at(&(ring | 1).to_le_bytes(), at + 8)
        }

        /// A running controller with the device addressed and configured.
        fn configured() -> io::Result<Self> {
            let mut rig = Self::new()?;
            rig.write(0x40, RUN | INTE)?;
            rig.event()?;
            rig.write(PORT as u64, PP | CSC | PR)?;
            rig.event()?;
            assert_eq!(rig.command(0, 9 << 10)?.control >> 24, 1);
            rig.mem.write_all_at(&3u32.to_le_bytes(), INPUT + 4)?;
            rig.endpoint_input(1, 4, EP0)?;
            rig.command(INPUT, 11 << 10 | 1 << 24)?;
            rig.mem.write_all_at(&[0; 64], INPUT)?;
            rig.mem.write_all_at(&0x19u32.to_le_bytes(), INPUT + 4)?;
            rig.endpoint_input(3, 6, RING_IN)?;
            rig.endpoint_input(4, 2, RING_OUT)?;
            let done = rig.command(INPUT, 12 << 10 | 1 << 24)?;
            assert_eq!(done.status >> 24, SUCCESS);
            Ok(rig)
        }
    }

    /// A pull is told to the driver once, answers nothing until it stops the
    /// endpoint, and refuses an address; the device plugged in again resets
    /// and transfers as a new one.
    #[test]
    fn a_pulled_device_disconnects_and_returns_as_a_new_one() -> io::Result<()> {
        let mut rig = Rig::configured()?;
        rig.write(PORT as u64, PP | CHANGES)?;
        let mem = rig.mem.try_clone()?;
        rig.hc.plug(true, &mem)?;
        assert!(rig.event()?.is_none(), "it was in already");
        rig.hc.plug(false, &mem)?;
        assert_eq!(rig.event()?.map(|e| e.kind()), Some(PORT_EVENT));
        assert_eq!(rig.read(PORT as u64)? & (CCS | PED | CSC), CSC);
        rig.queue(4, BUFFER, 31, NORMAL << 10 | IOC)?;
        rig.write(0x2004, 4)?;
        assert!(rig.event()?.is_none(), "a pulled device answered");
        let stopped = rig.command(0, 15 << 10 | 4 << 16 | 1 << 24)?;
        assert_eq!(stopped.status >> 24, SUCCESS);
        rig.write(PORT as u64, PP | CSC | PR)?;
        assert_eq!(rig.read(PORT as u64)? & (CCS | PED | PRC), 0);
        let absent = rig.command(INPUT, 11 << 10 | 1 << 24)?;
        assert_eq!(absent.status >> 24, TRANSACTION);
        // A controller reset keeps the port empty.
        rig.hc.plug(true, &mem)?;
        assert_eq!(rig.event()?.map(|e| e.kind()), Some(PORT_EVENT));
        assert_eq!(rig.read(PORT as u64)? & (CCS | PED | CSC), CCS | CSC);
        rig.write(PORT as u64, PP | CSC | PR)?;
        assert_eq!(rig.read(PORT as u64)? & (CCS | PED), CCS | PED);
        rig.hc.plug(false, &mem)?;
        rig.write(0x40, RESET)?;
        assert_eq!(rig.read(PORT as u64)? & (CCS | CSC), 0);
        Ok(())
    }

    #[test]
    fn the_port_resets_and_the_device_is_addressed() -> io::Result<()> {
        let mut rig = Rig::new()?;
        assert_eq!(rig.read(0x44)?, HALTED);
        assert_eq!(rig.read(PORT as u64)? & (CCS | PED | CSC), CCS | CSC);
        assert_eq!(rig.read(0x80)? & 0xff, 2);
        // Firmware reads the capability length and version narrowly.
        let mut length = [0xff];
        rig.hc.access(BAR, &mut length, false, &rig.mem)?;
        let mut version = [0xff; 2];
        rig.hc.access(BAR + 2, &mut version, false, &rig.mem)?;
        assert_eq!((length, version), ([0x40], [0, 1]));
        assert!(rig.event()?.is_none());
        rig.write(0x40, RUN | INTE)?;
        let change = rig.event()?.ok_or_else(|| invalid("no port event"))?;
        assert_eq!((change.kind(), change.param), (PORT_EVENT, 1 << 24));
        assert!(rig.hc.interrupt());
        rig.write(0x1020, 3)?;
        assert!(!rig.hc.interrupt());

        // Clearing the connect change raises nothing; a reset enables.
        rig.write(PORT as u64, PP | CSC)?;
        assert!(rig.event()?.is_none());
        rig.write(PORT as u64, PP | PR)?;
        assert_eq!(rig.event()?.map(|e| e.kind()), Some(PORT_EVENT));
        assert_eq!(rig.read(PORT as u64)? & (PED | PRC | PLS), PED | PRC);

        let enabled = rig.command(0, 9 << 10)?;
        assert_eq!(
            (enabled.kind(), enabled.status >> 24),
            (COMMAND_EVENT, SUCCESS)
        );
        assert_eq!(enabled.param, COMMANDS);
        assert_eq!(enabled.control >> 24, 1);
        // Block-set-address first keeps the default address.
        rig.mem.write_all_at(&3u32.to_le_bytes(), INPUT + 4)?;
        rig.endpoint_input(1, 4, EP0)?;
        let blocked = rig.command(INPUT, 11 << 10 | 1 << 9 | 1 << 24)?;
        assert_eq!(blocked.status >> 24, SUCCESS);
        assert_eq!(u32::from_le_bytes(read_at(&rig.mem, OUTPUT + 12)?), 1 << 27);
        rig.command(INPUT, 11 << 10 | 1 << 24)?;
        assert_eq!(
            u32::from_le_bytes(read_at(&rig.mem, OUTPUT + 12)?),
            2 << 27 | 1
        );
        assert_eq!(
            u32::from_le_bytes(read_at(&rig.mem, OUTPUT + 32)?) & 7,
            RUNNING
        );

        // GET_DESCRIPTOR(device) over a setup, data and status descriptor.
        let setup = u64::from_le_bytes([0x80, 6, 0, 1, 0, 0, 18, 0]);
        rig.queue(1, setup, 8, SETUP << 10 | IDT | 3 << 16)?;
        rig.queue(1, BUFFER, 64, DATA << 10 | 1 << 16 | ISP)?;
        let status = rig.queue(1, 0, 0, STATUS_STAGE << 10 | IOC)?;
        rig.write(0x2004, 1)?;
        let short = rig.event()?.ok_or_else(|| invalid("no short event"))?;
        assert_eq!((short.status >> 24, short.status & 0xff_ffff), (SHORT, 46));
        let done = rig.event()?.ok_or_else(|| invalid("no status event"))?;
        assert_eq!((done.param, done.status >> 24), (status, SUCCESS));
        assert_eq!(done.control >> 16 & 0x1f, 1);
        assert_eq!(read_at::<4>(&rig.mem, BUFFER)?, [18, 1, 0, 2]);

        // Other slots and unknown commands fail.
        assert_eq!(
            rig.command(0, 13 << 10 | 3 << 24)?.status >> 24,
            SLOT_NOT_ENABLED
        );
        assert_eq!(rig.command(0, 40 << 10)?.status >> 24, TRB_ERROR);
        assert_eq!(rig.command(0, 23 << 10)?.status >> 24, SUCCESS);
        Ok(())
    }

    #[test]
    fn bulk_rings_carry_a_command_its_data_and_status() -> io::Result<()> {
        let mut rig = Rig::configured()?;
        assert_eq!(u32::from_le_bytes(read_at(&rig.mem, OUTPUT + 12)?) >> 27, 3);
        let mut cbw = [0u8; 31];
        cbw[..4].copy_from_slice(b"USBC");
        cbw[4] = 9;
        cbw[8..12].copy_from_slice(&1024u32.to_le_bytes());
        cbw[12] = 0x80;
        cbw[14] = 10;
        cbw[15..25].copy_from_slice(&[0x28, 0, 0, 0, 0, 3, 0, 0, 2, 0]);
        rig.mem.write_all_at(&cbw, BUFFER)?;
        // The data transfer is queued before the command arrives.
        rig.queue(3, BUFFER + 0x100, 512, NORMAL << 10 | CH | ISP)?;
        rig.queue(3, BUFFER + 0x800, 512, NORMAL << 10 | ISP | IOC)?;
        rig.write(0x2004, 3)?;
        assert!(rig.event()?.is_none());
        let sent = rig.queue(4, BUFFER, 31, NORMAL << 10 | IOC)?;
        rig.write(0x2004, 4)?;
        let out = rig.event()?.ok_or_else(|| invalid("no OUT event"))?;
        assert_eq!((out.param, out.status >> 24), (sent, SUCCESS));
        assert_eq!(out.control >> 16 & 0x1f, 4);
        let data = rig.event()?.ok_or_else(|| invalid("no IN event"))?;
        assert_eq!((data.status >> 24, data.status & 0xff_ffff), (SUCCESS, 0));
        assert_eq!(read_at::<1>(&rig.mem, BUFFER + 0x100)?, [3]);
        assert_eq!(read_at::<1>(&rig.mem, BUFFER + 0x800)?, [4]);
        rig.queue(3, BUFFER + 0x200, 13, NORMAL << 10 | IOC)?;
        rig.write(0x2004, 3)?;
        assert_eq!(rig.event()?.map(|e| e.status), Some(SUCCESS << 24));
        assert_eq!(read_at::<13>(&rig.mem, BUFFER + 0x200)?[..5], *b"USBS\x09");

        // A malformed wrapper stalls IN until reset and a new dequeue.
        let bad = rig.queue(4, BUFFER, 30, NORMAL << 10 | IOC)?;
        rig.write(0x2004, 4)?;
        rig.event()?;
        let stalled = rig.queue(3, BUFFER + 0x200, 13, NORMAL << 10 | IOC)?;
        rig.write(0x2004, 3)?;
        let stall = rig.event()?.ok_or_else(|| invalid("no stall"))?;
        assert_eq!((stall.param, stall.status >> 24), (stalled, STALL));
        assert_ne!(bad, stalled);
        assert_eq!(
            u32::from_le_bytes(read_at(&rig.mem, OUTPUT + 96)?) & 7,
            HALTED_EP
        );
        let mut reply = [0; 8];
        rig.hc
            .device
            .control(&[0x21, 0xff, 0, 0, 0, 0, 0, 0], &mut reply);
        assert_eq!(
            rig.command(0, 14 << 10 | 3 << 16 | 1 << 24)?.status >> 24,
            SUCCESS
        );
        let resume = rig.rings[3];
        let moved = rig.command(resume | 1, 16 << 10 | 3 << 16 | 1 << 24)?;
        assert_eq!(moved.status >> 24, SUCCESS);
        assert_eq!(
            u64::from_le_bytes(read_at(&rig.mem, OUTPUT + 104)?),
            resume | 1
        );
        Ok(())
    }

    #[test]
    fn slot_and_endpoint_commands_follow_their_states() -> io::Result<()> {
        let mut rig = Rig::configured()?;
        let in_state = |rig: &Rig| -> io::Result<u32> {
            Ok(u32::from_le_bytes(read_at(&rig.mem, OUTPUT + 96)?) & 7)
        };
        // Setting a running ring's dequeue pointer is refused; stopping
        // records where the ring stands.
        let code = |e: Trb| e.status >> 24;
        assert_eq!(
            code(rig.command(RING_IN | 1, 16 << 10 | 3 << 16 | 1 << 24)?),
            CONTEXT_STATE
        );
        assert_eq!(code(rig.command(0, 15 << 10 | 3 << 16 | 1 << 24)?), SUCCESS);
        assert_eq!(in_state(&rig)?, STOPPED);
        assert_eq!(
            u64::from_le_bytes(read_at(&rig.mem, OUTPUT + 104)?),
            RING_IN | 1
        );
        // The OUT doorbell leaves the stopped IN ring alone.
        rig.queue(3, BUFFER + 0x200, 13, NORMAL << 10 | IOC)?;
        let mut cbw = [0u8; 31];
        cbw[..4].copy_from_slice(b"USBC");
        cbw[14] = 6;
        rig.mem.write_all_at(&cbw, BUFFER)?;
        rig.queue(4, BUFFER, 31, NORMAL << 10 | IOC)?;
        rig.write(0x2004, 4)?;
        assert_eq!(rig.event()?.map(|e| e.control >> 16 & 0x1f), Some(4));
        assert!(rig.event()?.is_none());
        rig.write(0x2004, 3)?;
        assert_eq!(rig.event()?.map(|e| e.control >> 16 & 0x1f), Some(3));
        assert_eq!(read_at::<4>(&rig.mem, BUFFER + 0x200)?, *b"USBS");

        // A link TRB carries the ring on, toggling the producer cycle.
        let link = rig.rings[3];
        rig.put(link, RING_IN, 0, LINK << 10 | 2)?;
        rig.rings[3] = RING_IN;
        let mut zeroes = [0; 64];
        zeroes[12] = 1;
        rig.mem.write_all_at(&zeroes[..16], RING_IN)?;
        // The first TRB after the link still has the old cycle bit.
        rig.write(0x2004, 3)?;
        assert!(rig.event()?.is_none());

        // Evaluate Context changes the control endpoint's packet size.
        rig.mem.write_all_at(&2u32.to_le_bytes(), INPUT + 4)?;
        rig.mem
            .write_all_at(&(9u32 << 16).to_le_bytes(), INPUT + CONTEXT * 2 + 4)?;
        assert_eq!(code(rig.command(INPUT, 13 << 10 | 1 << 24)?), SUCCESS);
        assert_eq!(u32::from_le_bytes(read_at(&rig.mem, OUTPUT + 36)?) >> 16, 9);
        // Deconfiguring and resetting the device return it to fewer states.
        assert_eq!(
            code(rig.command(INPUT, 12 << 10 | 1 << 9 | 1 << 24)?),
            SUCCESS
        );
        assert_eq!(
            u32::from_le_bytes(read_at(&rig.mem, OUTPUT + 12)?),
            2 << 27 | 1
        );
        assert_eq!(in_state(&rig)?, DISABLED);
        assert_eq!(
            code(rig.command(0, 15 << 10 | 3 << 16 | 1 << 24)?),
            CONTEXT_STATE
        );
        assert_eq!(code(rig.command(0, 17 << 10 | 1 << 24)?), SUCCESS);
        assert_eq!(u32::from_le_bytes(read_at(&rig.mem, OUTPUT + 12)?), 1 << 27);
        // Disabling the slot needs no context and frees it.
        rig.mem
            .write_all_at(&0xff_ffffu64.to_le_bytes(), DCBAA + 8)?;
        assert_eq!(code(rig.command(0, 10 << 10 | 1 << 24)?), SUCCESS);
        assert_eq!(
            code(rig.command(0, 15 << 10 | 1 << 16 | 1 << 24)?),
            SLOT_NOT_ENABLED
        );
        assert_eq!(rig.command(0, 9 << 10)?.control >> 24, 1);

        // Writing PED disables the port.
        rig.write(PORT as u64, PP | PED)?;
        assert_eq!(rig.read(PORT as u64)? & PED, 0);
        Ok(())
    }

    #[test]
    fn faults_and_a_full_event_ring_are_contained() -> io::Result<()> {
        let mut rig = Rig::configured()?;
        // An endpoint ring outside guest RAM is a host system error.
        rig.mem.write_all_at(&[0; 32], INPUT)?;
        rig.mem.write_all_at(&8u32.to_le_bytes(), INPUT + 4)?;
        rig.endpoint_input(3, 6, 0xff_0000)?;
        rig.command(INPUT, 12 << 10 | 1 << 24)?;
        rig.write(0x2004, 3)?;
        rig.hc.device.received()?;
        assert_eq!(rig.read(0x44)? & (HSE | HALTED), 0);
        rig.queue(4, BUFFER, 31, NORMAL << 10 | IOC)?;
        let mut cbw = [0u8; 31];
        cbw[..4].copy_from_slice(b"USBC");
        cbw[14] = 6;
        rig.mem.write_all_at(&cbw, BUFFER)?;
        rig.write(0x2004, 4)?;
        assert_eq!(rig.read(0x44)? & (HSE | HALTED), HSE | HALTED);
        assert_eq!(rig.read(0x40)? & RUN, 0);

        // A full event ring keeps one slot free and drops the rest.
        let mut rig = Rig::new()?;
        rig.write(0x40, RUN)?;
        for _ in 0..20 {
            rig.put(rig.command, 0, 0, 23 << 10)?;
            rig.command += 16;
        }
        rig.write(0x2000, 0)?;
        let mut seen = 0;
        while rig.event()?.is_some() {
            seen += 1;
        }
        assert_eq!(seen, 15);

        // An abort's high dword leaves the ring's address alone.
        rig.write(0x58, 4)?;
        rig.write(0x5c, 0)?;
        rig.write(0x58, COMMANDS as u32 | 1)?;
        rig.write(0x5c, 1)?;
        assert_eq!(rig.hc.commands.dequeue, COMMANDS | 1 << 32);
        rig.write(0x58, 4)?;
        rig.write(0x5c, 0)?;
        assert_eq!(rig.hc.commands.dequeue, COMMANDS | 1 << 32);
        Ok(())
    }

    #[test]
    fn stopping_the_command_ring_and_resetting_the_controller() -> io::Result<()> {
        let mut rig = Rig::new()?;
        rig.write(0x40, RUN)?;
        rig.event()?;
        rig.command(0, 23 << 10)?;
        assert_eq!(rig.read(0x58)?, 8);
        rig.write(0x58, 4)?;
        let stopped = rig.event()?.ok_or_else(|| invalid("no stop event"))?;
        assert_eq!(stopped.status >> 24, RING_STOPPED);
        assert_eq!(rig.read(0x58)?, 0);
        rig.write(0x40, 0)?;
        assert_eq!(rig.read(0x44)? & HALTED, HALTED);
        rig.write(0x40, RESET)?;
        assert_eq!((rig.read(0x40)?, rig.read(0x70)?), (0, 0));
        assert_eq!(rig.read(PORT as u64)? & CSC, CSC);
        // Doorbells do nothing while halted.
        rig.write(0x2000, 0)?;
        assert_eq!(rig.read(0x58)?, 0);
        Ok(())
    }

    #[test]
    fn a_polling_guest_never_takes_half_an_event() -> io::Result<()> {
        let mut rig = Rig::new()?;
        let mem = crate::virtio::torn::Polled::new(0x8000);
        // Into the second lap, where the cycle to wait for is clear.
        for n in 0..18u32 {
            let at = EVENTS + u64::from(n % 16) * 16;
            let last = EVENTS + u64::from((n + 15) % 16) * 16;
            rig.write(0x1038, last as u32)?;
            let event = Trb {
                param: 0x0102_0304_0506_0708 + u64::from(n),
                status: SHORT << 24 | n,
                control: TRANSFER_EVENT << 10 | n << 16 | (n + 1) << 24,
            };
            let mut whole = event.param.to_le_bytes().to_vec();
            whole.extend(event.status.to_le_bytes());
            whole.extend((event.control | u32::from(n < 16)).to_le_bytes());
            mem.wait(at + 12, n < 16);
            rig.hc.post(&mem, event)?;
            assert_eq!(mem.whole(), Some(whole), "{n}");
        }
        Ok(())
    }

    #[test]
    fn an_entry_given_away_during_the_read_is_taken_whole_or_later() -> io::Result<()> {
        let mut new = [0; 16];
        store(&mut new, 0, &BUFFER.to_le_bytes())?;
        store(&mut new, 8, &512u32.to_le_bytes())?;
        store(&mut new, 12, &(NORMAL << 10 | IOC | 1).to_le_bytes())?;
        let mut taken = 0;
        for during in 0..3 {
            let mem = crate::virtio::torn::Posted {
                old: [0xee; 16],
                new,
                owner: 12,
                during,
                reads: Default::default(),
            };
            let mut ring = Ring {
                dequeue: 0,
                cycle: true,
            };
            let found = next(&mem, 16, &mut ring)?.map_err(|()| invalid("outside RAM"))?;
            let Some((at, entry)) = found else {
                assert_eq!(ring.dequeue, 0);
                continue;
            };
            taken += 1;
            assert_eq!(at, 0);
            assert_eq!(
                (entry.param, entry.status, entry.control),
                (BUFFER, 512, NORMAL << 10 | IOC | 1),
                "{during}"
            );
        }
        assert_eq!(taken, 1);
        Ok(())
    }
}
