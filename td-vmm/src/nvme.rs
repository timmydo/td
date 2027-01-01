//! NVMe 1.4 PCI controller presenting one raw namespace.
use crate::disk_health::Health;
use crate::{
    block::Block,
    invalid,
    virtio::{checked, publish, read_at, store, value},
};
use std::{fs::File, io, os::unix::fs::FileExt};

const BAR_BYTES: u32 = 0x4000;
/// The admin queue and eight I/O queue pairs.
const QUEUES: usize = 9;
const ENTRIES: u32 = 256;
const PAGE: u64 = 4096;
/// Transfers are limited to 2^MDTS pages.
const MDTS: u8 = 7;
const MAX_TRANSFER: u64 = PAGE << MDTS;
const AER_LIMIT: u8 = 4;
const ZERO: [u8; PAGE as usize] = [0; PAGE as usize];

// Status fields: code in bits 7:0, type in 10:8, do-not-retry in bit 14.
const SUCCESS: u16 = 0;
const INVALID_OPCODE: u16 = 0x4001;
const INVALID_FIELD: u16 = 0x4002;
const TRANSFER_ERROR: u16 = 0x4004;
const INVALID_NAMESPACE: u16 = 0x400b;
const PRP_OFFSET: u16 = 0x4013;
const WRITE_PROTECTED: u16 = 0x4020;
const LBA_RANGE: u16 = 0x4080;
const CQ_INVALID: u16 = 0x4100;
const INVALID_QUEUE: u16 = 0x4101;
const QUEUE_SIZE: u16 = 0x4102;
const AER_EXCEEDED: u16 = 0x4105;
const INVALID_VECTOR: u16 = 0x4108;
const QUEUE_DELETION: u16 = 0x410c;
const WRITE_FAULT: u16 = 0x4280;
const READ_ERROR: u16 = 0x4281;
const INTERNAL_ERROR: u16 = 0x4006;

#[derive(Clone, Copy, Default)]
struct Submission {
    base: u64,
    size: u16,
    head: u16,
    tail: u16,
    cq: u16,
    live: bool,
}

#[derive(Clone, Copy, Default)]
struct Completion {
    base: u64,
    size: u16,
    head: u16,
    tail: u16,
    phase: bool,
    interrupts: bool,
    live: bool,
}

pub(super) struct Controller {
    disk: Block,
    low_end: usize,
    command: u16,
    bar: u32,
    cc: u32,
    csts: u32,
    aqa: u32,
    asq: u64,
    acq: u64,
    masked: bool,
    write_cache: bool,
    health: Option<Health>,
    events: u8,
    sq: [Submission; QUEUES],
    cq: [Completion; QUEUES],
}

struct Command([u8; 64]);

impl Command {
    fn dword(&self, n: usize) -> u32 {
        let mut word = [0; 4];
        if let Some(bytes) = self.0.get(n * 4..n * 4 + 4) {
            word.copy_from_slice(bytes);
        }
        u32::from_le_bytes(word)
    }
    fn opcode(&self) -> u32 {
        self.dword(0) & 0xff
    }
    /// Fused operations and SGL data pointers are not supported.
    fn plain(&self) -> bool {
        self.dword(0) & 0xc300 == 0
    }
    fn id(&self) -> u16 {
        (self.dword(0) >> 16) as u16
    }
    fn nsid(&self) -> u32 {
        self.dword(1)
    }
    fn prp(&self) -> (u64, u64) {
        let pointer = |n| u64::from(self.dword(n)) | u64::from(self.dword(n + 1)) << 32;
        (pointer(6), pointer(8))
    }
}

/// Visit each guest segment of a PRP-described transfer in order. A visit
/// returns SUCCESS to continue; any other status ends the transfer.
fn walk(
    mem: &File,
    ram: u64,
    (prp1, prp2): (u64, u64),
    len: u64,
    mut visit: impl FnMut(u64, u64, usize) -> io::Result<u16>,
) -> io::Result<u16> {
    let mut done = 0u64;
    let mut segment = |addr: u64, n: u64, done: &mut u64| -> io::Result<u16> {
        let count = usize::try_from(n).map_err(|_| invalid("NVMe segment"))?;
        if checked(ram, addr, count).is_err() {
            return Ok(TRANSFER_ERROR);
        }
        let status = visit(addr, *done, count)?;
        *done += n;
        Ok(status)
    };
    let first = (PAGE - (prp1 & (PAGE - 1))).min(len);
    let status = segment(prp1, first, &mut done)?;
    if status != SUCCESS || done == len {
        return Ok(status);
    }
    if len - done <= PAGE {
        if prp2 & (PAGE - 1) != 0 {
            return Ok(PRP_OFFSET);
        }
        return segment(prp2, len - done, &mut done);
    }
    if prp2 & 7 != 0 {
        return Ok(PRP_OFFSET);
    }
    let mut list = prp2;
    // Each hop that carries no data still counts against the transfer.
    for _ in 0..=MAX_TRANSFER / PAGE {
        let slots = (PAGE - (list & (PAGE - 1))) / 8;
        for slot in 0..slots {
            let at = list + slot * 8;
            if checked(ram, at, 8).is_err() {
                return Ok(TRANSFER_ERROR);
            }
            let entry = u64::from_le_bytes(read_at(mem, at)?);
            if slot + 1 == slots && len - done > PAGE {
                if entry & 7 != 0 {
                    return Ok(PRP_OFFSET);
                }
                list = entry;
                break;
            }
            if entry & (PAGE - 1) != 0 {
                return Ok(PRP_OFFSET);
            }
            let status = segment(entry, (len - done).min(PAGE), &mut done)?;
            if status != SUCCESS || done == len {
                return Ok(status);
            }
        }
    }
    Ok(PRP_OFFSET)
}

/// Identify strings are ASCII padded with spaces.
fn text(page: &mut [u8], at: usize, width: usize, value: &[u8]) -> io::Result<()> {
    let field = page
        .get_mut(at..at + width)
        .ok_or_else(|| invalid("identify field"))?;
    field.fill(b' ');
    for (dest, byte) in field.iter_mut().zip(value.iter().take_while(|b| **b != 0)) {
        *dest = *byte;
    }
    Ok(())
}

