//! Modern virtio PCI transport for small fixed-queue devices.
use crate::{
    invalid,
    virtio::{store, value, Cursor, Ring, QUEUE},
};
use std::{fs::File, io};

pub(super) trait Backend<const N: usize> {
    const ID: u16;
    /// Device-specific feature bits required in addition to VERSION_1.
    const REQUIRED: u32 = 0;
    const CLASS: [u8; 4];
    const CONFIG_LEN: usize;
    fn config(&mut self, offset: usize, data: &mut [u8], write: bool);
    fn reset(&mut self);
    fn bus_master(&mut self, _enabled: bool) {}
    fn notify(&mut self, queue: u32, queues: &mut [Queue; N], mem: &File) -> io::Result<bool>;
}

#[derive(Clone, Copy)]
pub(super) struct Queue {
    pub(super) ring: Ring,
    pub(super) cursor: Cursor,
    pub(super) enabled: bool,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            ring: Ring {
                table: 0,
                avail: 0,
                used: 0,
                size: QUEUE,
            },
            cursor: Cursor::default(),
            enabled: false,
        }
    }
}

pub(super) struct Function<B, const N: usize> {
    low_end: usize,
    pub(super) command: u16,
    bar: u32,
    feature_select: u32,
    driver_select: u32,
    negotiated: [u32; 2],
    pub(super) status: u8,
    selected: u16,
    pub(super) queues: [Queue; N],
    pub(super) irq: bool,
    proxy: [u8; 16],
    pub(super) backend: B,
}
impl<B: Backend<N>, const N: usize> Function<B, N> {
    pub(super) fn with_backend(backend: B, low_end: usize, bar: u32) -> Self {
        Self {
            low_end,
            command: 0,
            bar,
            feature_select: 0,
            driver_select: 0,
            negotiated: [0; 2],
            status: 0,
            selected: 0,
            queues: [Queue::default(); N],
            irq: false,
            proxy: [0; 16],
            backend,
        }
    }

    pub(super) fn detach(&mut self) {
        self.reset();
        self.command = 0;
        self.status = 0;
        self.proxy = [0; 16];
        self.bar = 0;
    }

    fn reset(&mut self) {
        self.negotiated = [0; 2];
        self.feature_select = 0;
        self.driver_select = 0;
        self.queues = [Queue::default(); N];
        self.backend.reset();
        self.selected = 0;
        self.irq = false;
    }

    pub(super) fn interrupt(&self) -> bool {
        self.command & 0x400 == 0 && self.irq
    }

    /// A completion's interrupt, for the shared line's tests.
    #[cfg(test)]
    pub(super) fn raise(&mut self) {
        self.irq = true;
    }

