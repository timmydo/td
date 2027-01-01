//! AHCI 1.3 SATA host bus adapter with one port: a 512-byte disk or an
//! ATAPI optical drive.
use crate::disk_health::Health;
use crate::{
    block::Block,
    invalid,
    optical::{Drive, Reply},
    virtio::{checked, read_at, store, value},
};
use std::{fs::File, io, os::unix::fs::FileExt};

const BAR_BYTES: u32 = 0x1000;
const SECTOR: u64 = 512;
const CHUNK: usize = 4096;
const ZERO: [u8; CHUNK] = [0; CHUNK];
// DRDY and DSC, with ERR for a failed command.
const READY: u8 = 0x50;
const FAILED: u8 = 0x51;
const ABORTED: u8 = 0x04;
const BUSY: u32 = 0x80;
// Port interrupt status: register FIS, PIO setup FIS, host bus fatal and
// task file error.
const DHRS: u32 = 1;
const PSS: u32 = 1 << 1;
const HBFS: u32 = 1 << 29;
const TFES: u32 = 1 << 30;
const PORT_IRQS: u32 = 0xfdc0_00ff;
// PxCMD: start, spin-up, power-on, FIS receive, and the running mirrors.
const ST: u32 = 1;
const CLO: u32 = 1 << 3;
const FRE: u32 = 1 << 4;
const FR: u32 = 1 << 14;
const CR: u32 = 1 << 15;
const SIGNATURE: u32 = 0x101;
const PACKET_SIGNATURE: u32 = 0xeb14_0101;
// Device present with an active Gen1 link.
const LINK_UP: u32 = 0x113;

enum Attached {
    Disk(Block),
    Optical(Drive),
}

#[derive(Default)]
struct Port {
    clb: u64,
    fb: u64,
    is: u32,
    ie: u32,
    cmd: u32,
    tfd: u32,
    sig: u32,
    ssts: u32,
    sctl: u32,
    serr: u32,
    ci: u32,
    /// The device's signature FIS awaits FIS reception.
    greeting: bool,
    /// A failed command stopped the port until the host clears start.
    halted: bool,
    /// The device never ends the command it has now.
    stuck: bool,
}

pub(super) struct Controller {
    device: Attached,
    /// The sense key and code of the last failed packet command.
    sense: (u8, u8),
    low_end: usize,
    command: u16,
    bar: u32,
    interrupts: bool,
    port: Port,
    write_cache: bool,
    health: Option<Health>,
}

/// How a command ends, with the data bytes it moved.
struct Outcome {
    status: u8,
    error: u8,
    bytes: u32,
    pio_in: bool,
}

impl Outcome {
    fn done(bytes: u32) -> Self {
        Self {
            status: READY,
            error: 0,
            bytes,
            pio_in: false,
        }
    }
    fn aborted() -> Self {
        Self {
            status: FAILED,
            error: ABORTED,
            bytes: 0,
            pio_in: false,
        }
    }
}

/// Identify strings swap each byte pair and pad with spaces.
fn text(words: &mut [u8], at: usize, width: usize, value: &[u8]) -> io::Result<()> {
    let field = words
        .get_mut(at * 2..(at + width) * 2)
        .ok_or_else(|| invalid("identify field"))?;
    field.fill(b' ');
    for (n, byte) in value.iter().take_while(|b| **b != 0).enumerate() {
        if let Some(slot) = field.get_mut(n ^ 1) {
            *slot = *byte;
        }
    }
    Ok(())
}

fn word(words: &mut [u8], at: usize, value: u16) -> io::Result<()> {
    store(words, at * 2, &value.to_le_bytes())
}

/// IDENTIFY PACKET DEVICE for a removable CD-ROM with 12-byte packets.
fn packet_identity(page: &mut [u8]) -> io::Result<()> {
    word(page, 0, 0x85c0)?;
    text(page, 10, 10, b"td-vmm-cdrom")?;
    text(page, 23, 4, b"1.0")?;
    text(page, 27, 20, b"td-vmm SATA CD-ROM")?;
    // LBA, DMA and IORDY.
    word(page, 49, 0x0b00)?;
    word(page, 53, 0x0006)?;
    word(page, 63, 0x0007)?;
    word(page, 64, 0x0003)?;
    for at in 65..=68 {
        word(page, at, 120)?;
    }
    word(page, 76, 0x0002)?;
    word(page, 80, 0x01f0)?;
    // The PACKET feature set; words 83, 84 and 87 mark 82 to 87 valid.
    word(page, 82, 0x0010)?;
    word(page, 83, 0x4000)?;
    word(page, 84, 0x4000)?;
    word(page, 85, 0x0010)?;
    word(page, 87, 0x4000)?;
    word(page, 88, 0x203f)
}

impl Controller {
    pub(super) fn new(disk: Block, low_end: usize, bar: u32) -> Self {
        Self::attach(Attached::Disk(disk), low_end, bar)
    }

    /// An ATAPI optical drive in place of the disk.
    pub(super) fn optical(drive: Drive, low_end: usize, bar: u32) -> Self {
        Self::attach(Attached::Optical(drive), low_end, bar)
    }

    fn attach(device: Attached, low_end: usize, bar: u32) -> Self {
        let mut controller = Self {
            device,
            sense: (0, 0),
            low_end,
            command: 0,
            bar,
            interrupts: false,
            port: Port::default(),
            write_cache: true,
            health: None,
        };
        controller.reset();
        controller
    }

    fn reset(&mut self) {
        self.interrupts = false;
        self.write_cache = true;
        self.port = Port {
            clb: self.port.clb,
            fb: self.port.fb,
            ..Port::default()
        };
        self.link_up();
    }

    /// The device answers a link reset once the host receives FISes.
    fn link_up(&mut self) {
        self.port.ssts = LINK_UP;
        self.port.tfd = BUSY;
        self.port.sig = u32::MAX;
        self.port.greeting = true;
        self.sense = (0, 0);
    }

    /// Whether it has one: an optical drive does not.
    pub(super) fn set_health(&mut self, health: Health) -> bool {
        let disk = matches!(self.device, Attached::Disk(_));
        self.health = disk.then_some(health);
        disk
    }

    pub(super) fn interrupt(&self) -> bool {
        self.command & 0x400 == 0 && self.interrupts && self.port.is & self.port.ie != 0
    }

    fn flush(&self) -> bool {
        match &self.device {
            Attached::Disk(disk) => !disk.writable() || disk.image().sync_data().is_ok(),
            Attached::Optical(_) => true,
        }
    }