impl Controller {
    pub(super) fn new(disk: Block, low_end: usize, bar: u32) -> Self {
        Self {
            disk,
            low_end,
            command: 0,
            bar,
            cc: 0,
            csts: 0,
            aqa: 0,
            asq: 0,
            acq: 0,
            masked: false,
            write_cache: true,
            health: None,
            events: 0,
            sq: [Submission::default(); QUEUES],
            cq: [Completion::default(); QUEUES],
        }
    }

    pub(super) fn set_health(&mut self, health: Health) {
        self.health = Some(health);
    }

    fn reset(&mut self) {
        self.cc = 0;
        self.csts = 0;
        self.masked = false;
        self.write_cache = true;
        self.events = 0;
        self.sq = [Submission::default(); QUEUES];
        self.cq = [Completion::default(); QUEUES];
    }

    fn signalled(&self) -> bool {
        !self.masked
            && self
                .cq
                .iter()
                .any(|q| q.live && q.interrupts && q.head != q.tail)
    }

    pub(super) fn interrupt(&self) -> bool {
        self.command & 0x400 == 0 && self.signalled()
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
        store(&mut cfg, 0, &0x0010_1b36u32.to_le_bytes())?;
        store(&mut cfg, 4, &self.command.to_le_bytes())?;
        store(
            &mut cfg,
            6,
            &(u16::from(self.signalled()) << 3).to_le_bytes(),
        )?;
        store(&mut cfg, 8, &0x0108_0200u32.to_le_bytes())?;
        store(&mut cfg, 0x10, &self.bar.to_le_bytes())?;
        store(&mut cfg, 0x2c, &0x1100_1af4u32.to_le_bytes())?;
        store(&mut cfg, 0x3c, &[crate::virtio::IRQ, 1])?;
        if let Some(slice) = cfg.get(offset..).and_then(|b| b.get(..data.len())) {
            data.copy_from_slice(slice);
        }
        Ok(())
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
        if write {
            self.write(offset as usize, data, mem)
        } else {
            self.read(offset as usize, data)
        }
    }

    fn read(&self, offset: usize, data: &mut [u8]) -> io::Result<()> {
        let mut regs = [0; 0x38];
        let cap = u64::from(ENTRIES - 1) | 1 << 16 | 20 << 24 | 1 << 37;
        store(&mut regs, 0, &cap.to_le_bytes())?;
        store(&mut regs, 8, &0x0001_0400u32.to_le_bytes())?;
        for at in [0x0c, 0x10] {
            store(&mut regs, at, &u32::from(self.masked).to_le_bytes())?;
        }
        store(&mut regs, 0x14, &self.cc.to_le_bytes())?;
        store(&mut regs, 0x1c, &self.csts.to_le_bytes())?;
        store(&mut regs, 0x24, &self.aqa.to_le_bytes())?;
        store(&mut regs, 0x28, &self.asq.to_le_bytes())?;
        store(&mut regs, 0x30, &self.acq.to_le_bytes())?;
        data.fill(0);
        if let Some(src) = regs.get(offset..).and_then(|b| b.get(..data.len())) {
            data.copy_from_slice(src);
        }
        Ok(())
    }

    // Complete a CQ acknowledgement before the guest can EOI. If the
    // queue was full, the worker will see the same (now current) head
    // and resume pending submissions without acknowledging anything else.
    pub(super) fn defer_write(&mut self, offset: usize, data: &[u8]) -> io::Result<bool> {
        if offset < 0x1000 {
            return Ok(offset == 0x14);
        }
        if !offset.is_multiple_of(4)
            || data.len() != 4
            || self.csts & 3 != 1
            || self.command & 4 == 0
        {
            return Ok(false);
        }
        let index = (offset - 0x1000) / 4;
        if index.is_multiple_of(2) {
            return Ok(true);
        }
        let qid = index / 2;
        let stalled = self
            .sq
            .iter()
            .any(|q| q.live && usize::from(q.cq) == qid && q.head != q.tail);
        Ok(stalled && self.advance_head(qid, value(data)?))
    }

    fn write(&mut self, offset: usize, data: &[u8], mem: &File) -> io::Result<()> {
        if offset >= 0x1000 {
            // Doorbells act only on a ready controller that may master the bus.
            if data.len() != 4
                || !offset.is_multiple_of(4)
                || self.csts & 3 != 1
                || self.command & 4 == 0
            {
                return Ok(());
            }
            let index = (offset - 0x1000) / 4;
            let ring = value(data)?;
            return if index.is_multiple_of(2) {
                self.submit(index / 2, ring, mem)
            } else {
                self.consume(index / 2, ring, mem)
            };
        }
        match (offset, data.len()) {
            (0x0c, 4) if value(data)? & 1 != 0 => self.masked = true,
            (0x10, 4) if value(data)? & 1 != 0 => self.masked = false,
            (0x14, 4) => self.configure(value(data)?, mem)?,
            (0x24, 4) => self.aqa = value(data)? & 0x0fff_0fff,
            (0x28..=0x37, 4 | 8) if offset % 8 + data.len() <= 8 => {
                let field = if offset < 0x30 {
                    &mut self.asq
                } else {
                    &mut self.acq
                };
                let mut bytes = field.to_le_bytes();
                store(&mut bytes, offset % 8, data)?;
                *field = u64::from_le_bytes(bytes);
            }
            _ => (),
        }
        Ok(())
    }

    /// Write cached data to the image; false if the host could not.
    fn flush(&self) -> bool {
        !self.disk.writable() || self.disk.image().sync_data().is_ok()
    }

    fn configure(&mut self, cc: u32, mem: &File) -> io::Result<()> {
        let enabled = self.cc & 1 != 0;
        if cc & 1 == 0 {
            // A reset discards the queues, not the cached writes.
            if enabled {
                self.flush();
            }
            self.reset();
            self.cc = cc;
            return Ok(());
        }
        self.cc = cc;
        if !enabled {
            self.enable(mem.metadata()?.len());
        }
        if cc >> 14 & 3 != 0 {
            let fault = if self.flush() { 0 } else { 2 };
            self.csts = (self.csts & !0xc) | 8 | fault;
        } else {
            self.csts &= !0xc;
        }
        Ok(())
    }

