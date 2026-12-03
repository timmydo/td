//! A modern virtio PCI sound card with one stereo playback stream.
use crate::{
    invalid,
    virtio::{store, value, Cursor, Descriptor, Ring, QUEUE},
};
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::Path,
    time::{Duration, Instant},
};

const OK: u32 = 0x8000;
const BAD: u32 = 0x8001;
const IO_ERR: u32 = 0x8003;
const UNSUPPORTED: u32 = 0x8002;
const BYTES_PER_SECOND: u64 = 48_000 * 4;
const MAX_CAPTURE: u64 = 768 << 20;

#[derive(Clone, Copy)]
struct Queue {
    ring: Ring,
    cursor: Cursor,
    enabled: bool,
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

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Idle,
    Configured,
    Prepared,
    Playing,
    Stopped,
}

#[derive(Default)]
struct Stream {
    period: u32,
    state: State,
    next: Option<Instant>,
}

pub(super) struct Device {
    low_end: usize,
    command: u16,
    bar: u32,
    feature_select: u32,
    driver_select: u32,
    negotiated: [u32; 2],
    status: u8,
    selected: u16,
    queues: [Queue; 4],
    irq: bool,
    proxy: [u8; 16],
    stream: Stream,
    capture: Option<File>,
    written: u64,
}