    /// The register FIS values a device of this kind signs with.
    fn signature(&self) -> (u64, u32) {
        match self.device {
            Attached::Disk(_) => (1, SIGNATURE),
            Attached::Optical(_) => (0xeb_1401, PACKET_SIGNATURE),
        }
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
                (0x24, 4) => self.bar = value(data)? & !(BAR_BYTES - 1),
                _ => (),
            }
            return Ok(());
        }
        let mut cfg = [0; 256];
        store(&mut cfg, 0, &0x2922_8086u32.to_le_bytes())?;
        store(&mut cfg, 4, &self.command.to_le_bytes())?;
        store(
            &mut cfg,
            6,
            &(u16::from(self.interrupts && self.port.is & self.port.ie != 0) << 3).to_le_bytes(),
        )?;
        store(&mut cfg, 8, &0x0106_0102u32.to_le_bytes())?;
        store(&mut cfg, 0x24, &self.bar.to_le_bytes())?;
        store(&mut cfg, 0x2c, &0x1100_1af4u32.to_le_bytes())?;
        store(&mut cfg, 0x3c, &[crate::virtio::IRQ, 1])?;
        if let Some(slice) = cfg.get(offset..).and_then(|b| b.get(..data.len())) {
            data.copy_from_slice(slice);
        }
        Ok(())
    }

    pub(super) fn defer_write(&self, offset: usize) -> bool {
        offset == 0x138 && self.port.cmd & ST != 0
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
        if data.len() != 4 || !offset.is_multiple_of(4) {
            data.fill(0);
            return Ok(());
        }
        if write {
            self.write(offset as usize, value(data)?, mem)
        } else {
            data.copy_from_slice(&self.read(offset as usize).to_le_bytes());
            Ok(())
        }
    }

    fn read(&self, offset: usize) -> u32 {
        let port = &self.port;
        match offset {
            // 64-bit addressing, command list override, Gen1, AHCI only,
            // 32 command slots and one port.
            0x00 => 1 << 31 | 1 << 24 | 1 << 20 | 1 << 18 | 31 << 8,
            0x04 => 1 << 31 | u32::from(self.interrupts) << 1,
            0x08 => u32::from(port.is & port.ie != 0),
            0x0c => 1,
            0x10 => 0x0001_0300,
            0x100 => port.clb as u32,
            0x104 => (port.clb >> 32) as u32,
            0x108 => port.fb as u32,
            0x10c => (port.fb >> 32) as u32,
            0x110 => port.is,
            0x114 => port.ie,
            0x118 => port.cmd,
            0x120 => port.tfd,
            0x124 => port.sig,
            0x128 => port.ssts,
            0x12c => port.sctl,
            0x130 => port.serr,
            0x138 => port.ci,
            _ => 0,
        }
    }

    fn write(&mut self, offset: usize, value: u32, mem: &File) -> io::Result<()> {
        let low = |field: u64, mask: u32| (field & !0xffff_ffff) | u64::from(value & mask);
        let high = |field: u64| (field & 0xffff_ffff) | u64::from(value) << 32;
        match offset {
            0x04 if value & 1 != 0 => self.reset(),
            0x04 => self.interrupts = value & 2 != 0,
            0x100 => self.port.clb = low(self.port.clb, !0x3ff),
            0x104 => self.port.clb = high(self.port.clb),
            0x108 => self.port.fb = low(self.port.fb, !0xff),
            0x10c => self.port.fb = high(self.port.fb),
            0x110 => self.port.is &= !value,
            0x114 => self.port.ie = value & PORT_IRQS,
            0x118 => self.command_port(value, mem)?,
            0x12c => self.control(value, mem)?,
            0x130 => self.port.serr &= !value,
            0x138 if self.port.cmd & ST != 0 => {
                self.port.ci |= value;
                self.process(mem)?;
            }
            _ => (),
        }
        Ok(())
    }

    fn command_port(&mut self, value: u32, mem: &File) -> io::Result<()> {
        if value & CLO != 0 {
            self.port.tfd &= !0x88;
        }
        // Start, spin-up, power-on and FIS receive are writable; the
        // running bits mirror start and FIS receive. Clearing start also
        // drops the commands left issued after an error.
        self.port.cmd = value & (ST | 2 | 4 | FRE);
        if self.port.cmd & ST != 0 {
            self.port.cmd |= CR;
        } else {
            self.port.ci = 0;
            self.port.halted = false;
        }
        if self.port.cmd & FRE != 0 {
            self.port.cmd |= FR;
        }
        self.greet(mem)
    }

    /// PxSCTL.DET 1 holds COMRESET and 4 takes the PHY offline; returning
    /// it to 0 brings the link up.
    fn control(&mut self, value: u32, mem: &File) -> io::Result<()> {
        let before = self.port.sctl & 0xf;
        self.port.sctl = value & 0xfff;
        match (before, value & 0xf) {
            (_, detect @ (1 | 4)) => {
                self.port.ssts = if detect == 4 { 4 } else { 0 };
                self.port.tfd = BUSY;
                self.port.sig = u32::MAX;
                self.port.ci = 0;
                self.port.halted = false;
            }
            (1 | 4, 0) => {
                self.link_up();
                self.greet(mem)?;
            }
            _ => (),
        }
        Ok(())
    }

    /// Deliver the signature register FIS after a reset.
    fn greet(&mut self, mem: &File) -> io::Result<()> {
        if !self.port.greeting || self.port.cmd & FRE == 0 || self.port.ssts != LINK_UP {
            return Ok(());
        }
        let (lba, signature) = self.signature();
        if self.register(mem, READY, 1, lba, 1)? {
            self.port.greeting = false;
            self.port.sig = signature;
        }
        Ok(())
    }

    /// Post a device-to-host register FIS and its task file; false after
    /// a fatal error.
    fn register(
        &mut self,
        mem: &File,
        status: u8,
        error: u8,
        lba: u64,
        count: u16,
    ) -> io::Result<bool> {
        let mut fis = [0; 20];
        store(&mut fis, 0, &[0x34, 0x40, status, error])?;
        store(&mut fis, 4, lba.to_le_bytes().get(..3).unwrap_or_default())?;
        store(&mut fis, 8, lba.to_le_bytes().get(3..6).unwrap_or_default())?;
        store(&mut fis, 12, &count.to_le_bytes())?;
        if !self.receive(mem, 0x40, &fis)? {
            return Ok(false);
        }
        self.port.tfd = u32::from(error) << 8 | u32::from(status);
        if status & 1 != 0 {
            // The port stops until the host restarts it.
            self.port.is |= DHRS | TFES;
            self.port.halted = true;
        } else {
            self.port.is |= DHRS;
        }
        Ok(true)
    }

    /// Write a FIS into the received-FIS area while reception is enabled;
    /// false after a fatal error.
    fn receive(&mut self, mem: &File, at: u64, fis: &[u8]) -> io::Result<bool> {
        if self.port.cmd & FRE == 0 {
            return Ok(true);
        }
        let ram = mem.metadata()?.len();
        if checked(ram, self.port.fb, 256).is_err() {
            self.fatal();
            return Ok(false);
        }
        mem.write_all_at(fis, self.port.fb + at)?;
        Ok(true)
    }

    fn fatal(&mut self) {
        self.port.is |= HBFS;
        self.port.ci = 0;
        self.port.tfd = u32::from(ABORTED) << 8 | u32::from(FAILED);
    }

    fn process(&mut self, mem: &File) -> io::Result<()> {
        while self.port.cmd & ST != 0 && self.port.ci != 0 && !self.port.halted {
            let slot = self.port.ci.trailing_zeros();
            self.execute(slot, mem)?;
            if std::mem::take(&mut self.port.stuck) {
                // Until the host stops the port or resets the link.
                self.port.halted = true;
                return Ok(());
            }
            self.port.ci &= !(1 << slot);
        }
        Ok(())
    }

    fn execute(&mut self, slot: u32, mem: &File) -> io::Result<()> {
        let ram = mem.metadata()?.len();
        let header_at = self.port.clb + u64::from(slot) * 32;
        if checked(ram, header_at, 32).is_err() {
            self.fatal();
            return Ok(());
        }
        let header: [u8; 16] = read_at(mem, header_at)?;
        let dword = |n: usize| -> u32 {
            let mut bytes = [0; 4];
            if let Some(part) = header.get(n * 4..n * 4 + 4) {
                bytes.copy_from_slice(part);
            }
            u32::from_le_bytes(bytes)
        };
        let entries = u64::from(dword(0) >> 16);
        let table = u64::from(dword(2) & !0x7f) | u64::from(dword(3)) << 32;
        if checked(ram, table, 0x80 + entries as usize * 16).is_err() {
            self.fatal();
            return Ok(());
        }
        let fis: [u8; 20] = read_at(mem, table)?;
        let byte = |n: usize| fis.get(n).copied().unwrap_or_default();
        if byte(0) != 0x27 {
            self.fatal();
            return Ok(());
        }
        if byte(1) & 0x80 == 0 {
            // A device control FIS: releasing soft reset answers with the
            // signature.
            mem.write_all_at(&0u32.to_le_bytes(), header_at + 4)?;
            if byte(15) & 4 == 0 {
                self.sense = (0, 0);
                let (lba, _) = self.signature();
                return self.register(mem, READY, 1, lba, 1).map(drop);
            }
            return Ok(());
        }
        let lba48 =
            u64::from_le_bytes([byte(4), byte(5), byte(6), byte(8), byte(9), byte(10), 0, 0]);
        let lba28 = (lba48 & 0xff_ffff) | u64::from(byte(7) & 0xf) << 24;
        let count48 = match u16::from_le_bytes([byte(12), byte(13)]) {
            0 => 0x1_0000,
            n => u64::from(n),
        };
        let count28 = match byte(12) {
            0 => 256,
            n => u64::from(n),
        };
        let prd = Prd {
            table,
            entries,
            ram,
        };
        if matches!(self.device, Attached::Optical(_)) {
            let (outcome, lba, count) = self.packet(mem, prd, byte(2), byte(3))?;
            return self.finish(mem, header_at, outcome, lba, count);
        }
        let outcome = match byte(2) {
            0xec => {
                let mut page = [0; SECTOR as usize];
                self.identify(&mut page)?;
                let mut outcome = self.copy_out(mem, prd, &page)?;
                outcome.pio_in = true;
                outcome
            }
            // Every general-purpose log reads as empty, so none is supported.
            0x2f | 0x47 => {
                let len = u64::from(u16::from_le_bytes([byte(12), byte(13)])) * SECTOR;
                let moved = prd.walk(mem, len, |addr, n| {
                    let mut at = 0;
                    while at < n {
                        let part = (n - at).min(CHUNK);
                        mem.write_all_at(ZERO.get(..part).unwrap_or_default(), addr + at as u64)?;
                        at += part;
                    }
                    Ok(true)
                })?;
                let mut outcome = moved.map_or_else(Outcome::aborted, Outcome::done);
                outcome.pio_in = byte(2) == 0x2f;
                outcome
            }
            command @ (0x20 | 0x24 | 0x25 | 0xc8) => {
                let (lba, count) = if matches!(command, 0x24 | 0x25) {
                    (lba48, count48)
                } else {
                    (lba28, count28)
                };
                let mut outcome = self.media(mem, prd, lba, count, false)?;
                outcome.pio_in = matches!(command, 0x20 | 0x24);
                outcome
            }
            command @ (0x30 | 0x34 | 0x35 | 0xca) => {
                let (lba, count) = if matches!(command, 0x34 | 0x35) {
                    (lba48, count48)
                } else {
                    (lba28, count28)
                };
                self.media(mem, prd, lba, count, true)?
            }
            0xb0 => match (self.health, byte(3), byte(5), byte(6)) {
                (Some(Health::Stuck), 0xd0, 0x4f, 0xc2) => {
                    self.port.tfd = BUSY;
                    self.port.stuck = true;
                    return Ok(());
                }
                (Some(health), 0xd0, 0x4f, 0xc2) => {
                    let mut outcome = self.copy_out(mem, prd, &health.smart())?;
                    outcome.pio_in = true;
                    outcome
                }
                (Some(health), 0xda, 0x4f, 0xc2) => {
                    let told = health.verdict();
                    return self.finish(mem, header_at, Outcome::done(0), told, 0);
                }
                _ => Outcome::aborted(),
            },
            0xe7 | 0xea | 0xe0 | 0x94 => {
                if self.flush() {
                    Outcome::done(0)
                } else {
                    Outcome::aborted()
                }
            }
            0xef => match byte(3) {
                0x02 => {
                    self.write_cache = true;
                    Outcome::done(0)
                }
                0x82 if self.flush() => {
                    self.write_cache = false;
                    Outcome::done(0)
                }
                0x82 => Outcome::aborted(),
                _ => Outcome::done(0),
            },
            0xe1 | 0x95 | 0xe5 | 0x40 | 0x42 | 0x91 | 0xc6 => Outcome::done(0),
            _ => Outcome::aborted(),
        };
        // CHECK POWER MODE reports an active device in the count.
        let count = if byte(2) == 0xe5 { 0xff } else { 0 };
        self.finish(mem, header_at, outcome, 0, count)
    }

    /// An ATAPI device's command: the ATA commands a packet device takes,
    /// and SCSI packets for the optical drive. Returns the outcome and the
    /// LBA and count registers to report.
    fn packet(
        &mut self,
        mem: &File,
        prd: Prd,
        command: u8,
        features: u8,
    ) -> io::Result<(Outcome, u64, u16)> {
        let (lba, signed) = self.signature();
        let mut outcome = match command {
            // IDENTIFY DEVICE aborts, and DEVICE RESET answers, with the
            // packet signature.
            0xec => return Ok((Outcome::aborted(), lba, 1)),
            0x08 => {
                self.sense = (0, 0);
                self.port.sig = signed;
                return Ok((Outcome::done(0), lba, 1));
            }
            0xa1 => {
                let mut page = [0; SECTOR as usize];
                packet_identity(&mut page)?;
                let mut outcome = self.copy_out(mem, prd, &page)?;
                outcome.pio_in = true;
                return Ok((outcome, 0, 0));
            }
            0xa0 => Outcome::done(0),
            // CHECK POWER MODE reports an active device.
            0xe5 => return Ok((Outcome::done(0), 0, 0xff)),
            0xef | 0xe1 | 0x95 => return Ok((Outcome::done(0), 0, 0)),
            _ => return Ok((Outcome::aborted(), 0, 0)),
        };
        // The packet follows the command FIS in the command table.
        let mut cdb = [0; 32];
        let packet: [u8; 16] = read_at(mem, prd.table + 0x40)?;
        cdb.get_mut(..16)
            .ok_or_else(|| invalid("packet"))?
            .copy_from_slice(&packet);
        let mut data = [0; 64];
        // Sense data describes only the command before REQUEST SENSE.
        let previous = std::mem::take(&mut self.sense);
        // A transfer the host's PRD table cannot hold is an aborted command.
        let host_fault = (0x0b, 0);
        let failure = if cdb.first() == Some(&0x03) {
            let (key, asc) = previous;
            let sense = [0x70, 0, key, 0, 0, 0, 0, 10, 0, 0, 0, 0, asc, 0, 0, 0, 0, 0];
            let length = usize::from(cdb.get(4).copied().unwrap_or_default()).min(18);
            outcome = self.copy_out(mem, prd, sense.get(..length).unwrap_or_default())?;
            if outcome.status != READY {
                self.sense = previous;
            }
            None
        } else {
            let Attached::Optical(drive) = &self.device else {
                return Ok((Outcome::aborted(), 0, 0));
            };
            match drive.command(&cdb, &mut data)? {
                Reply::Data(n) => {
                    outcome = self.copy_out(mem, prd, data.get(..n).unwrap_or_default())?;
                    (outcome.status != READY).then_some(host_fault)
                }
                Reply::Read { block, count } => {
                    let sector = u64::from(crate::optical::SECTOR);
                    // A packet drive cannot advertise a transfer limit, so
                    // only a byte count past the 32-bit PRDBC is refused.
                    if u64::from(count) * sector > u64::from(u32::MAX) {
                        Some((5, 0x24))
                    } else if block
                        .checked_add(count)
                        .is_none_or(|end| end > drive.blocks())
                    {
                        Some((5, 0x21))
                    } else {
                        let mut offset = u64::from(block) * sector;
                        let mut chunk = [0; CHUNK];
                        let mut unreadable = false;
                        let moved = prd.walk(mem, u64::from(count) * sector, |addr, n| {
                            let mut at = 0;
                            while at < n {
                                let len = (n - at).min(CHUNK);
                                let part = chunk.get_mut(..len).ok_or_else(|| invalid("chunk"))?;
                                if drive.read(part, offset).is_err() {
                                    unreadable = true;
                                    return Ok(false);
                                }
                                mem.write_all_at(part, addr + at as u64)?;
                                offset += len as u64;
                                at += len;
                            }
                            Ok(true)
                        })?;
                        match moved {
                            Some(bytes) => {
                                outcome = Outcome::done(bytes);
                                None
                            }
                            None if unreadable => Some((3, 0x11)),
                            None => Some(host_fault),
                        }
                    }
                }
                Reply::Sense(key, asc) => Some((key, asc)),
            }
        };
        if let Some((key, asc)) = failure {
            self.sense = (key, asc);
            outcome = Outcome {
                status: FAILED,
                error: key << 4 | ABORTED,
                bytes: 0,
                pio_in: false,
            };
        }
        outcome.pio_in = features & 1 == 0 && outcome.bytes > 0;
        // The interrupt reason: input, command complete.
        Ok((outcome, 0, 3))
    }

    /// Record the bytes moved, post any PIO setup FIS and the ending
    /// register FIS with these LBA and count values.
    fn finish(
        &mut self,
        mem: &File,
        header_at: u64,
        outcome: Outcome,
        lba: u64,
        count: u16,
    ) -> io::Result<()> {
        mem.write_all_at(&outcome.bytes.to_le_bytes(), header_at + 4)?;
        if outcome.pio_in && outcome.status == READY {
            let mut setup = [0; 20];
            store(&mut setup, 0, &[0x5f, 0x60, 0x58, 0])?;
            store(&mut setup, 15, &[READY])?;
            store(
                &mut setup,
                16,
                &(outcome.bytes.min(0xffff) as u16).to_le_bytes(),
            )?;
            if !self.receive(mem, 0x20, &setup)? {
                return Ok(());
            }
            self.port.is |= PSS;
        }
        self.register(mem, outcome.status, outcome.error, lba, count)
            .map(drop)
    }

    pub(super) fn identify(&self, page: &mut [u8]) -> io::Result<()> {
        let Attached::Disk(disk) = &self.device else {
            return Ok(());
        };
        let sectors = disk.bytes() / SECTOR;
        // A fixed, non-removable ATA device.
        word(page, 0, 0x0040)?;
        word(page, 1, 16383)?;
        word(page, 3, 16)?;
        word(page, 6, 63)?;
        text(page, 10, 10, disk.serial())?;
        text(page, 23, 4, b"1.0")?;
        text(page, 27, 20, b"td-vmm SATA disk")?;
        word(page, 47, 0x8000)?;
        // LBA, DMA and IORDY.
        word(page, 49, 0x0b00)?;
        word(page, 50, 0x4000)?;
        word(page, 53, 0x0006)?;
        word(page, 60, sectors.min(0x0fff_ffff) as u16)?;
        word(page, 61, (sectors.min(0x0fff_ffff) >> 16) as u16)?;
        word(page, 63, 0x0007)?;
        word(page, 64, 0x0003)?;
        for at in 65..=68 {
            word(page, at, 120)?;
        }
        // SATA Gen1, ATA8-ACS.
        word(page, 76, 0x0002)?;
        word(page, 80, 0x01f0)?;
        // Write cache, FLUSH CACHE (EXT) and 48-bit addressing.
        word(page, 82, 0x0020)?;
        word(page, 83, 0x7400)?;
        word(page, 84, 0x4000)?;
        word(page, 85, u16::from(self.write_cache) << 5)?;
        word(page, 86, 0x3400)?;
        word(page, 87, 0x4000)?;
        // UDMA 0-5 supported, mode 5 selected.
        word(page, 88, 0x203f)?;
        for (n, at) in (100..=103).enumerate() {
            word(page, at, (sectors >> (16 * n)) as u16)?;
        }
        word(page, 106, 0x4000)?;
        // Non-rotating media.
        word(page, 217, 1)
    }

    /// Copy device data to the host's PRD regions.
    fn copy_out(&self, mem: &File, prd: Prd, data: &[u8]) -> io::Result<Outcome> {
        let mut done = 0usize;
        let moved = prd.walk(mem, data.len() as u64, |addr, n| {
            let part = data
                .get(done..done + n)
                .ok_or_else(|| invalid("device data range"))?;
            mem.write_all_at(part, addr)?;
            done += n;
            Ok(true)
        })?;
        Ok(match moved {
            Some(bytes) => Outcome::done(bytes),
            None => Outcome::aborted(),
        })
    }

    fn media(
        &self,
        mem: &File,
        prd: Prd,
        lba: u64,
        count: u64,
        write: bool,
    ) -> io::Result<Outcome> {
        let Attached::Disk(disk) = &self.device else {
            return Ok(Outcome::aborted());
        };
        let blocks = disk.bytes() / SECTOR;
        if lba.checked_add(count).is_none_or(|end| end > blocks) || write && !disk.writable() {
            return Ok(Outcome::aborted());
        }
        let disk = disk.image();
        let mut offset = lba * SECTOR;
        let mut chunk = [0; CHUNK];
        let moved = prd.walk(mem, count * SECTOR, |addr, n| {
            let mut at = 0;
            while at < n {
                let len = (n - at).min(CHUNK);
                let buffer = chunk.get_mut(..len).ok_or_else(|| invalid("PRD chunk"))?;
                let ok = if write {
                    mem.read_exact_at(buffer, addr + at as u64)?;
                    disk.write_all_at(buffer, offset).is_ok()
                } else if disk.read_exact_at(buffer, offset).is_ok() {
                    mem.write_all_at(buffer, addr + at as u64)?;
                    true
                } else {
                    false
                };
                if !ok {
                    return Ok(false);
                }
                offset += len as u64;
                at += len;
            }
            Ok(true)
        })?;
        let durable = !write || self.write_cache || self.flush();
        Ok(match moved {
            Some(bytes) if durable => Outcome::done(bytes),
            _ => Outcome::aborted(),
        })
    }
}