    fn enable(&mut self, ram: u64) {
        let sq_size = (self.aqa & 0xfff) + 1;
        let cq_size = (self.aqa >> 16 & 0xfff) + 1;
        let (asq, acq) = (self.asq & !(PAGE - 1), self.acq & !(PAGE - 1));
        // The NVM command set and 4 KiB memory pages.
        let valid = self.cc >> 4 & 0x7f == 0
            && (2..=ENTRIES).contains(&sq_size)
            && (2..=ENTRIES).contains(&cq_size)
            && checked(ram, asq, sq_size as usize * 64).is_ok()
            && checked(ram, acq, cq_size as usize * 16).is_ok();
        if !valid {
            self.csts = 2;
            return;
        }
        if let (Some(sq), Some(cq)) = (self.sq.first_mut(), self.cq.first_mut()) {
            *sq = Submission {
                base: asq,
                size: sq_size as u16,
                live: true,
                ..Submission::default()
            };
            *cq = Completion {
                base: acq,
                size: cq_size as u16,
                phase: true,
                interrupts: true,
                live: true,
                ..Completion::default()
            };
            self.csts = 1;
        }
    }

    fn submit(&mut self, qid: usize, tail: u32, mem: &File) -> io::Result<()> {
        let Some(sq) = self.sq.get_mut(qid).filter(|q| q.live) else {
            return Ok(());
        };
        if tail >= u32::from(sq.size) {
            return Ok(());
        }
        sq.tail = tail as u16;
        self.process(qid, mem)
    }

    fn advance_head(&mut self, qid: usize, head: u32) -> bool {
        let Some(cq) = self.cq.get_mut(qid).filter(|q| q.live) else {
            return false;
        };
        // The host may consume only entries the controller has posted.
        let outstanding = (cq.tail + cq.size - cq.head) % cq.size;
        if head >= u32::from(cq.size) || (head as u16 + cq.size - cq.head) % cq.size > outstanding {
            return false;
        }
        cq.head = head as u16;
        true
    }

    fn consume(&mut self, qid: usize, head: u32, mem: &File) -> io::Result<()> {
        if !self.advance_head(qid, head) {
            return Ok(());
        }
        // Submissions stalled on a full completion queue resume.
        for sqid in 0..QUEUES {
            if self
                .sq
                .get(sqid)
                .is_some_and(|q| q.live && usize::from(q.cq) == qid && q.head != q.tail)
            {
                self.process(sqid, mem)?;
            }
        }
        Ok(())
    }

    fn process(&mut self, sqid: usize, mem: &File) -> io::Result<()> {
        let ram = mem.metadata()?.len();
        loop {
            let Some(sq) = self
                .sq
                .get(sqid)
                .copied()
                .filter(|q| q.live && q.head != q.tail)
            else {
                return Ok(());
            };
            let Some(cq) = self.cq.get(usize::from(sq.cq)).copied().filter(|q| q.live) else {
                return Ok(());
            };
            if (cq.tail + 1) % cq.size == cq.head {
                return Ok(());
            }
            let at = sq.base + u64::from(sq.head) * 64;
            checked(ram, at, 64)?;
            let command = Command(read_at(mem, at)?);
            let head = (sq.head + 1) % sq.size;
            if let Some(q) = self.sq.get_mut(sqid) {
                q.head = head;
            }
            let outcome = if !command.plain() {
                Some((INVALID_FIELD, 0))
            } else if sqid == 0 {
                self.admin(&command, ram, mem)?
            } else {
                Some(self.io(&command, ram, mem)?)
            };
            if let Some((status, result)) = outcome {
                let entry = Entry {
                    result,
                    head,
                    sqid: sqid as u16,
                    id: command.id(),
                    status,
                };
                self.complete(usize::from(sq.cq), entry, mem)?;
            }
        }
    }

    fn complete(&mut self, cqid: usize, entry: Entry, mem: &impl FileExt) -> io::Result<()> {
        let Some(cq) = self.cq.get_mut(cqid) else {
            return Ok(());
        };
        let mut bytes = [0; 16];
        store(&mut bytes, 0, &entry.result.to_le_bytes())?;
        store(&mut bytes, 8, &entry.head.to_le_bytes())?;
        store(&mut bytes, 10, &entry.sqid.to_le_bytes())?;
        store(&mut bytes, 12, &entry.id.to_le_bytes())?;
        store(
            &mut bytes,
            14,
            &(entry.status << 1 | u16::from(cq.phase)).to_le_bytes(),
        )?;
        // Polling guests treat the phase bit as publication.
        publish(mem, cq.base + u64::from(cq.tail) * 16, bytes, 14)?;
        cq.tail = (cq.tail + 1) % cq.size;
        if cq.tail == 0 {
            cq.phase = !cq.phase;
        }
        Ok(())
    }

