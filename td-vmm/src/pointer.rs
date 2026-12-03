//! A two-axis virtio-input tablet. Host records contain a complete pointer state.
use crate::{
    invalid,
    modern::{Backend, Function, Queue},
    virtio::{Descriptor, QUEUE},
};
use std::{fs::File, io, os::unix::fs::FileExt};

pub(super) type Device = Function<Tablet, 2>;

#[derive(Default)]
pub(super) struct Tablet {
    select: u8,
    subselect: u8,
    generation: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Report {
    x: u16,
    y: u16,
    buttons: u8,
    wheel: i32,
}

impl Report {
    pub fn parse(record: &[u8]) -> Option<Self> {
        let &[xl, xh, yl, yh, buttons @ 0..=3, wheel @ (0 | 1 | 255)] = record else {
            return None;
        };
        let x = u16::from_le_bytes([xl, xh]);
        let y = u16::from_le_bytes([yl, yh]);
        (x <= 32767 && y <= 32767).then_some(Self {
            x,
            y,
            buttons,
            wheel: i32::from(wheel as i8),
        })
    }
}

impl Backend<2> for Tablet {
    const ID: u16 = 18;
    const CLASS: [u8; 4] = [1, 0, 0x80, 9];
    const CONFIG_LEN: usize = 136;

    fn reset(&mut self) {
        self.select = 0;
        self.subselect = 0;
        self.generation = self.generation.wrapping_add(1);
    }