#[derive(Clone, Copy)]
struct Prd {
    table: u64,
    entries: u64,
    ram: u64,
}

impl Prd {
    /// Visit the regions covering `len` bytes; None if they are too short,
    /// outside RAM or a visit fails.
    fn walk(
        self,
        mem: &File,
        len: u64,
        mut visit: impl FnMut(u64, usize) -> io::Result<bool>,
    ) -> io::Result<Option<u32>> {
        let mut left = len;
        for entry in 0..self.entries {
            if left == 0 {
                break;
            }
            let at = self.table + 0x80 + entry * 16;
            let raw: [u8; 16] = read_at(mem, at)?;
            let part = |n: usize| {
                let mut bytes = [0; 4];
                if let Some(slice) = raw.get(n * 4..n * 4 + 4) {
                    bytes.copy_from_slice(slice);
                }
                u32::from_le_bytes(bytes)
            };
            let addr = u64::from(part(0)) | u64::from(part(1)) << 32;
            let size = u64::from(part(3) & 0x3f_ffff) + 1;
            let n = size.min(left);
            let count = usize::try_from(n).map_err(|_| invalid("PRD length"))?;
            if checked(self.ram, addr, count).is_err() || !visit(addr, count)? {
                return Ok(None);
            }
            left -= n;
        }
        Ok((left == 0).then_some(len as u32))
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::fs;

    const BAR: u64 = 0xe000_c000;
    const CLB: u64 = 0x1000;
    const FB: u64 = 0x2000;
    const TABLE: u64 = 0x3000;
    const DATA: u64 = 0x8000;
    type Case<'a> = (&'a [u8], &'a [(u64, u32)]);

    struct Rig {
        _dir: td_fs::TempDir,
        image: std::path::PathBuf,
        mem: File,
        hba: Controller,
    }

    impl Rig {
        fn new(bytes: usize, writable: bool) -> io::Result<Self> {
            Self::build(&vec![0xee; bytes], |image| {
                Ok(Controller::new(
                    Block::install_target(image, writable)?,
                    0x10_0000,
                    BAR as u32,
                ))
            })
        }

        /// A packet drive holding `blocks` numbered 2048-byte sectors.
        fn optical(blocks: usize) -> io::Result<Self> {
            let medium: Vec<u8> = (0..blocks * 2048).map(|n| (n / 2048) as u8).collect();
            Self::build(&medium, |image| {
                Ok(Controller::optical(
                    Drive::open(image)?,
                    0x10_0000,
                    BAR as u32,
                ))
            })
        }

        fn build(
            bytes: &[u8],
            make: impl FnOnce(&std::path::Path) -> io::Result<Controller>,
        ) -> io::Result<Self> {
            let dir = td_fs::TempDir::new("td-vmm-ahci")?;
            let image = dir.path().join("disk");
            fs::write(&image, bytes)?;
            let mem = File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(dir.path().join("ram"))?;
            mem.set_len(1 << 20)?;
            let mut hba = make(&image)?;
            hba.config(4, &mut 6u16.to_le_bytes(), false)?;
            let mut rig = Self {
                _dir: dir,
                image,
                mem,
                hba,
            };
            rig.write(0x100, CLB as u32)?;
            rig.write(0x108, FB as u32)?;
            rig.write(0x118, FRE)?;
            rig.write(0x118, FRE | ST)?;
            rig.write(0x110, u32::MAX)?;
            Ok(rig)
        }

        fn write(&mut self, offset: u64, value: u32) -> io::Result<()> {
            self.hba
                .access(BAR + offset, &mut value.to_le_bytes(), true, &self.mem)
        }

        fn read(&mut self, offset: u64) -> io::Result<u32> {
            let mut word = [0xff; 4];
            self.hba.access(BAR + offset, &mut word, false, &self.mem)?;
            Ok(u32::from_le_bytes(word))
        }

        /// Issue one command in slot 0 over the given PRD regions.
        fn issue(&mut self, fis: &[u8], regions: &[(u64, u32)]) -> io::Result<()> {
            let header = 5 | (regions.len() as u32) << 16;
            self.mem.write_all_at(&header.to_le_bytes(), CLB)?;
            self.mem.write_all_at(&u32::MAX.to_le_bytes(), CLB + 4)?;
            self.mem.write_all_at(&TABLE.to_le_bytes(), CLB + 8)?;
            let mut cfis = [0; 64];
            cfis[..fis.len()].copy_from_slice(fis);
            self.mem.write_all_at(&cfis, TABLE)?;
            for (n, (addr, len)) in regions.iter().enumerate() {
                let at = TABLE + 0x80 + n as u64 * 16;
                self.mem.write_all_at(&addr.to_le_bytes(), at)?;
                self.mem.write_all_at(&(len - 1).to_le_bytes(), at + 12)?;
            }
            self.write(0x138, 1)
        }

        fn transferred(&self) -> io::Result<u32> {
            Ok(u32::from_le_bytes(read_at(&self.mem, CLB + 4)?))
        }

        fn restart(&mut self) -> io::Result<()> {
            self.write(0x118, FRE)?;
            self.write(0x118, FRE | ST)
        }
    }

    fn dma(command: u8, lba: u64, count: u16) -> [u8; 14] {
        let l = lba.to_le_bytes();
        let c = count.to_le_bytes();
        [
            0x27, 0x80, command, 0, l[0], l[1], l[2], 0x40, l[3], l[4], l[5], 0, c[0], c[1],
        ]
    }

    #[test]
    fn the_link_greets_with_a_disk_signature_once_fises_are_received() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-ahci-link")?;
        let image = dir.path().join("disk");
        fs::write(&image, [0; 4096])?;
        let mem = File::create_new(dir.path().join("ram"))?;
        mem.set_len(1 << 16)?;
        let mut hba = Controller::new(Block::open(&image, false)?, 0x1_0000, BAR as u32);
        hba.config(4, &mut 6u16.to_le_bytes(), false)?;
        let read = |hba: &mut Controller, offset: u64| -> io::Result<u32> {
            let mut word = [0; 4];
            hba.access(BAR + offset, &mut word, false, &mem)?;
            Ok(u32::from_le_bytes(word))
        };
        assert_eq!(read(&mut hba, 0)? & 0x1f, 0);
        assert_eq!(read(&mut hba, 0x0c)?, 1);
        assert_eq!(read(&mut hba, 0x128)?, LINK_UP);
        assert_eq!(read(&mut hba, 0x120)?, BUSY);
        hba.access(BAR + 0x108, &mut (FB as u32).to_le_bytes(), true, &mem)?;
        hba.access(BAR + 0x118, &mut FRE.to_le_bytes(), true, &mem)?;
        assert_eq!(read(&mut hba, 0x120)?, 0x150);
        assert_eq!(read(&mut hba, 0x124)?, SIGNATURE);
        assert_eq!(read(&mut hba, 0x118)?, FRE | FR);
        assert_eq!(read_at::<4>(&mem, FB + 0x40)?, [0x34, 0x40, READY, 1]);
        assert_eq!(read(&mut hba, 0x110)? & DHRS, DHRS);

        // Interrupts need both the port and the HBA enables.
        assert!(!hba.interrupt());
        hba.access(BAR + 0x114, &mut DHRS.to_le_bytes(), true, &mem)?;
        assert!(!hba.interrupt());
        hba.access(BAR + 4, &mut 2u32.to_le_bytes(), true, &mem)?;
        assert!(hba.interrupt());
        assert_eq!(read(&mut hba, 8)?, 1);
        hba.access(BAR + 0x110, &mut DHRS.to_le_bytes(), true, &mem)?;
        assert!(!hba.interrupt());

        // COMRESET drops the link and greets again when released.
        hba.access(BAR + 0x12c, &mut 1u32.to_le_bytes(), true, &mem)?;
        assert_eq!((read(&mut hba, 0x128)?, read(&mut hba, 0x120)?), (0, BUSY));
        mem.write_all_at(&[0; 4], FB + 0x40)?;
        hba.access(BAR + 0x12c, &mut 0u32.to_le_bytes(), true, &mem)?;
        assert_eq!(read(&mut hba, 0x128)?, LINK_UP);
        assert_eq!(read_at::<1>(&mem, FB + 0x40)?, [0x34]);

        // An HBA reset clears the enables and waits for FIS reception.
        hba.access(BAR + 4, &mut 1u32.to_le_bytes(), true, &mem)?;
        assert_eq!(read(&mut hba, 4)?, 1 << 31);
        assert_eq!((read(&mut hba, 0x118)?, read(&mut hba, 0x120)?), (0, BUSY));
        assert_eq!(read(&mut hba, 0x108)?, FB as u32);
        Ok(())
    }