    /// A held asynchronous event request completes no entry.
    fn admin(&mut self, cmd: &Command, ram: u64, mem: &File) -> io::Result<Option<(u16, u32)>> {
        let qid = (cmd.dword(10) & 0xffff) as usize;
        let size = (cmd.dword(10) >> 16) + 1;
        let flags = cmd.dword(11);
        let base = cmd.prp().0;
        let status = match cmd.opcode() {
            0x00 => match self.sq.get_mut(qid).filter(|q| qid != 0 && q.live) {
                Some(sq) => {
                    *sq = Submission::default();
                    SUCCESS
                }
                None => INVALID_QUEUE,
            },
            0x01 => {
                let cqid = flags >> 16;
                if qid == 0 || self.sq.get(qid).is_none_or(|q| q.live) {
                    INVALID_QUEUE
                } else if !(2..=ENTRIES).contains(&size) {
                    QUEUE_SIZE
                } else if cqid == 0 || self.cq.get(cqid as usize).is_none_or(|q| !q.live) {
                    CQ_INVALID
                } else if flags & 1 == 0
                    || self.cc >> 16 & 0xf != 6
                    || base & (PAGE - 1) != 0
                    || checked(ram, base, size as usize * 64).is_err()
                {
                    INVALID_FIELD
                } else {
                    if let Some(sq) = self.sq.get_mut(qid) {
                        *sq = Submission {
                            base,
                            size: size as u16,
                            cq: cqid as u16,
                            live: true,
                            ..Submission::default()
                        };
                    }
                    SUCCESS
                }
            }
            // Left open, as by a disk that does not answer.
            0x02 if self.health == Some(Health::Silent) && cmd.dword(10) & 0xff == 2 => {
                return Ok(None);
            }
            0x02 => {
                let dwords = u64::from(cmd.dword(10) >> 16 | (flags & 0xffff) << 16) + 1;
                let len = dwords * 4;
                if !matches!(cmd.dword(10) & 0xff, 1..=3)
                    || len > MAX_TRANSFER
                    || cmd.dword(12) | cmd.dword(13) != 0
                {
                    INVALID_FIELD
                } else {
                    let page = match self.health {
                        Some(health) if cmd.dword(10) & 0xff == 2 => health.nvme_log(),
                        _ => [0; crate::disk_health::PAGE],
                    };
                    walk(mem, ram, cmd.prp(), len, |addr, at, n| {
                        mem.write_all_at(ZERO.get(..n).unwrap_or_default(), addr)?;
                        let told = page.get(at as usize..).unwrap_or_default();
                        mem.write_all_at(told.get(..n).unwrap_or(told), addr)?;
                        Ok(SUCCESS)
                    })?
                }
            }
            0x04 => {
                if qid == 0 || self.cq.get(qid).is_none_or(|q| !q.live) {
                    INVALID_QUEUE
                } else if self.sq.iter().any(|q| q.live && usize::from(q.cq) == qid) {
                    QUEUE_DELETION
                } else {
                    if let Some(cq) = self.cq.get_mut(qid) {
                        *cq = Completion::default();
                    }
                    SUCCESS
                }
            }
            0x05 => {
                if qid == 0 || self.cq.get(qid).is_none_or(|q| q.live) {
                    INVALID_QUEUE
                } else if !(2..=ENTRIES).contains(&size) {
                    QUEUE_SIZE
                } else if flags >> 16 != 0 {
                    INVALID_VECTOR
                } else if flags & 1 == 0
                    || self.cc >> 20 & 0xf != 4
                    || base & (PAGE - 1) != 0
                    || checked(ram, base, size as usize * 16).is_err()
                {
                    INVALID_FIELD
                } else {
                    if let Some(cq) = self.cq.get_mut(qid) {
                        *cq = Completion {
                            base,
                            size: size as u16,
                            phase: true,
                            interrupts: flags & 2 != 0,
                            live: true,
                            ..Completion::default()
                        };
                    }
                    SUCCESS
                }
            }
            0x06 => self.identify(cmd, ram, mem)?,
            0x08 => return Ok(Some((SUCCESS, 1))),
            0x09 => return Ok(Some(self.set_feature(cmd.dword(10) & 0xff, flags))),
            0x0a => return Ok(Some(self.feature(cmd.dword(10) & 0xff))),
            0x0c if self.events < AER_LIMIT => {
                self.events += 1;
                return Ok(None);
            }
            0x0c => AER_EXCEEDED,
            _ => INVALID_OPCODE,
        };
        Ok(Some((status, 0)))
    }

    fn queues(&self) -> u32 {
        let count = QUEUES as u32 - 2;
        count << 16 | count
    }

    fn set_feature(&mut self, id: u32, value: u32) -> (u16, u32) {
        match id {
            0x07 if value & 0xffff != 0xffff && value >> 16 != 0xffff => (SUCCESS, self.queues()),
            0x06 => {
                let enabled = value & 1 != 0;
                if self.write_cache && !enabled && !self.flush() {
                    return (INTERNAL_ERROR, 0);
                }
                self.write_cache = enabled;
                (SUCCESS, 0)
            }
            0x02 if value & 0x1f == 0 => (SUCCESS, 0),
            0x04 | 0x08 | 0x0b => (SUCCESS, 0),
            _ => (INVALID_FIELD, 0),
        }
    }

    fn feature(&self, id: u32) -> (u16, u32) {
        match id {
            0x07 => (SUCCESS, self.queues()),
            0x06 => (SUCCESS, u32::from(self.write_cache)),
            0x02 | 0x04 | 0x08 | 0x0b => (SUCCESS, 0),
            _ => (INVALID_FIELD, 0),
        }
    }

    fn identify(&self, cmd: &Command, ram: u64, mem: &File) -> io::Result<u16> {
        let mut page = [0; PAGE as usize];
        let nsid = cmd.nsid();
        match cmd.dword(10) & 0xff {
            0 | 3 if nsid != 1 => return Ok(INVALID_NAMESPACE),
            0 => self.namespace(&mut page)?,
            1 => self.controller(&mut page)?,
            2 if nsid >= 0xffff_fffe => return Ok(INVALID_FIELD),
            2 if nsid == 0 => store(&mut page, 0, &1u32.to_le_bytes())?,
            3 => {
                // A UUID descriptor, version 8, derived from the disk serial.
                // All twenty bytes count: serials can differ only at the end.
                let mut uuid = [0; 16];
                for (n, byte) in self.disk.serial().iter().enumerate() {
                    if let Some(slot) = uuid.get_mut(n % 16) {
                        *slot ^= *byte;
                    }
                }
                let [.., six, _, eight, _, _, _, _, _, _, _] = &mut uuid;
                *six = (*six & 0x0f) | 0x80;
                *eight = (*eight & 0x3f) | 0x80;
                store(&mut page, 0, &[3, 16, 0, 0])?;
                store(&mut page, 4, &uuid)?;
            }
            // Nothing is active above namespace 1, and the NVM command set
            // has no further limits.
            2 => (),
            6 if cmd.dword(11) >> 24 == 0 => (),
            _ => return Ok(INVALID_FIELD),
        }
        walk(mem, ram, cmd.prp(), PAGE, |addr, offset, n| {
            let at = offset as usize;
            let bytes = page
                .get(at..at + n)
                .ok_or_else(|| invalid("identify range"))?;
            mem.write_all_at(bytes, addr)?;
            Ok(SUCCESS)
        })
    }