impl Device {
    pub(super) fn new(path: Option<&Path>, low_end: usize, bar: u32) -> io::Result<Self> {
        let capture = if let Some(path) = path {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?;
            file.write_all(b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x80\xbb\0\0\0\xee\x02\0\x04\0\x10\0data\0\0\0\0")?;
            Some(file)
        } else {
            None
        };
        Ok(Self {
            low_end,
            command: 0,
            bar,
            feature_select: 0,
            driver_select: 0,
            negotiated: [0; 2],
            status: 0,
            selected: 0,
            queues: [Queue::default(); 4],
            irq: false,
            proxy: [0; 16],
            stream: Stream::default(),
            capture,
            written: 0,
        })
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
        self.queues = [Queue::default(); 4];
        self.stream = Stream::default();
        self.selected = 0;
        self.irq = false;
    }

    pub(super) fn interrupt(&self) -> bool {
        self.command & 0x400 == 0 && self.irq
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.stream.next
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
                    if self.command & 4 == 0 {
                        self.stream.next = None;
                    } else if self.stream.state == State::Playing && self.stream.next.is_none() {
                        self.stream.next = Some(Instant::now() + period_time(self.stream.period));
                    }
                }
                (0x10, 4) => self.bar = value(data)? & !0xfff,
                _ => (),
            }
            return Ok(());
        }
        let mut cfg = [0; 256];
        store(&mut cfg, 0, &0x1059_1af4u32.to_le_bytes())?;
        store(&mut cfg, 4, &self.command.to_le_bytes())?;
        store(
            &mut cfg,
            6,
            &(0x10 | (u16::from(self.irq) << 3)).to_le_bytes(),
        )?;
        store(&mut cfg, 8, &[1, 0, 1, 4])?;
        store(&mut cfg, 0x10, &self.bar.to_le_bytes())?;
        store(&mut cfg, 0x2c, &0x0019_1af4u32.to_le_bytes())?;
        store(&mut cfg, 0x34, &[0x40])?;
        store(&mut cfg, 0x3c, &[11, 1])?;
        for (at, next, size, kind, start, len) in [
            (0x40, 0x50, 16, 1, 0u32, 56u32),
            (0x50, 0x64, 20, 2, 0x80, 16),
            (0x64, 0x74, 16, 3, 0x100, 1),
            (0x74, 0x84, 16, 4, 0x200, 12),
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
        if !write {
            let mut cfg = [0; 0x210];
            store(
                &mut cfg,
                4,
                &u32::from(self.feature_select == 1).to_le_bytes(),
            )?;
            store(&mut cfg, 0, &self.feature_select.to_le_bytes())?;
            store(&mut cfg, 8, &self.driver_select.to_le_bytes())?;
            if let Some(features) = self.negotiated.get(self.driver_select as usize) {
                store(&mut cfg, 12, &features.to_le_bytes())?;
            }
            store(&mut cfg, 16, &u16::MAX.to_le_bytes())?;
            store(&mut cfg, 18, &4u16.to_le_bytes())?;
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
            store(&mut cfg, 0x204, &1u32.to_le_bytes())?;
            if let Some(slice) = cfg.get(offset..).and_then(|b| b.get(..data.len())) {
                data.copy_from_slice(slice);
            }
            if offset == 0x100 {
                self.irq = false;
            }
            return Ok(());
        }
        if (0x80..0x90).contains(&offset) && self.command & 4 != 0 && self.status & 0xcc == 12 {
            return self.notify(value(data)?, mem);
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
                if status & 8 != 0 && self.negotiated != [0, 1] {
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

    fn notify(&mut self, queue: u32, mem: &File) -> io::Result<()> {
        let [control, _, tx, _] = &mut self.queues;
        if queue == 0 && control.enabled {
            let stream = &mut self.stream;
            let mut flushed = false;
            self.irq |= control.cursor.drain(mem, control.ring, QUEUE, |chain| {
                let (bytes, released) = control_request(mem, chain, stream)?;
                if released && tx.enabled {
                    flushed |= tx
                        .cursor
                        .drain(mem, tx.ring, QUEUE, |chain| tx_status(mem, chain, OK))?;
                }
                Ok(bytes)
            })?;
            self.irq |= flushed;
        }
        if (queue == 2 || queue == 0)
            && tx.enabled
            && self.stream.state == State::Playing
            && self.stream.next.is_none()
        {
            self.stream.next = Some(Instant::now() + period_time(self.stream.period));
        }
        Ok(())
    }

    pub(super) fn complete_period(&mut self, mem: &File) -> io::Result<()> {
        let Some(previous) = self.stream.next.take() else {
            return Ok(());
        };
        let [_, _, tx, _] = &mut self.queues;
        if self.stream.state != State::Playing || !tx.enabled || self.command & 4 == 0 {
            return Ok(());
        }
        let mut handled = false;
        self.irq |= tx.cursor.drain(mem, tx.ring, 1, |chain| {
            handled = true;
            let (input, output) = directions(chain)?;
            let mut input = Segments::new(input);
            let mut id = [0; 4];
            let total = input.remaining().saturating_sub(4);
            let id = if input.remaining() >= 4 {
                input.read(mem, &mut id)?;
                Some(id)
            } else {
                None
            };
            let valid = total != 0
                && total <= u64::from(self.stream.period)
                && total.is_multiple_of(4)
                && id == Some([0; 4]);
            if valid {
                if let Some(capture) = &mut self.capture {
                    let size = self.written + total;
                    if size > MAX_CAPTURE - 44 {
                        return Err(invalid("PCM capture limit"));
                    }
                    let mut buf = [0; 8192];
                    let mut left = total;
                    while left != 0 {
                        let count = left.min(buf.len() as u64);
                        let chunk = buf
                            .get_mut(..count as usize)
                            .ok_or_else(|| invalid("PCM chunk length"))?;
                        input.read(mem, chunk)?;
                        capture.write_all(chunk)?;
                        left -= count;
                    }
                    let n = size as u32;
                    capture.write_all_at(&(36 + n).to_le_bytes(), 4)?;
                    capture.write_all_at(&n.to_le_bytes(), 40)?;
                    self.written = size;
                }
            }
            write_status(mem, output, if valid { OK } else { IO_ERR })
        })?;
        if handled {
            let step = period_time(self.stream.period);
            let now = Instant::now();
            self.stream.next = Some(if now.saturating_duration_since(previous) > step * 4 {
                now + step
            } else {
                previous + step
            });
        }
        Ok(())
    }
}

fn period_time(bytes: u32) -> Duration {
    Duration::from_nanos(u64::from(bytes) * 1_000_000_000 / BYTES_PER_SECOND)
}

fn directions(chain: &[Descriptor]) -> io::Result<(&[Descriptor], &[Descriptor])> {
    let split = chain
        .iter()
        .position(|d| d.flags & 2 != 0)
        .unwrap_or(chain.len());
    let (input, output) = chain.split_at(split);
    if output.iter().any(|d| d.flags & 2 == 0) {
        return Err(invalid("interleaved sound descriptor directions"));
    }
    Ok((input, output))
}

struct Segments<'a> {
    descriptors: &'a [Descriptor],
    offset: u32,
}

impl<'a> Segments<'a> {
    fn new(descriptors: &'a [Descriptor]) -> Self {
        Self {
            descriptors,
            offset: 0,
        }
    }

    fn remaining(&self) -> u64 {
        self.descriptors
            .iter()
            .map(|d| u64::from(d.len))
            .sum::<u64>()
            - u64::from(self.offset)
    }

    fn next(&mut self, max: usize) -> io::Result<(u64, usize)> {
        while let Some((first, rest)) = self.descriptors.split_first() {
            let count = ((first.len - self.offset) as usize).min(max);
            let addr = first.addr + u64::from(self.offset);
            self.offset += count as u32;
            if self.offset == first.len {
                self.descriptors = rest;
                self.offset = 0;
            }
            if count != 0 {
                return Ok((addr, count));
            }
        }
        Err(invalid("short sound descriptor chain"))
    }

    fn read(&mut self, mem: &File, mut data: &mut [u8]) -> io::Result<()> {
        while !data.is_empty() {
            let (addr, count) = self.next(data.len())?;
            let (part, rest) = data.split_at_mut(count);
            mem.read_exact_at(part, addr)?;
            data = rest;
        }
        Ok(())
    }

    fn write(&mut self, mem: &File, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let (addr, count) = self.next(data.len())?;
            let (part, rest) = data.split_at(count);
            mem.write_all_at(part, addr)?;
            data = rest;
        }
        Ok(())
    }
}