    pub(super) fn config(
        &mut self,
        offset: usize,
        data: &mut [u8],
        read: bool,
        mem: &File,
    ) -> io::Result<()> {
        if (0x88..0x98).contains(&offset) {
            let start = offset - 0x88;
            if start >= 12 && self.proxy.first() == Some(&0) {
                let size = value(
                    self.proxy
                        .get(8..12)
                        .ok_or_else(|| invalid("PCI proxy length"))?,
                )? as usize;
                let at = value(
                    self.proxy
                        .get(4..8)
                        .ok_or_else(|| invalid("PCI proxy offset"))?,
                )? as usize;
                if matches!(size, 1 | 2 | 4) && at.is_multiple_of(size) && at < 4096 {
                    if !read {
                        store(&mut self.proxy, start, data)?;
                    }
                    let mut register = [0; 4];
                    let buf = register
                        .get_mut(..size)
                        .ok_or_else(|| invalid("PCI proxy size"))?;
                    buf.copy_from_slice(
                        self.proxy
                            .get(12..12 + size)
                            .ok_or_else(|| invalid("PCI proxy data"))?,
                    );
                    self.register(at, buf, !read, mem)?;
                    store(&mut self.proxy, 12, buf)?;
                }
            }
            if read {
                if let Some(src) = self.proxy.get(start..).and_then(|b| b.get(..data.len())) {
                    data.copy_from_slice(src);
                }
            } else if start == 0 || (4..12).contains(&start) {
                store(&mut self.proxy, start, data)?;
            }
            return Ok(());
        }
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
                    self.backend.bus_master(self.command & 4 != 0);
                }
                (0x10, 4) => self.bar = value(data)? & !0xfff,
                _ => (),
            }
            return Ok(());
        }
        let mut cfg = [0; 256];
        store(
            &mut cfg,
            0,
            &(0x1040_1af4u32 + (u32::from(B::ID) << 16)).to_le_bytes(),
        )?;
        store(&mut cfg, 4, &self.command.to_le_bytes())?;
        store(
            &mut cfg,
            6,
            &(0x10 | (u16::from(self.irq) << 3)).to_le_bytes(),
        )?;
        store(&mut cfg, 8, &B::CLASS)?;
        store(&mut cfg, 0x10, &self.bar.to_le_bytes())?;
        store(
            &mut cfg,
            0x2c,
            &(0x1af4u32 | (u32::from(B::ID) << 16)).to_le_bytes(),
        )?;
        store(&mut cfg, 0x34, &[0x40])?;
        store(&mut cfg, 0x3c, &[crate::virtio::IRQ, 1])?;
        for (at, next, size, kind, start, len) in [
            (0x40, 0x50, 16, 1, 0u32, 56u32),
            (0x50, 0x64, 20, 2, 0x80, 16),
            (0x64, 0x74, 16, 3, 0x100, 1),
            (0x74, 0x84, 16, 4, 0x200, B::CONFIG_LEN as u32),
            (0x84, 0, 20, 5, 0, 0),
        ] {
            store(&mut cfg, at, &[9, next, size, kind])?;
            store(&mut cfg, at + 8, &start.to_le_bytes())?;
            store(&mut cfg, at + 12, &len.to_le_bytes())?;
        }
        store(&mut cfg, 0x60, &4u32.to_le_bytes())?;
        if let Some(slice) = cfg.get(offset..).and_then(|b| b.get(..data.len())) {
            data.copy_from_slice(slice);
        }
        Ok(())
    }

    pub(super) fn access(
        &mut self,
        addr: u64,
        data: &mut [u8],
        write: bool,
        mem: &File,
    ) -> io::Result<()> {
        if self.command & 2 == 0 || (self.bar as usize) < self.low_end || self.bar >= 0xfec0_0000 {
            return Ok(());
        }
        let Some(offset) = addr.checked_sub(u64::from(self.bar)).filter(|n| *n < 4096) else {
            return Ok(());
        };
        self.register(offset as usize, data, write, mem)
    }

    fn register(
        &mut self,
        offset: usize,
        data: &mut [u8],
        write: bool,
        mem: &File,
    ) -> io::Result<()> {
        if let Some(at) = offset.checked_sub(0x200) {
            if at
                .checked_add(data.len())
                .is_some_and(|end| end <= B::CONFIG_LEN)
            {
                self.backend.config(at, data, write);
            }
            return Ok(());
        }
        if !write {
            let mut cfg = [0; 0x101];
            let features = match self.feature_select {
                0 => B::REQUIRED,
                1 => 1,
                _ => 0,
            };
            store(&mut cfg, 4, &features.to_le_bytes())?;
            store(&mut cfg, 0, &self.feature_select.to_le_bytes())?;
            store(&mut cfg, 8, &self.driver_select.to_le_bytes())?;
            if let Some(features) = self.negotiated.get(self.driver_select as usize) {
                store(&mut cfg, 12, &features.to_le_bytes())?;
            }
            store(&mut cfg, 16, &u16::MAX.to_le_bytes())?;
            store(&mut cfg, 18, &(N as u16).to_le_bytes())?;
            store(&mut cfg, 20, &[self.status, 0])?;
            store(&mut cfg, 22, &self.selected.to_le_bytes())?;
            if let Some(q) = self.queues.get(usize::from(self.selected)) {
                store(&mut cfg, 24, &q.ring.size.to_le_bytes())?;
                store(&mut cfg, 26, &u16::MAX.to_le_bytes())?;
                store(&mut cfg, 28, &u16::from(q.enabled).to_le_bytes())?;
                store(&mut cfg, 30, &self.selected.to_le_bytes())?;
                for (at, addr) in [(32, q.ring.table), (40, q.ring.avail), (48, q.ring.used)] {
                    store(&mut cfg, at, &addr.to_le_bytes())?;
                }
            }
            store(&mut cfg, 0x100, &[u8::from(self.irq)])?;
            if let Some(slice) = cfg.get(offset..).and_then(|b| b.get(..data.len())) {
                data.copy_from_slice(slice);
            }
            if offset == 0x100 {
                self.irq = false;
            }
            return Ok(());
        }
        if (0x80..0x90).contains(&offset) && self.command & 4 != 0 && self.status & 0xcc == 12 {
            self.irq |= self.backend.notify(value(data)?, &mut self.queues, mem)?;
            return Ok(());
        }
        match (offset, data.len()) {
            (0, 4) => self.feature_select = value(data)?,
            (8, 4) => self.driver_select = value(data)?,
            (12, 4) if self.status & 8 == 0 => {
                if let Some(features) = self.negotiated.get_mut(self.driver_select as usize) {
                    *features = value(data)?;
                }
            }
            (20, 1) => {
                let mut status = value(data)? as u8;
                if status & 8 != 0 && self.negotiated != [B::REQUIRED, 1] {
                    status &= !8;
                }
                self.status = status;
                if status == 0 {
                    self.reset();
                }
            }
            (22, 2) => self.selected = value(data)? as u16,
            _ => {
                let Some(q) = self.queues.get_mut(usize::from(self.selected)) else {
                    return Ok(());
                };
                if !q.enabled {
                    match (offset, data.len()) {
                        (24, 2) => {
                            let size = value(data)? as u16;
                            if size.is_power_of_two() && size <= QUEUE {
                                q.ring.size = size;
                            }
                        }
                        (28, 2) if value(data)? == 1 => q.enabled = true,
                        (32..=55, 4 | 8) => {
                            let dest = match offset {
                                32..=39 => &mut q.ring.table,
                                40..=47 => &mut q.ring.avail,
                                _ => &mut q.ring.used,
                            };
                            let mut bytes = dest.to_le_bytes();
                            store(&mut bytes, offset % 8, data)?;
                            *dest = u64::from_le_bytes(bytes);
                        }
                        _ => (),
                    }
                }
            }
        }
        Ok(())
    }
}