    fn controller(&self, page: &mut [u8]) -> io::Result<()> {
        store(page, 0, &0x1b36u16.to_le_bytes())?;
        store(page, 2, &0x1af4u16.to_le_bytes())?;
        let serial = self.disk.serial();
        text(page, 4, 20, serial)?;
        text(page, 24, 40, b"td-vmm NVMe")?;
        text(page, 64, 8, b"1.0")?;
        // Recommended arbitration burst, then the transfer limit.
        store(page, 72, &[6])?;
        store(page, 77, &[MDTS])?;
        store(page, 80, &0x0001_0400u32.to_le_bytes())?;
        // An I/O controller.
        store(page, 111, &[1])?;
        // Abort limit, event limit and one read-only firmware slot.
        store(page, 258, &[3, AER_LIMIT - 1, 3])?;
        store(page, 512, &[0x66, 0x44])?;
        store(page, 516, &1u32.to_le_bytes())?;
        // A volatile write cache, flushed on request.
        store(page, 525, &[1])?;
        let name = serial.iter().take_while(|b| **b != 0).count();
        let prefix = b"nqn.2026-12.org.tdlinux:td-vmm:";
        store(page, 768, prefix)?;
        store(
            page,
            768 + prefix.len(),
            serial.get(..name).ok_or_else(|| invalid("serial"))?,
        )?;
        // Power state 0 draws at most 25 W.
        store(page, 2048, &2500u16.to_le_bytes())
    }

    fn namespace(&self, page: &mut [u8]) -> io::Result<()> {
        let block = self.disk.sector_size();
        let blocks = self.disk.bytes() / u64::from(block);
        for at in [0, 8, 16] {
            store(page, at, &blocks.to_le_bytes())?;
        }
        store(page, 99, &[u8::from(!self.disk.writable())])?;
        store(page, 130, &[block.trailing_zeros() as u8])
    }

    fn io(&mut self, cmd: &Command, ram: u64, mem: &File) -> io::Result<(u16, u32)> {
        let nsid = cmd.nsid();
        let disk = self.disk.image();
        let status = match cmd.opcode() {
            0x00 if nsid != 1 && nsid != u32::MAX => INVALID_NAMESPACE,
            0x00 if !self.disk.writable() || disk.sync_data().is_ok() => SUCCESS,
            0x00 => WRITE_FAULT,
            0x01 | 0x02 if nsid != 1 => INVALID_NAMESPACE,
            op @ (0x01 | 0x02) => {
                let write = op == 1;
                let block = u64::from(self.disk.sector_size());
                let start = u64::from(cmd.dword(10)) | u64::from(cmd.dword(11)) << 32;
                let count = u64::from(cmd.dword(12) & 0xffff) + 1;
                let len = count * block;
                if len > MAX_TRANSFER {
                    INVALID_FIELD
                } else if start
                    .checked_add(count)
                    .is_none_or(|end| end > self.disk.bytes() / block)
                {
                    LBA_RANGE
                } else if write && !self.disk.writable() {
                    WRITE_PROTECTED
                } else {
                    let base = start * block;
                    let mut chunk = ZERO;
                    let status = walk(mem, ram, cmd.prp(), len, |addr, offset, n| {
                        let buffer = chunk.get_mut(..n).ok_or_else(|| invalid("NVMe segment"))?;
                        Ok(if write {
                            mem.read_exact_at(buffer, addr)?;
                            if disk.write_all_at(buffer, base + offset).is_ok() {
                                SUCCESS
                            } else {
                                WRITE_FAULT
                            }
                        } else if disk.read_exact_at(buffer, base + offset).is_ok() {
                            mem.write_all_at(buffer, addr)?;
                            SUCCESS
                        } else {
                            READ_ERROR
                        })
                    })?;
                    let durable = cmd.dword(12) & 1 << 30 != 0 || !self.write_cache;
                    if status == SUCCESS && write && durable && disk.sync_data().is_err() {
                        WRITE_FAULT
                    } else {
                        status
                    }
                }
            }
            _ => INVALID_OPCODE,
        };
        Ok((status, 0))
    }
}

struct Entry {
    result: u32,
    head: u16,
    sqid: u16,
    id: u16,
    status: u16,
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::fs;

    const BAR: u64 = 0xe000_4000;
    const ASQ: u64 = 0x1000;
    const ACQ: u64 = 0x2000;
    const IOSQ: u64 = 0x3000;
    const IOCQ: u64 = 0x4000;
    const LIST: u64 = 0x5000;
    const PAGE_OUT: u64 = 0x6000;
    const DATA: u64 = 0x10000;

    struct Rig {
        _dir: td_fs::TempDir,
        image: std::path::PathBuf,
        mem: File,
        nvme: Controller,
        tails: [u16; 2],
    }

    impl Rig {
        fn new(bytes: usize, writable: bool, sector: u32, queue: u32) -> io::Result<Self> {
            let dir = td_fs::TempDir::new("td-vmm-nvme")?;
            let image = dir.path().join("disk");
            fs::write(&image, vec![0xee; bytes])?;
            let mem = File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(dir.path().join("ram"))?;
            mem.set_len(1 << 20)?;
            let mut disk = Block::install_target(&image, writable)?;
            disk.set_sector_size(sector)?;
            let mut nvme = Controller::new(disk, 0x10_0000, BAR as u32);
            nvme.config(4, &mut 6u16.to_le_bytes(), false)?;
            let mut rig = Self {
                _dir: dir,
                image,
                mem,
                nvme,
                tails: [0; 2],
            };
            rig.write(0x24, (queue - 1) << 16 | (queue - 1))?;
            for (at, base) in [(0x28, ASQ), (0x30, ACQ)] {
                rig.write(at, base as u32)?;
                rig.write(at + 4, 0)?;
            }
            rig.write(0x14, 1 | 6 << 16 | 4 << 20)?;
            Ok(rig)
        }

        fn write(&mut self, offset: u64, value: u32) -> io::Result<()> {
            self.nvme
                .access(BAR + offset, &mut value.to_le_bytes(), true, &self.mem)
        }

        fn read(&mut self, offset: u64) -> io::Result<u32> {
            let mut word = [0xff; 4];
            self.nvme
                .access(BAR + offset, &mut word, false, &self.mem)?;
            Ok(u32::from_le_bytes(word))
        }