    #[test]
    fn identify_arrives_through_a_pio_setup_fis() -> io::Result<()> {
        let mut rig = Rig::new(1 << 20, true)?;
        rig.issue(&[0x27, 0x80, 0xec], &[(DATA, 512)])?;
        assert_eq!(rig.read(0x138)?, 0);
        assert_eq!(rig.transferred()?, 512);
        assert_eq!(rig.read(0x110)?, DHRS | PSS);
        let setup: [u8; 18] = read_at(&rig.mem, FB + 0x20)?;
        assert_eq!(
            (setup[0], setup[15], setup[16], setup[17]),
            (0x5f, READY, 0, 2)
        );
        let id: [u8; 512] = read_at(&rig.mem, DATA)?;
        assert_eq!(&id[20..40], b"dti-snatllt-se t    ");
        assert_eq!(&id[54..62], b"dtv-mmS ");
        assert_eq!(u16::from_le_bytes([id[166], id[167]]) & 0x0400, 0x0400);
        assert_eq!(&id[200..206], &[0, 8, 0, 0, 0, 0]);
        assert_eq!(rig.read(0x120)?, u32::from(READY));
        Ok(())
    }

    #[test]
    fn dma_spans_prd_regions_and_refuses_what_the_disk_cannot_do() -> io::Result<()> {
        let mut rig = Rig::new(256 << 10, true)?;
        let pattern: Vec<u8> = (0..1536u32).map(|n| (n % 253) as u8).collect();
        rig.mem.write_all_at(&pattern[..1024], DATA)?;
        rig.mem.write_all_at(&pattern[1024..], DATA + 0x4000)?;
        rig.issue(&dma(0x35, 4, 3), &[(DATA, 1024), (DATA + 0x4000, 512)])?;
        assert_eq!(rig.transferred()?, 1536);
        assert_eq!(rig.read(0x120)?, u32::from(READY));
        assert_eq!(&fs::read(&rig.image)?[2048..3584], &pattern[..]);

        rig.issue(&dma(0x25, 5, 2), &[(0x9000, 1024)])?;
        assert_eq!(read_at::<1024>(&rig.mem, 0x9000)?[..], pattern[512..1536]);
        // A 28-bit read counts 256 sectors for zero.
        rig.issue(
            &[0x27, 0x80, 0xc8, 0, 0, 0, 0, 0x40, 0, 0, 0, 0, 0],
            &[(0x10000, 0x20000)],
        )?;
        assert_eq!(rig.transferred()?, 0x20000);
        assert_eq!(read_at::<1536>(&rig.mem, 0x10800)?[..], pattern[..]);

        // Failures stop the port until the host clears start.
        let failures: [Case; 5] = [
            (&dma(0x25, 511, 2), &[(DATA, 1024)]),
            (&dma(0x25, 0, 2), &[(DATA, 512)]),
            (&dma(0x25, 0, 1), &[(0xff_f000, 512)]),
            // LBA bits 27:24 come from the device register.
            (
                &[0x27, 0x80, 0xc8, 0, 0, 0, 0, 0x41, 0, 0, 0, 0, 1],
                &[(DATA, 512)],
            ),
            (&[0x27, 0x80, 0xb0], &[]),
        ];
        for (fis, regions) in failures {
            rig.write(0x110, u32::MAX)?;
            rig.issue(fis, regions)?;
            assert_eq!(rig.read(0x120)?, 0x451);
            assert_eq!(rig.read(0x110)?, DHRS | TFES);
            rig.write(0x138, 2)?;
            assert_eq!(rig.read(0x138)?, 2);
            rig.restart()?;
            assert_eq!(rig.read(0x138)?, 0);
        }
        rig.issue(&[0x27, 0x80, 0xea], &[])?;
        assert_eq!(rig.read(0x120)?, u32::from(READY));

        let mut rig = Rig::new(4096, false)?;
        rig.issue(&dma(0x35, 0, 1), &[(DATA, 512)])?;
        assert_eq!(rig.read(0x120)?, 0x451);
        assert_eq!(fs::read(&rig.image)?, vec![0xee; 4096]);
        Ok(())
    }