fn write_status(mem: &File, output: &[Descriptor], code: u32) -> io::Result<u32> {
    let mut status = [0; 8];
    store(&mut status, 0, &code.to_le_bytes())?;
    Segments::new(output).write(mem, &status)?;
    Ok(8)
}

fn tx_status(mem: &File, chain: &[Descriptor], code: u32) -> io::Result<u32> {
    write_status(mem, directions(chain)?.1, code)
}

fn control_request(mem: &File, chain: &[Descriptor], s: &mut Stream) -> io::Result<(u32, bool)> {
    let (input, output) = directions(chain)?;
    let mut input = Segments::new(input);
    let size = input.remaining();
    let mut req = [0; 24];
    let count = size.min(req.len() as u64) as usize;
    input.read(
        mem,
        req.get_mut(..count)
            .ok_or_else(|| invalid("sound request length"))?,
    )?;
    let mut response = [0; 36];
    let mut len = 4;
    let cmd = value(req.get(..4).ok_or_else(|| invalid("sound request"))?)?;
    let stream_zero = req.get(4..8) == Some(&[0; 4]);
    let code = match cmd {
        0x100
            if size == 16 && stream_zero && req.get(8..16) == Some(&[1, 0, 0, 0, 32, 0, 0, 0]) =>
        {
            store(&mut response, 12, &(1u64 << 5).to_le_bytes())?;
            store(&mut response, 20, &(1u64 << 7).to_le_bytes())?;
            store(&mut response, 28, &[0, 2, 2])?;
            len = 36;
            OK
        }
        0x101
            if size == 24
                && stream_zero
                && matches!(s.state, State::Idle | State::Configured | State::Prepared) =>
        {
            let buffer = value(req.get(8..12).ok_or_else(|| invalid("sound buffer size"))?)?;
            let period = value(
                req.get(12..16)
                    .ok_or_else(|| invalid("sound period size"))?,
            )?;
            if !(4..=1 << 20).contains(&period)
                || !period.is_multiple_of(4)
                || buffer < period
                || !buffer.is_multiple_of(period)
                || req.get(16..23) != Some(&[0, 0, 0, 0, 2, 5, 7])
            {
                BAD
            } else {
                s.period = period;
                s.state = State::Configured;
                OK
            }
        }
        0x102
            if size == 8
                && stream_zero
                && matches!(s.state, State::Configured | State::Prepared) =>
        {
            s.state = State::Prepared;
            OK
        }
        0x103
            if size == 8 && stream_zero && matches!(s.state, State::Prepared | State::Stopped) =>
        {
            // Linux may prepare the same parameters again after a stop.
            s.state = State::Configured;
            s.next = None;
            OK
        }
        0x104
            if size == 8 && stream_zero && matches!(s.state, State::Prepared | State::Stopped) =>
        {
            s.state = State::Playing;
            OK
        }
        0x105 if size == 8 && stream_zero && s.state == State::Playing => {
            s.state = State::Stopped;
            s.next = None;
            OK
        }
        0x100..=0x105 => BAD,
        _ => UNSUPPORTED,
    };
    store(&mut response, 0, &code.to_le_bytes())?;
    Segments::new(output).write(
        mem,
        response
            .get(..len)
            .ok_or_else(|| invalid("sound response length"))?,
    )?;
    Ok((len as u32, cmd == 0x103 && code == OK))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::read_at;

    fn ram(dir: &td_fs::TempDir) -> io::Result<File> {
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join("ram"))?;
        file.set_len(4096)?;
        Ok(file)
    }

    #[test]
    fn short_transfer_publishes_wave_length_and_respects_interrupt_mask() -> io::Result<()> {
        let dir = td_fs::TempDir::new("sound-pcm")?;
        let mem = ram(&dir)?;
        let path = dir.path().join("capture.wav");
        let mut dev = Device::new(Some(&path), 0, 0xe000_0000)?;
        dev.command = 6;
        dev.stream.state = State::Playing;
        dev.stream.period = 4096;
        let tx = &mut dev.queues[2];
        tx.enabled = true;
        tx.ring = Ring {
            table: 0,
            avail: 128,
            used: 256,
            size: 8,
        };
        // First request names a nonexistent stream. The second has a header
        // and a single frame in one descriptor and splits the status in two.
        for (i, (addr, len, flags, next)) in [
            (512u64, 8u32, 1u16, 1u16),
            (640, 8, 2, 0),
            (520, 8, 1, 3),
            (656, 3, 3, 4),
            (664, 5, 2, 0),
        ]
        .into_iter()
        .enumerate()
        {
            let base = i as u64 * 16;
            mem.write_all_at(&addr.to_le_bytes(), base)?;
            mem.write_all_at(&len.to_le_bytes(), base + 8)?;
            mem.write_all_at(&flags.to_le_bytes(), base + 12)?;
            mem.write_all_at(&next.to_le_bytes(), base + 14)?;
        }
        mem.write_all_at(&[1, 0, 2, 0, 0, 0, 2, 0], 128)?;
        mem.write_all_at(&[1; 4], 512)?;
        mem.write_all_at(&[1, 2, 3, 4], 524)?;
        dev.stream.next = Some(Instant::now());
        dev.complete_period(&mem)?;
        assert_eq!(read_at::<4>(&mem, 640)?, IO_ERR.to_le_bytes());
        assert!(dev.deadline().is_some());
        assert!(!dev.interrupt());
        mem.write_all_at(&[0, 0], 128)?;
        dev.complete_period(&mem)?;
        assert_eq!(read_at::<3>(&mem, 656)?, [0, 0x80, 0]);
        assert!(dev.interrupt());
        dev.config(5, &mut [4], false, &mem)?;
        dev.config(4, &mut [6], false, &mem)?;
        assert_eq!(dev.command, 0x406);
        assert!(!dev.interrupt());
        let mut status = [0; 2];
        dev.config(6, &mut status, true, &mem)?;
        assert_eq!(status, [0x18, 0]);
        dev.config(0x8c, &mut 0x100u32.to_le_bytes(), false, &mem)?;
        dev.config(0x90, &mut 1u32.to_le_bytes(), false, &mem)?;
        let mut isr = [0];
        dev.config(0x94, &mut isr, true, &mem)?;
        assert_eq!(isr, [1]);
        dev.config(6, &mut status, true, &mem)?;
        assert_eq!(status, [0x10, 0]);
        let capture = File::open(path)?;
        assert_eq!(read_at::<4>(&capture, 4)?, 40u32.to_le_bytes());
        assert_eq!(read_at::<4>(&capture, 40)?, 4u32.to_le_bytes());
        assert_eq!(read_at::<4>(&capture, 44)?, [1, 2, 3, 4]);
        Ok(())
    }

    #[test]
    fn info_accepts_split_request_and_single_response() -> io::Result<()> {
        let dir = td_fs::TempDir::new("sound-info")?;
        let mem = ram(&dir)?;
        mem.write_all_at(&[0, 1], 0)?;
        mem.write_all_at(&[0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 32, 0, 0, 0], 128)?;
        let chain = [
            Descriptor {
                addr: 0,
                len: 2,
                flags: 1,
            },
            Descriptor {
                addr: 128,
                len: 14,
                flags: 1,
            },
            Descriptor {
                addr: 256,
                len: 36,
                flags: 2,
            },
        ];
        assert_eq!(
            control_request(&mem, &chain, &mut Stream::default())?,
            (36, false)
        );
        assert_eq!(read_at::<4>(&mem, 256)?, OK.to_le_bytes());
        assert_eq!(read_at::<3>(&mem, 284)?, [0, 2, 2]);
        Ok(())
    }

    #[test]
    fn release_retains_negotiation_and_refuses_start_until_prepared_again() -> io::Result<()> {
        let root = td_fs::TempDir::new("sound-control")?;
        let mem = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(root.path().join("ram"))?;
        mem.set_len(256)?;
        let chain = [
            Descriptor {
                addr: 0,
                len: 8,
                flags: 1,
            },
            Descriptor {
                addr: 64,
                len: 4,
                flags: 2,
            },
        ];
        let mut state = Stream {
            period: 4096,
            state: State::Configured,
            ..Stream::default()
        };
        for (code, expected, flush) in [
            (0x105u32, BAD, false),
            (0x103, BAD, false),
            (0x102, OK, false),
            (0x104, OK, false),
            (0x104, BAD, false),
            (0x105, OK, false),
            (0x102, BAD, false),
            (0x103, OK, true),
            (0x104, BAD, false),
            (0x102, OK, false),
            (0x104, OK, false),
        ] {
            mem.write_all_at(&code.to_le_bytes(), 0)?;
            assert_eq!(control_request(&mem, &chain, &mut state)?, (4, flush));
            assert_eq!(u32::from_le_bytes(read_at(&mem, 64)?), expected);
        }
        Ok(())
    }
}