        fn submit(&mut self, queue: usize, size: u16, dwords: &[(usize, u32)]) -> io::Result<()> {
            let mut entry = [0u8; 64];
            for (n, value) in dwords {
                store(&mut entry, n * 4, &value.to_le_bytes())?;
            }
            let base = if queue == 0 { ASQ } else { IOSQ };
            let slot = self.tails[queue];
            self.mem.write_all_at(&entry, base + u64::from(slot) * 64)?;
            self.tails[queue] = (slot + 1) % size;
            let tail = u32::from(self.tails[queue]);
            self.write(0x1000 + queue as u64 * 8, tail)
        }

        /// The command ID, phase, status and result of a completion entry.
        fn completion(&self, queue: usize, slot: u16) -> io::Result<(u16, bool, u16, u32)> {
            let base = if queue == 0 { ACQ } else { IOCQ };
            let entry: [u8; 16] = read_at(&self.mem, base + u64::from(slot) * 16)?;
            let dw3 = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]);
            let result = u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]);
            Ok((dw3 as u16, dw3 >> 16 & 1 != 0, (dw3 >> 17) as u16, result))
        }

        fn admin(&mut self, slot: u16, dwords: &[(usize, u32)]) -> io::Result<u16> {
            self.submit(0, 4, dwords)?;
            let (id, phase, status, _) = self.completion(0, slot)?;
            assert_eq!((id, phase), ((dwords[0].1 >> 16) as u16, true));
            Ok(status)
        }

        fn create_io_queues(&mut self, slot: u16) -> io::Result<()> {
            let cq = [
                (0, 5 | 0x10 << 16),
                (6, IOCQ as u32),
                (10, 3 << 16 | 1),
                (11, 3),
            ];
            assert_eq!(self.admin(slot, &cq)?, SUCCESS);
            let sq = [
                (0, 1 | 0x11 << 16),
                (6, IOSQ as u32),
                (10, 3 << 16 | 1),
                (11, 1 << 16 | 1),
            ];
            assert_eq!(self.admin(slot + 1, &sq)?, SUCCESS);
            Ok(())
        }
    }

    #[test]
    fn firmware_and_linux_bring_up_identify_one_namespace() -> io::Result<()> {
        let mut rig = Rig::new(64 << 10, true, 4096, 4)?;
        assert_eq!(rig.read(0x1c)?, 1);
        assert_eq!(rig.read(0)?, 0x1401_00ff);
        assert_eq!(rig.read(4)?, 1 << 5);
        assert!(!rig.nvme.interrupt());

        let identify = [(0, 6 | 0x21 << 16), (6, PAGE_OUT as u32), (10, 1)];
        assert_eq!(rig.admin(0, &identify)?, SUCCESS);
        let page: [u8; 1024] = read_at(&rig.mem, PAGE_OUT)?;
        assert_eq!(&page[4..24], b"td-install-test     ");
        assert_eq!(&page[516..520], &1u32.to_le_bytes());
        assert_eq!(
            &page[768..814],
            b"nqn.2026-12.org.tdlinux:td-vmm:td-install-test"
        );
        assert!(rig.nvme.interrupt());
        let mut status = [0; 2];
        rig.nvme.config(6, &mut status, true)?;
        assert_eq!(status, [8, 0]);
        rig.write(0x0c, 1)?;
        assert!(!rig.nvme.interrupt());
        rig.write(0x10, 1)?;
        rig.write(0x1004, 1)?;
        assert!(!rig.nvme.interrupt());

        let namespace = [(0, 6 | 0x22 << 16), (1, 1), (6, PAGE_OUT as u32)];
        assert_eq!(rig.admin(1, &namespace)?, SUCCESS);
        let page: [u8; 132] = read_at(&rig.mem, PAGE_OUT)?;
        assert_eq!(&page[0..8], &16u64.to_le_bytes());
        assert_eq!((page[99], page[130]), (0, 12));
        let active = [(0, 6 | 0x23 << 16), (6, PAGE_OUT as u32), (10, 2)];
        assert_eq!(rig.admin(2, &active)?, SUCCESS);
        assert_eq!(read_at::<8>(&rig.mem, PAGE_OUT)?, [1, 0, 0, 0, 0, 0, 0, 0]);
        let other = [(0, 6 | 0x24 << 16), (1, 2), (6, PAGE_OUT as u32)];
        assert_eq!(rig.admin(3, &other)?, INVALID_NAMESPACE);
        Ok(())
    }

    #[test]
    fn io_follows_prp_lists_and_rejects_out_of_range_blocks() -> io::Result<()> {
        let mut rig = Rig::new(64 << 10, true, 512, 4)?;
        rig.create_io_queues(0)?;
        let queues = [(0, 9 | 0x12 << 16), (10, 7), (11, 0x0004_0004)];
        assert_eq!(rig.admin(2, &queues)?, SUCCESS);
        assert_eq!(rig.completion(0, 2)?.3, 0x0007_0007);

        // 12 KiB starting 512 bytes into a page spans four pages.
        let pattern: Vec<u8> = (0..12288u32).map(|n| (n % 251) as u8).collect();
        rig.mem.write_all_at(&pattern, DATA + 0x200)?;
        for (n, page) in [DATA + 0x1000, DATA + 0x2000, DATA + 0x3000]
            .iter()
            .enumerate()
        {
            rig.mem
                .write_all_at(&page.to_le_bytes(), LIST + n as u64 * 8)?;
        }
        let write = [
            (0, 1 | 0x30 << 16),
            (1, 1),
            (6, DATA as u32 + 0x200),
            (8, LIST as u32),
            (10, 8),
            (12, 23),
        ];
        rig.submit(1, 4, &write)?;
        assert_eq!(rig.completion(1, 0)?, (0x30, true, SUCCESS, 0));
        let disk = fs::read(&rig.image)?;
        assert_eq!(&disk[4096..4096 + 12288], &pattern[..]);
        assert_eq!(disk[4095], 0xee);

        let read = [
            (0, 2 | 0x31 << 16),
            (1, 1),
            (6, 0x8000),
            (8, 0x9000),
            (10, 8),
            (12, 15),
        ];
        rig.submit(1, 4, &read)?;
        assert_eq!(rig.completion(1, 1)?.2, SUCCESS);
        assert_eq!(read_at::<4096>(&rig.mem, 0x9000)?[..], pattern[4096..8192]);

        let beyond = [(0, 2 | 0x32 << 16), (1, 1), (6, 0x8000), (10, 127), (12, 1)];
        rig.submit(1, 4, &beyond)?;
        assert_eq!(rig.completion(1, 2)?.2, LBA_RANGE);
        rig.write(0x100c, 3)?;
        rig.submit(1, 4, &[(0, 0x7f | 0x33 << 16), (1, 1)])?;
        assert_eq!(rig.completion(1, 3)?.2, INVALID_OPCODE);
        rig.submit(1, 4, &[(0, 0x34 << 16), (1, u32::MAX)])?;
        assert_eq!(rig.completion(1, 0)?, (0x34, false, SUCCESS, 0));

        rig.write(0x1004, 3)?;
        let busy = [(0, 4 | 0x13 << 16), (10, 1)];
        assert_eq!(rig.admin(3, &busy)?, QUEUE_DELETION);
        Ok(())
    }

    #[test]
    fn made_up_health_is_told_in_log_two_alone() -> io::Result<()> {
        let log = |slot: u32, id: u32| {
            [
                (0, 2 | slot << 16),
                (1, u32::MAX),
                (6, PAGE_OUT as u32),
                (10, 127 << 16 | id),
            ]
        };
        let mut rig = Rig::new(8192, true, 512, 4)?;
        assert_eq!(rig.admin(0, &log(0x20, 2))?, SUCCESS);
        assert_eq!(read_at::<512>(&rig.mem, PAGE_OUT)?, [0; 512]);
        rig.nvme.set_health(Health::Failing);
        assert_eq!(rig.admin(1, &log(0x21, 2))?, SUCCESS);
        let page = read_at::<512>(&rig.mem, PAGE_OUT)?;
        assert_eq!((page[5], page[160]), (3, 12));
        assert_eq!(rig.admin(2, &log(0x22, 1))?, SUCCESS);
        assert_eq!(read_at::<512>(&rig.mem, PAGE_OUT)?, [0; 512]);
        Ok(())
    }

    #[test]
    fn protected_namespaces_refuse_writes_before_touching_the_image() -> io::Result<()> {
        let mut rig = Rig::new(8192, false, 512, 4)?;
        let namespace = [(0, 6 | 0x20 << 16), (1, 1), (6, PAGE_OUT as u32)];
        assert_eq!(rig.admin(0, &namespace)?, SUCCESS);
        assert_eq!(read_at::<1>(&rig.mem, PAGE_OUT + 99)?, [1]);
        rig.create_io_queues(1)?;
        rig.submit(1, 4, &[(0, 1 | 0x40 << 16), (1, 1), (6, DATA as u32)])?;
        assert_eq!(rig.completion(1, 0)?.2, WRITE_PROTECTED);
        rig.submit(1, 4, &[(0, 2 | 0x41 << 16), (1, 1), (6, 0xff_ff00)])?;
        assert_eq!(rig.completion(1, 1)?.2, TRANSFER_ERROR);
        assert_eq!(fs::read(&rig.image)?, vec![0xee; 8192]);
        Ok(())
    }

    #[test]
    fn a_full_completion_queue_holds_submissions_until_the_host_consumes() -> io::Result<()> {
        let mut rig = Rig::new(4096, true, 512, 2)?;
        let abort = |id: u32| [(0, 8 | id << 16)];
        rig.submit(0, 2, &abort(1))?;
        assert_eq!(rig.completion(0, 0)?, (1, true, SUCCESS, 1));
        rig.submit(0, 2, &abort(2))?;
        assert_eq!(rig.completion(0, 1)?.0, 0);
        assert!(rig.nvme.interrupt());
        assert!(rig.nvme.defer_write(0x1004, &1u32.to_le_bytes())?);
        assert!(!rig.nvme.interrupt());
        rig.write(0x1004, 1)?;
        assert!(rig.nvme.interrupt());
        assert!(!rig.nvme.defer_write(0x1004, &0u32.to_le_bytes())?);
        assert_eq!(rig.completion(0, 1)?, (2, true, SUCCESS, 1));
        rig.write(0x1004, 0)?;
        rig.submit(0, 2, &abort(3))?;
        assert_eq!(rig.completion(0, 0)?, (3, false, SUCCESS, 1));
        Ok(())
    }

    #[test]
    fn event_requests_stay_pending_and_reset_discards_every_queue() -> io::Result<()> {
        let mut rig = Rig::new(4096, true, 512, 8)?;
        for _ in 0..AER_LIMIT {
            rig.submit(0, 8, &[(0, 0x0c)])?;
        }
        assert!(!rig.nvme.interrupt());
        rig.submit(0, 8, &[(0, 0x0c | 9 << 16)])?;
        assert_eq!(rig.completion(0, 0)?, (9, true, AER_EXCEEDED, 0));

        rig.write(0x14, 1 | 1 << 14 | 6 << 16 | 4 << 20)?;
        assert_eq!(rig.read(0x1c)?, 9);
        rig.write(0x14, 0)?;
        assert_eq!(rig.read(0x1c)?, 0);
        rig.write(0x1000, 1)?;
        assert!(!rig.nvme.interrupt());
        rig.write(0x14, 1 | 6 << 16 | 4 << 20)?;
        assert_eq!(rig.read(0x1c)?, 1);

        rig.write(0x24, 0)?;
        rig.write(0x14, 0)?;
        rig.write(0x14, 1)?;
        assert_eq!(rig.read(0x1c)?, 2);
        Ok(())
    }

    #[test]
    fn a_prp_list_chains_through_its_last_slot() -> io::Result<()> {
        let mut rig = Rig::new(64 << 10, true, 512, 4)?;
        rig.create_io_queues(0)?;
        let pages = [DATA, DATA + 0x2000, DATA + 0x4000, DATA + 0x6000];
        for (n, page) in pages.iter().enumerate() {
            rig.mem.write_all_at(&[n as u8 + 1; 4096], *page)?;
        }
        // Two slots: one data page, then a pointer to the next list.
        let first = LIST + 0xff0;
        rig.mem.write_all_at(&pages[1].to_le_bytes(), first)?;
        rig.mem.write_all_at(&0x7000u64.to_le_bytes(), first + 8)?;
        rig.mem.write_all_at(&pages[2].to_le_bytes(), 0x7000)?;
        rig.mem.write_all_at(&pages[3].to_le_bytes(), 0x7008)?;
        let write = [
            (0, 1 | 0x50 << 16),
            (1, 1),
            (6, DATA as u32),
            (8, first as u32),
            (12, 31),
        ];
        rig.submit(1, 4, &write)?;
        assert_eq!(rig.completion(1, 0)?.2, SUCCESS);
        let disk = fs::read(&rig.image)?;
        for n in 0..4 {
            assert!(disk[n * 4096..(n + 1) * 4096]
                .iter()
                .all(|b| *b == n as u8 + 1));
        }

        // A second data page must start on a page boundary.
        let misaligned = [
            (0, 2 | 0x51 << 16),
            (1, 1),
            (6, DATA as u32),
            (8, 0x9010),
            (12, 15),
        ];
        rig.submit(1, 4, &misaligned)?;
        assert_eq!(rig.completion(1, 1)?.2, PRP_OFFSET);
        Ok(())
    }

    #[test]
    fn pci_and_queue_controls_bound_the_shared_interrupt() -> io::Result<()> {
        let mut rig = Rig::new(4096, true, 512, 4)?;
        let mut bar = u32::MAX.to_le_bytes();
        rig.nvme.config(0x10, &mut bar, false)?;
        rig.nvme.config(0x10, &mut bar, true)?;
        assert_eq!(u32::from_le_bytes(bar), 0xffff_c000);
        rig.nvme
            .config(0x10, &mut (BAR as u32).to_le_bytes(), false)?;

        rig.submit(0, 4, &[(0, 8 | 1 << 16)])?;
        assert!(rig.nvme.interrupt());
        rig.nvme.config(4, &mut 0x406u16.to_le_bytes(), false)?;
        assert!(!rig.nvme.interrupt());
        let mut status = [0; 2];
        rig.nvme.config(6, &mut status, true)?;
        assert_eq!(status, [8, 0]);
        rig.nvme.config(4, &mut 6u16.to_le_bytes(), false)?;
        // Only one entry is outstanding.
        rig.write(0x1004, 2)?;
        assert!(rig.nvme.interrupt());
        rig.write(0x1004, 1)?;
        assert!(!rig.nvme.interrupt());

        // An I/O completion queue without interrupts never asserts INTx.
        let cq = [
            (0, 5 | 2 << 16),
            (6, IOCQ as u32),
            (10, 3 << 16 | 1),
            (11, 1),
        ];
        rig.submit(0, 4, &cq)?;
        assert_eq!(rig.completion(0, 1)?.2, SUCCESS);
        rig.write(0x1004, 2)?;
        let sq = [
            (0, 1 | 3 << 16),
            (6, IOSQ as u32),
            (10, 3 << 16 | 1),
            (11, 1 << 16 | 1),
        ];
        rig.submit(0, 4, &sq)?;
        rig.write(0x1004, 3)?;
        rig.submit(1, 4, &[(0, 4 << 16), (1, 1)])?;
        assert_eq!(rig.completion(1, 0)?, (4, true, SUCCESS, 0));
        assert!(!rig.nvme.interrupt());

        rig.submit(0, 4, &[(0, 5 << 16), (10, 1)])?;
        assert_eq!(rig.completion(0, 3)?.2, SUCCESS);
        rig.submit(0, 4, &[(0, 4 | 6 << 16), (10, 1)])?;
        assert_eq!(rig.completion(0, 0)?, (6, false, SUCCESS, 0));
        rig.write(0x1004, 1)?;
        rig.submit(0, 4, &[(0, 4 | 7 << 16), (10, 1)])?;
        assert_eq!(rig.completion(0, 1)?.2, INVALID_QUEUE);
        Ok(())
    }

    #[test]
    fn shutdown_in_the_enabling_write_still_readies_the_controller() -> io::Result<()> {
        let mut rig = Rig::new(4096, true, 512, 4)?;
        rig.write(0x14, 0)?;
        rig.write(0x14, 1 | 1 << 14 | 6 << 16 | 4 << 20)?;
        assert_eq!(rig.read(0x1c)?, 9);
        rig.write(0x14, 1 | 6 << 16 | 4 << 20)?;
        assert_eq!(rig.read(0x1c)?, 1);

        let descriptors = [(0, 6 | 8 << 16), (1, 1), (6, PAGE_OUT as u32), (10, 3)];
        assert_eq!(rig.admin(0, &descriptors)?, SUCCESS);
        let list: [u8; 24] = read_at(&rig.mem, PAGE_OUT)?;
        assert_eq!(list[..4], [3, 16, 0, 0]);
        assert_eq!(list[4..10], *b"td-ins");
        assert_eq!(
            (list[10], list[12]),
            (b't' & 0x0f | 0x80, b'l' & 0x3f | 0x80)
        );
        assert_eq!(list[20..], [0; 4]);
        Ok(())
    }

    #[test]
    fn a_polling_guest_never_takes_half_a_completion() -> io::Result<()> {
        let mut rig = Rig::new(4096, true, 512, 4)?;
        let mem = crate::virtio::torn::Polled::new(0x8000);
        // Into the second lap, where the phase to wait for is clear.
        for n in 0..6u16 {
            let slot = u64::from(n % 4);
            let entry = Entry {
                result: 0x0102_0304 + u32::from(n),
                head: 0x0506 + n,
                sqid: 0x0708 + n,
                id: 0x090a + n,
                status: INVALID_QUEUE + (n << 8) + n,
            };
            let mut whole = Vec::new();
            whole.extend(entry.result.to_le_bytes());
            whole.extend([0; 4]);
            whole.extend(
                [entry.head, entry.sqid, entry.id]
                    .map(u16::to_le_bytes)
                    .concat(),
            );
            whole.extend((entry.status << 1 | u16::from(n < 4)).to_le_bytes());
            mem.wait(ACQ + slot * 16 + 14, n < 4);
            rig.nvme.complete(0, entry, &mem)?;
            assert_eq!(mem.whole(), Some(whole), "{n}");
        }
        Ok(())
    }
}