    #[test]
    fn made_up_health_is_told_over_smart() -> io::Result<()> {
        let mut drive = Rig::optical(4)?;
        assert!(!drive.hba.set_health(Health::Sound), "a CD drive has none");
        let data = [0x27, 0x80, 0xb0, 0xd0, 0, 0x4f, 0xc2, 0, 0, 0, 0, 0, 1];
        let status = [0x27, 0x80, 0xb0, 0xda, 0, 0x4f, 0xc2];
        for (health, verdict, pending) in [
            (Health::Sound, [0x4f, 0xc2], 0),
            (Health::Failing, [0xf4, 0x2c], 8),
        ] {
            let mut rig = Rig::new(4096, true)?;
            assert!(rig.hba.set_health(health));
            rig.issue(&status, &[])?;
            assert_eq!(read_at::<2>(&rig.mem, FB + 0x40 + 5)?, verdict);
            rig.issue(&data, &[(DATA, 512)])?;
            let page = read_at::<512>(&rig.mem, DATA)?;
            assert_eq!((page[2], page[7]), (197, pending));
            assert_eq!(page.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)), 0);
            // Nothing else of SMART, switching it on or off included.
            rig.issue(&[0x27, 0x80, 0xb0, 0xd8, 0, 0x4f, 0xc2], &[])?;
            assert_eq!(rig.read(0x120)?, 0x451);
        }
        Ok(())
    }

    #[test]
    fn a_stuck_disk_gives_its_verdict_and_never_its_counts() -> io::Result<()> {
        let mut rig = Rig::new(4096, true)?;
        assert!(rig.hba.set_health(Health::Stuck));
        rig.issue(&[0x27, 0x80, 0xb0, 0xda, 0, 0x4f, 0xc2], &[])?;
        assert_eq!(read_at::<2>(&rig.mem, FB + 0x40 + 5)?, [0xf4, 0x2c]);
        rig.write(0x110, u32::MAX)?;
        let counts = [0x27, 0x80, 0xb0, 0xd0, 0, 0x4f, 0xc2, 0, 0, 0, 0, 0, 1];
        rig.issue(&counts, &[(DATA, 512)])?;
        assert_eq!((rig.read(0x138)?, rig.read(0x110)?), (1, 0));
        assert_eq!(rig.read(0x120)? & BUSY, BUSY);
        // The host stops the port and resets the link, and the disk is back.
        rig.restart()?;
        rig.write(0x12c, 1)?;
        rig.write(0x12c, 0)?;
        rig.issue(&[0x27, 0x80, 0xe5], &[])?;
        assert_eq!(rig.read(0x138)?, 0);
        assert_eq!(read_at::<1>(&rig.mem, FB + 0x40 + 12)?, [0xff]);
        Ok(())
    }

    #[test]
    fn pio_logs_features_power_and_link_states() -> io::Result<()> {
        let mut rig = Rig::new(64 << 10, true)?;
        fs::write(&rig.image, vec![0x5a; 64 << 10])?;
        rig.issue(&dma(0x24, 1, 1), &[(DATA, 512)])?;
        assert_eq!(rig.read(0x110)?, DHRS | PSS);
        assert_eq!(read_at::<512>(&rig.mem, DATA)?, [0x5a; 512]);

        // Every log page is empty.
        rig.mem.write_all_at(&[0xff; 1024], DATA)?;
        rig.issue(
            &[0x27, 0x80, 0x2f, 0, 0, 0, 0, 0x40, 0, 0, 0, 0, 2],
            &[(DATA, 1024)],
        )?;
        assert_eq!((rig.transferred()?, rig.read(0x120)?), (1024, 0x50));
        assert_eq!(read_at::<1024>(&rig.mem, DATA)?, [0; 1024]);

        // Disabling the write cache shows in identify; writes still complete.
        rig.issue(&[0x27, 0x80, 0xef, 0x82], &[])?;
        let mut id = [0; 512];
        rig.issue(&[0x27, 0x80, 0xec], &[(DATA, 512)])?;
        rig.mem.read_exact_at(&mut id, DATA)?;
        assert_eq!(id[170] & 0x20, 0);
        rig.mem.write_all_at(&[7; 512], DATA)?;
        rig.issue(&dma(0x35, 2, 1), &[(DATA, 512)])?;
        assert_eq!(rig.read(0x120)?, 0x50);
        assert_eq!(fs::read(&rig.image)?[1024..1536], [7; 512]);
        rig.issue(&[0x27, 0x80, 0xef, 0x02], &[])?;
        rig.issue(&[0x27, 0x80, 0xec], &[(DATA, 512)])?;
        rig.mem.read_exact_at(&mut id, DATA)?;
        assert_eq!(id[170] & 0x20, 0x20);

        rig.issue(&[0x27, 0x80, 0xe5], &[])?;
        assert_eq!(read_at::<1>(&rig.mem, FB + 0x40 + 12)?, [0xff]);

        // Command list override clears a stuck busy status.
        rig.write(0x12c, 1)?;
        assert_eq!(rig.read(0x120)?, BUSY);
        rig.write(0x118, CLO | FRE)?;
        assert_eq!(rig.read(0x120)?, 0);
        // An offline PHY reports so until DET returns to 0.
        rig.write(0x12c, 4)?;
        assert_eq!(rig.read(0x128)?, 4);
        rig.write(0x12c, 0)?;
        assert_eq!((rig.read(0x128)?, rig.read(0x124)?), (LINK_UP, SIGNATURE));
        Ok(())
    }

    #[test]
    fn a_packet_drive_signs_identifies_and_reads_by_scsi_packets() -> io::Result<()> {
        let mut rig = Rig::optical(4)?;
        assert_eq!(rig.read(0x124)?, PACKET_SIGNATURE);
        // IDENTIFY DEVICE aborts and repeats the packet signature.
        rig.issue(&[0x27, 0x80, 0xec], &[(DATA, 512)])?;
        assert_eq!(rig.read(0x120)?, 0x451);
        assert_eq!(read_at::<4>(&rig.mem, FB + 0x44)?, [1, 0x14, 0xeb, 0]);
        rig.restart()?;
        rig.issue(&[0x27, 0x80, 0xa1], &[(DATA, 512)])?;
        assert_eq!(rig.read(0x120)?, u32::from(READY));
        assert_eq!(read_at::<2>(&rig.mem, DATA)?, [0xc0, 0x85]);

        let packet = |rig: &mut Rig, cdb: &[u8], dma: bool, regions: &[(u64, u32)]| {
            let mut bytes = [0; 16];
            bytes[..cdb.len()].copy_from_slice(cdb);
            rig.mem.write_all_at(&bytes, TABLE + 0x40)?;
            rig.issue(&[0x27, 0x80, 0xa0, u8::from(dma)], regions)
        };
        // A PIO INQUIRY ends with a PIO setup FIS; a DMA read does not.
        rig.write(0x110, u32::MAX)?;
        packet(&mut rig, &[0x12, 0, 0, 0, 36, 0], false, &[(DATA, 36)])?;
        assert_eq!(rig.read(0x110)?, DHRS | PSS);
        assert_eq!(read_at::<1>(&rig.mem, DATA)?, [5]);
        rig.write(0x110, u32::MAX)?;
        let read = [0x28, 0, 0, 0, 0, 1, 0, 0, 2, 0];
        packet(&mut rig, &read, true, &[(0x9000, 2048), (0xb000, 2048)])?;
        assert_eq!((rig.read(0x110)?, rig.transferred()?), (DHRS, 4096));
        assert_eq!(read_at::<1>(&rig.mem, 0x9000)?, [1]);
        assert_eq!(read_at::<1>(&rig.mem, 0xb7ff)?, [2]);

        // A read past the medium fails with its sense key, which REQUEST
        // SENSE then reports once.
        let past = [0x28, 0, 0, 0, 0, 3, 0, 0, 2, 0];
        packet(&mut rig, &past, true, &[(0x9000, 4096)])?;
        assert_eq!(rig.read(0x120)?, 0x5451);
        rig.restart()?;
        packet(&mut rig, &[0x03, 0, 0, 0, 18, 0], false, &[(DATA, 18)])?;
        assert_eq!(read_at::<13>(&rig.mem, DATA)?[2], 5);
        assert_eq!(read_at::<13>(&rig.mem, DATA)?[12], 0x21);
        packet(&mut rig, &[0x03, 0, 0, 0, 18, 0], false, &[(DATA, 18)])?;
        assert_eq!(read_at::<13>(&rig.mem, DATA)?[2], 0);
        packet(
            &mut rig,
            &[0x2a, 0, 0, 0, 0, 0, 0, 0, 1, 0],
            true,
            &[(DATA, 2048)],
        )?;
        assert_eq!(rig.read(0x120)?, 0x7451);
        // A later command, here TEST UNIT READY, replaces the sense data.
        rig.restart()?;
        rig.write(0x110, u32::MAX)?;
        packet(&mut rig, &[0], false, &[])?;
        assert_eq!(rig.read(0x110)? & PSS, 0);
        packet(&mut rig, &[0x03, 0, 0, 0, 18, 0], false, &[(DATA, 18)])?;
        assert_eq!(read_at::<13>(&rig.mem, DATA)?[2], 0);
        Ok(())
    }

    #[test]
    fn packet_device_resets_power_queries_and_long_reads() -> io::Result<()> {
        let mut rig = Rig::optical(600)?;
        rig.issue(&[0x27, 0x80, 0xe5], &[])?;
        assert_eq!(read_at::<1>(&rig.mem, FB + 0x40 + 12)?, [0xff]);
        rig.issue(&[0x27, 0x80, 0x08], &[])?;
        assert_eq!(read_at::<4>(&rig.mem, FB + 0x44)?, [1, 0x14, 0xeb, 0]);
        assert_eq!(rig.read(0x124)?, PACKET_SIGNATURE);
        let read = |rig: &mut Rig, cdb: &[u8]| -> io::Result<u32> {
            let mut bytes = [0; 16];
            bytes[..cdb.len()].copy_from_slice(cdb);
            rig.mem.write_all_at(&bytes, TABLE + 0x40)?;
            rig.restart()?;
            rig.issue(&[0x27, 0x80, 0xa0, 1], &[(DATA, 4096)])?;
            rig.read(0x120)
        };
        // A long READ proceeds; only the host's short table aborts it.
        assert_eq!(read(&mut rig, &[0x28, 0, 0, 0, 0, 0, 0, 2, 8, 0])?, 0xb451);
        // A READ(12) past 4 GiB cannot report its byte count.
        let huge = [0xa8, 0, 0, 0, 0, 0, 0, 0x20, 0, 0, 0, 0];
        assert_eq!(read(&mut rig, &huge)?, 0x5451);
        Ok(())
    }

    #[test]
    fn soft_reset_answers_with_the_signature_and_bad_tables_are_fatal() -> io::Result<()> {
        let mut rig = Rig::new(4096, true)?;
        rig.issue(&[0x27, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4], &[])?;
        assert_eq!(rig.read(0x110)?, 0);
        rig.issue(&[0x27, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], &[])?;
        assert_eq!(rig.read(0x110)?, DHRS);
        assert_eq!(
            read_at::<5>(&rig.mem, FB + 0x40)?,
            [0x34, 0x40, READY, 1, 1]
        );

        rig.write(0x110, u32::MAX)?;
        rig.mem.write_all_at(&0xff_0000u64.to_le_bytes(), CLB + 8)?;
        rig.write(0x138, 1)?;
        assert_eq!(rig.read(0x110)?, HBFS);
        assert_eq!(rig.read(0x138)?, 0);

        // Clearing start drops outstanding commands.
        rig.write(0x118, FRE)?;
        assert_eq!(rig.read(0x118)?, FRE | FR);
        rig.write(0x138, 1)?;
        assert_eq!(rig.read(0x138)?, 0);
        Ok(())
    }
}