    fn bus_master(&mut self, enabled: bool) {
        if !enabled {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    fn config(&mut self, offset: usize, data: &mut [u8], write: bool) {
        if write {
            for (at, &byte) in (offset..).zip(data.iter()) {
                match at {
                    0 => self.select = byte,
                    1 => self.subselect = byte,
                    _ => (),
                }
            }
            return;
        }
        let mut payload = [0; 128];
        let size = match (self.select, self.subselect) {
            (1, 0) => {
                let name = b"td absolute pointer";
                if let Some(out) = payload.get_mut(..name.len()) {
                    out.copy_from_slice(name);
                }
                name.len()
            }
            (0x11, 1) => {
                // EV_KEY, BTN_LEFT and BTN_RIGHT.
                if let Some(b) = payload.get_mut(0x110 / 8) {
                    *b = 3;
                }
                0x110 / 8 + 1
            }
            (0x11, 2) => {
                // EV_REL, REL_WHEEL.
                if let Some(b) = payload.get_mut(1) {
                    *b = 1;
                }
                2
            }
            (0x11, 3) => {
                // EV_ABS, ABS_X and ABS_Y.
                if let Some(b) = payload.first_mut() {
                    *b = 3;
                }
                1
            }
            (0x12, 0 | 1) => {
                if let Some(max) = payload.get_mut(4..8) {
                    max.copy_from_slice(&32767u32.to_le_bytes());
                }
                20
            }
            _ => 0,
        };
        for (at, byte) in (offset..).zip(data.iter_mut()) {
            *byte = match at {
                0 => self.select,
                1 => self.subselect,
                2 => size as u8,
                8.. => payload.get(at - 8).copied().unwrap_or(0),
                _ => 0,
            }
        }
    }

    fn notify(&mut self, queue: u32, queues: &mut [Queue; 2], mem: &File) -> io::Result<bool> {
        let [_, status] = queues;
        if queue == 1 && status.enabled {
            return status.cursor.drain(mem, status.ring, QUEUE, |_| Ok(0));
        }
        Ok(false)
    }
}

impl Device {
    pub fn generation(&self) -> u64 {
        self.backend.generation
    }

    pub fn report(&mut self, mem: &File, report: Report) -> io::Result<bool> {
        let [events, _] = &mut self.queues;
        if self.command & 4 == 0 || self.status & 0xcc != 12 || !events.enabled {
            return Ok(true);
        }
        let mut frame = [
            (3u16, 0u16, u32::from(report.x)),
            (3, 1, u32::from(report.y)),
            (1, 0x110, u32::from(report.buttons & 1)),
            (1, 0x111, u32::from(report.buttons >> 1)),
            (2, 8, report.wheel as u32),
            (0, 0, 0),
        ]
        .into_iter();
        let count = frame.len() as u16;
        if events.ring.size < count {
            // Virtio input drops a whole report if the event queue cannot fit it.
            return Ok(true);
        }
        let interrupt = events
            .cursor
            .drain_batch(mem, events.ring, count, count, |chain| {
                let (kind, code, value) = frame
                    .next()
                    .ok_or_else(|| invalid("tablet report length"))?;
                let [a, b] = kind.to_le_bytes();
                let [c, d] = code.to_le_bytes();
                let [e, f, g, h] = value.to_le_bytes();
                let mut bytes: &[u8] = &[a, b, c, d, e, f, g, h];
                for &Descriptor { addr, len, flags } in chain {
                    if flags & 2 == 0 {
                        return Err(invalid("tablet event needs writable buffers"));
                    }
                    let (piece, rest) = bytes.split_at(bytes.len().min(len as usize));
                    mem.write_all_at(piece, addr)?;
                    bytes = rest;
                    if bytes.is_empty() {
                        return Ok(8);
                    }
                }
                Err(invalid("short tablet event buffer"))
            })?;
        if let Some(irq) = interrupt {
            self.irq |= irq;
        }
        Ok(interrupt.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::Ring;

    #[test]
    fn only_bounded_whole_records_are_admitted() {
        for bad in [
            &[0; 5][..],
            &[0; 7],
            &[0, 128, 0, 0, 0, 0],
            &[0, 0, 0, 128, 0, 0],
            &[0, 0, 0, 0, 4, 0],
            &[0, 0, 0, 0, 0, 2],
        ] {
            assert!(Report::parse(bad).is_none());
        }
        assert!(Report::parse(&[255, 127, 255, 127, 3, 255]).is_some());
    }

    #[test]
    fn a_whole_report_waits_for_writable_event_buffers() -> io::Result<()> {
        let temp = td_fs::TempDir::new("td-vmm-tablet")?;
        let mem = File::create_new(temp.path().join("ram"))?;
        mem.set_len(8192)?;
        let record = Report {
            x: 1234,
            y: 30000,
            buttons: 2,
            wheel: -1,
        };
        let mut card = Device::with_backend(Tablet::default(), 256 << 20, 0xe0002000);
        let ring = Ring {
            table: 0,
            avail: 512,
            used: 1024,
            size: 8,
        };
        card.queues[0].ring = ring;
        card.queues[0].enabled = true;
        card.status = 15;
        card.command = 6;
        for i in 0..6u16 {
            let at = u64::from(i) * 16;
            mem.write_all_at(&(2048 + at).to_le_bytes(), at)?;
            mem.write_all_at(&8u32.to_le_bytes(), at + 8)?;
            mem.write_all_at(&2u16.to_le_bytes(), at + 12)?;
            mem.write_all_at(&i.to_le_bytes(), 516 + u64::from(i) * 2)?;
        }
        mem.write_all_at(&5u16.to_le_bytes(), 514)?;
        assert!(!card.report(&mem, record)?);
        assert_eq!(crate::virtio::read_at::<2>(&mem, 1026)?, [0, 0]);
        mem.write_all_at(&6u16.to_le_bytes(), 514)?;
        assert!(card.report(&mem, record)?);
        assert_eq!(crate::virtio::read_at::<2>(&mem, 1026)?, [6, 0]);
        assert_eq!(
            crate::virtio::read_at::<8>(&mem, 2048)?,
            [3, 0, 0, 0, 210, 4, 0, 0]
        );
        assert_eq!(
            crate::virtio::read_at::<8>(&mem, 2112)?,
            [2, 0, 8, 0, 255, 255, 255, 255]
        );
        assert_eq!(crate::virtio::read_at::<8>(&mem, 2128)?, [0; 8]);
        assert!(card.interrupt());
        Ok(())
    }
}
