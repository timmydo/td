//! A USB 2.0 high-speed mass storage device: bulk-only transport and a
//! SCSI disk with 512-byte blocks over one raw image.
use crate::{block::Block, invalid, virtio::store};
use std::{io, os::unix::fs::FileExt};

const BLOCK: u64 = 512;
const CBW: usize = 31;
const CSW: usize = 13;
const REPLY: usize = 64;
// The bulk endpoints: 1 IN and 2 OUT.
pub(super) const IN: u8 = 0x81;
pub(super) const OUT: u8 = 0x02;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// Waiting for a command block wrapper.
    Command,
    DataIn,
    /// The data-in phase ended within the current transfer.
    DataInDone,
    DataOut,
    Status,
    /// The status wrapper went out within the current transfer.
    StatusSent,
    /// An invalid command block waits for reset recovery.
    Stalled,
}

/// What the bulk IN endpoint can deliver now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Ready {
    Pending,
    Data,
    Stall,
}

pub(super) struct Storage {
    disk: Block,
    configured: u8,
    phase: Phase,
    cbw: [u8; CBW],
    received: usize,
    tag: u32,
    expected: u32,
    moved: u32,
    status: u8,
    reply: [u8; REPLY],
    reply_len: usize,
    /// The image range of a READ or WRITE, and whether it may move.
    media: Option<(u64, bool)>,
    sense: (u8, u8),
}

impl Storage {
    pub(super) fn new(disk: Block) -> Self {
        Self {
            disk,
            configured: 0,
            phase: Phase::Command,
            cbw: [0; CBW],
            received: 0,
            tag: 0,
            expected: 0,
            moved: 0,
            status: 0,
            reply: [0; REPLY],
            reply_len: 0,
            media: None,
            sense: (0, 0),
        }
    }

    /// A bus reset deconfigures the device and restarts its transport.
    pub(super) fn reset(&mut self) {
        self.configured = 0;
        self.recover();
    }

    fn recover(&mut self) {
        self.phase = Phase::Command;
        self.received = 0;
        self.media = None;
    }

    fn serial(&self) -> &[u8] {
        let serial = self.disk.serial();
        let end = serial.iter().position(|b| *b == 0).unwrap_or(serial.len());
        serial.get(..end).unwrap_or_default()
    }

    /// Answer a control request, writing IN data to `reply`; None stalls.
    pub(super) fn control(&mut self, setup: &[u8; 8], reply: &mut [u8]) -> Option<usize> {
        let [kind, request, value, descriptor, _, _, length, length_high] = *setup;
        let length = usize::from(u16::from_le_bytes([length, length_high]));
        let mut buf = [0; 256];
        let n = match (kind, request) {
            (0x80, 6) => self.descriptor(descriptor, value, &mut buf)?,
            (0x00, 9) if value <= 1 => {
                self.configured = value;
                self.recover();
                0
            }
            (0x80, 8) => {
                *buf.first_mut()? = self.configured;
                1
            }
            (0x80..=0x82, 0) => 2,
            (0x00 | 0x02, 1 | 3) | (0x01, 11) => 0,
            (0x81, 10) => 1,
            // GET MAX LUN reports one unit.
            (0xa1, 0xfe) => 1,
            // Bulk-only mass storage reset.
            (0x21, 0xff) => {
                self.recover();
                0
            }
            _ => return None,
        };
        let count = n.min(length).min(reply.len());
        reply.get_mut(..count)?.copy_from_slice(buf.get(..count)?);
        Some(count)
    }

    fn descriptor(&self, kind: u8, index: u8, buf: &mut [u8; 256]) -> Option<usize> {
        let bytes: &[u8] = match (kind, index) {
            // USB 2.0, 64-byte EP0, QEMU's storage identity, three strings.
            (1, _) => &[
                18, 1, 0x00, 0x02, 0, 0, 0, 64, 0xf4, 0x46, 0x01, 0x00, 0x00, 0x01, 1, 2, 3, 1,
            ],
            // One bulk-only SCSI interface with 512-byte bulk endpoints.
            (2, 0) => &[
                9, 2, 32, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 2, 8, 6, 0x50, 0, 7, 5, IN, 2, 0, 2, 0,
                7, 5, OUT, 2, 0, 2, 0,
            ],
            (3, 0) => &[4, 3, 0x09, 0x04],
            // A high-speed device describes its full-speed operation.
            (6, 0) => &[10, 6, 0x00, 0x02, 0, 0, 0, 64, 1, 0],
            (3, 1..=3) => {
                let text: &[u8] = match index {
                    1 => b"td-vmm",
                    2 => b"USB storage",
                    _ => self.serial(),
                };
                let len = 2 + text.len() * 2;
                let head = buf.get_mut(..2)?;
                head.copy_from_slice(&[u8::try_from(len).ok()?, 3]);
                for (n, byte) in text.iter().enumerate() {
                    *buf.get_mut(2 + n * 2)? = *byte;
                }
                return Some(len);
            }
            _ => return None,
        };
        buf.get_mut(..bytes.len())?.copy_from_slice(bytes);
        Some(bytes.len())
    }

    /// Whether a bulk IN transfer can proceed.
    pub(super) fn ready(&self) -> Ready {
        match self.phase {
            Phase::Command | Phase::DataOut => Ready::Pending,
            Phase::Stalled => Ready::Stall,
            _ => Ready::Data,
        }
    }

    /// Bulk IN: fill `out` from the current phase; fewer bytes end it.
    pub(super) fn send(&mut self, out: &mut [u8]) -> io::Result<usize> {
        match self.phase {
            Phase::DataIn => {
                let left = (self.expected - self.moved) as usize;
                let n = out.len().min(left);
                let part = out.get_mut(..n).ok_or_else(|| invalid("bulk IN"))?;
                let produced = match self.media {
                    Some((offset, true)) => {
                        let at = offset + u64::from(self.moved);
                        if self.disk.image().read_exact_at(part, at).is_err() {
                            self.fail(0x03, 0x11);
                            self.phase = Phase::DataInDone;
                            return Ok(0);
                        }
                        n
                    }
                    Some((_, false)) => 0,
                    None => {
                        let from = (self.moved as usize).min(self.reply_len);
                        let produced = (self.reply_len - from).min(n);
                        let source = self
                            .reply
                            .get(from..from + produced)
                            .ok_or_else(|| invalid("reply"))?;
                        part.get_mut(..produced)
                            .ok_or_else(|| invalid("reply"))?
                            .copy_from_slice(source);
                        produced
                    }
                };
                self.moved += produced as u32;
                if produced < n || self.moved == self.expected {
                    self.phase = Phase::DataInDone;
                }
                Ok(produced)
            }
            Phase::Status if out.len() >= CSW => {
                let mut csw = [0; CSW];
                store(&mut csw, 0, b"USBS")?;
                store(&mut csw, 4, &self.tag.to_le_bytes())?;
                store(&mut csw, 8, &(self.expected - self.moved).to_le_bytes())?;
                store(&mut csw, 12, &[self.status])?;
                out.get_mut(..CSW)
                    .ok_or_else(|| invalid("CSW"))?
                    .copy_from_slice(&csw);
                self.phase = Phase::StatusSent;
                Ok(CSW)
            }
            _ => Ok(0),
        }
    }

    /// The host's bulk IN transfer ended.
    pub(super) fn sent(&mut self) {
        match self.phase {
            Phase::DataInDone => self.phase = Phase::Status,
            Phase::StatusSent => self.phase = Phase::Command,
            _ => (),
        }
    }

    /// Bulk OUT data; false stalls the endpoint.
    pub(super) fn receive(&mut self, data: &[u8]) -> io::Result<bool> {
        match self.phase {
            Phase::Command => {
                let end = self.received + data.len();
                if let Some(dest) = self.cbw.get_mut(self.received..end) {
                    dest.copy_from_slice(data);
                }
                self.received = end;
                Ok(true)
            }
            Phase::DataOut => {
                let left = (self.expected - self.moved) as usize;
                let n = data.len().min(left);
                if let Some((offset, true)) = self.media {
                    let part = data.get(..n).ok_or_else(|| invalid("bulk OUT"))?;
                    let at = offset + u64::from(self.moved);
                    if self.disk.image().write_all_at(part, at).is_err() {
                        self.fail(0x03, 0x0c);
                        self.media = Some((offset, false));
                    }
                }
                self.moved += n as u32;
                if self.moved == self.expected {
                    self.phase = Phase::Status;
                }
                Ok(n == data.len())
            }
            _ => Ok(false),
        }
    }

    /// The host's bulk OUT transfer ended: a complete wrapper runs.
    pub(super) fn received(&mut self) -> io::Result<()> {
        if self.phase != Phase::Command || self.received == 0 {
            return Ok(());
        }
        // A meaningful wrapper names LUN 0 and a 1 to 16 byte command block.
        let valid = self.received == CBW
            && self.cbw.get(..4) == Some(b"USBC".as_slice())
            && self.cbw.get(13) == Some(&0)
            && self.cbw.get(14).is_some_and(|len| (1..=16).contains(len));
        self.received = 0;
        if !valid {
            self.phase = Phase::Stalled;
            return Ok(());
        }
        let word = |at: usize| -> u32 {
            let mut bytes = [0; 4];
            if let Some(part) = self.cbw.get(at..at + 4) {
                bytes.copy_from_slice(part);
            }
            u32::from_le_bytes(bytes)
        };
        self.tag = word(4);
        self.expected = word(8);
        self.moved = 0;
        self.status = 0;
        self.media = None;
        self.reply_len = 0;
        let mut cdb = [0; 16];
        cdb.copy_from_slice(self.cbw.get(15..31).ok_or_else(|| invalid("CDB"))?);
        let data_in = self.cbw.get(12).is_some_and(|flags| flags & 0x80 != 0);
        let write = self.command(&cdb)?;
        // A host direction that disagrees with the command is a phase
        // error, and no data moves.
        let reads = self.reply_len > 0 || self.media.is_some() && !write;
        let agrees = if write { !data_in } else { !reads || data_in };
        if self.expected != 0 && !agrees {
            self.status = 2;
            self.media = Some((0, false));
            self.reply_len = 0;
        }
        self.phase = match (self.expected, data_in) {
            (0, _) => Phase::Status,
            (_, true) => Phase::DataIn,
            (_, false) => Phase::DataOut,
        };
        Ok(())
    }

    fn fail(&mut self, key: u8, asc: u8) {
        self.status = 1;
        self.sense = (key, asc);
    }

    fn reply(&mut self, bytes: &[u8], allocation: usize) -> io::Result<()> {
        let n = bytes.len().min(allocation).min(REPLY);
        self.reply
            .get_mut(..n)
            .ok_or_else(|| invalid("reply"))?
            .copy_from_slice(bytes.get(..n).ok_or_else(|| invalid("reply"))?);
        self.reply_len = n;
        Ok(())
    }

    /// Run one SCSI command; true when it writes the medium.
    fn command(&mut self, cdb: &[u8; 16]) -> io::Result<bool> {
        let be = |range: std::ops::Range<usize>| -> u64 {
            cdb.get(range)
                .unwrap_or_default()
                .iter()
                .fold(0, |n, b| n << 8 | u64::from(*b))
        };
        let blocks = self.disk.bytes() / BLOCK;
        let protected = !self.disk.writable();
        let [op, flags, page, ..] = *cdb;
        let (lba, count, write) = match op {
            0x00 | 0x1b | 0x1e => return Ok(false),
            0x03 => {
                let (key, asc) = std::mem::take(&mut self.sense);
                let sense = [0x70, 0, key, 0, 0, 0, 0, 10, 0, 0, 0, 0, asc, 0, 0, 0, 0, 0];
                self.reply(&sense, be(4..5) as usize)?;
                return Ok(false);
            }
            0x12 if flags & 1 == 0 => {
                let mut inquiry = [0; 36];
                store(&mut inquiry, 0, &[0, 0x80, 5, 2, 31])?;
                store(&mut inquiry, 8, b"td-vmm  USB storage     1.0 ")?;
                self.reply(&inquiry, be(3..5) as usize)?;
                return Ok(false);
            }
            0x12 if page == 0 => {
                self.reply(&[0, 0, 0, 2, 0x00, 0x80], be(3..5) as usize)?;
                return Ok(false);
            }
            0x12 if page == 0x80 => {
                let serial = self.serial();
                let mut vpd = [0; 24];
                store(&mut vpd, 0, &[0, 0x80, 0, serial.len() as u8])?;
                store(&mut vpd, 4, serial)?;
                self.reply(
                    vpd.get(..4 + serial.len()).unwrap_or_default(),
                    be(3..5) as usize,
                )?;
                return Ok(false);
            }
            0x12 => {
                self.fail(0x05, 0x24);
                return Ok(false);
            }
            0x1a => {
                self.reply(&[3, 0, u8::from(protected) << 7, 0], be(4..5) as usize)?;
                return Ok(false);
            }
            0x5a => {
                let header = [0, 6, 0, u8::from(protected) << 7, 0, 0, 0, 0];
                self.reply(&header, be(7..9) as usize)?;
                return Ok(false);
            }
            0x25 => {
                let mut capacity = [0; 8];
                store(
                    &mut capacity,
                    0,
                    &((blocks - 1).min(0xffff_ffff) as u32).to_be_bytes(),
                )?;
                store(&mut capacity, 4, &(BLOCK as u32).to_be_bytes())?;
                self.reply(&capacity, 8)?;
                return Ok(false);
            }
            0x9e if flags & 0x1f == 0x10 => {
                let mut capacity = [0; 32];
                store(&mut capacity, 0, &(blocks - 1).to_be_bytes())?;
                store(&mut capacity, 8, &(BLOCK as u32).to_be_bytes())?;
                self.reply(&capacity, be(10..14) as usize)?;
                return Ok(false);
            }
            0x35 | 0x91 => {
                if !protected && self.disk.image().sync_data().is_err() {
                    self.fail(0x03, 0x0c);
                }
                return Ok(false);
            }
            0x08 | 0x0a => {
                let count = match be(4..5) {
                    0 => 256,
                    n => n,
                };
                (be(1..4) & 0x1f_ffff, count, op == 0x0a)
            }
            0x28 | 0x2a => (be(2..6), be(7..9), op == 0x2a),
            0x88 | 0x8a => (be(2..10), be(10..14), op == 0x8a),
            _ => {
                self.fail(0x05, 0x20);
                return Ok(false);
            }
        };
        if lba.checked_add(count).is_none_or(|end| end > blocks) {
            self.fail(0x05, 0x21);
        } else if write && protected {
            self.fail(0x07, 0x27);
        } else if count * BLOCK != u64::from(self.expected) {
            // The host and command disagree on the transfer length.
            self.status = 2;
        } else {
            self.media = Some((lba * BLOCK, true));
            return Ok(write);
        }
        self.media = Some((0, false));
        Ok(write)
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::fs;

    fn cbw(tag: u32, length: u32, data_in: bool, cdb: &[u8]) -> [u8; CBW] {
        let mut wrapper = [0; CBW];
        wrapper[..4].copy_from_slice(b"USBC");
        wrapper[4..8].copy_from_slice(&tag.to_le_bytes());
        wrapper[8..12].copy_from_slice(&length.to_le_bytes());
        wrapper[12] = if data_in { 0x80 } else { 0 };
        wrapper[14] = cdb.len() as u8;
        wrapper[15..15 + cdb.len()].copy_from_slice(cdb);
        wrapper
    }

    fn command(device: &mut Storage, wrapper: &[u8]) -> io::Result<()> {
        assert!(device.receive(wrapper)?);
        device.received()
    }

    /// Read a data-in phase and the status wrapper.
    fn data_in(device: &mut Storage, length: usize) -> io::Result<(Vec<u8>, [u8; CSW])> {
        let mut data = vec![0; length];
        let n = device.send(&mut data)?;
        data.truncate(n);
        device.sent();
        let mut csw = [0; CSW];
        assert_eq!(device.send(&mut csw)?, CSW);
        device.sent();
        Ok((data, csw))
    }

    fn storage(bytes: usize, writable: bool) -> io::Result<(td_fs::TempDir, Storage)> {
        let dir = td_fs::TempDir::new("td-vmm-usb-storage")?;
        let image = dir.path().join("disk");
        fs::write(
            &image,
            (0..bytes).map(|n| (n / 512) as u8).collect::<Vec<_>>(),
        )?;
        let disk = Block::open(&image, writable)?;
        Ok((dir, Storage::new(disk)))
    }

    #[test]
    fn descriptors_describe_one_bulk_only_scsi_interface() -> io::Result<()> {
        let (_dir, mut device) = storage(4096, false)?;
        let mut reply = [0; 255];
        let n = device.control(&[0x80, 6, 0, 1, 0, 0, 18, 0], &mut reply);
        assert_eq!(n, Some(18));
        assert_eq!(&reply[..8], &[18, 1, 0, 2, 0, 0, 0, 64]);
        let n = device.control(&[0x80, 6, 0, 2, 0, 0, 255, 0], &mut reply);
        assert_eq!(n, Some(32));
        assert_eq!(&reply[9..18], &[9, 4, 0, 0, 2, 8, 6, 0x50, 0]);
        assert_eq!(&reply[18..21], &[7, 5, IN]);
        assert_eq!(&reply[25..28], &[7, 5, OUT]);
        // Truncated to the requested length.
        assert_eq!(
            device.control(&[0x80, 6, 0, 2, 0, 0, 9, 0], &mut reply),
            Some(9)
        );
        let n = device.control(&[0x80, 6, 3, 3, 9, 4, 255, 0], &mut reply);
        assert_eq!(n, Some(42));
        assert_eq!(&reply[2..6], &[b't', 0, b'd', 0]);
        assert_eq!(
            device.control(&[0x80, 6, 0, 6, 0, 0, 10, 0], &mut reply),
            Some(10)
        );
        assert_eq!(
            device.control(&[0xa1, 0xfe, 0, 0, 0, 0, 1, 0], &mut reply),
            Some(1)
        );
        assert_eq!(reply[0], 0);
        assert_eq!(
            device.control(&[0x00, 9, 1, 0, 0, 0, 0, 0], &mut reply),
            Some(0)
        );
        assert_eq!(
            device.control(&[0x80, 8, 0, 0, 0, 0, 1, 0], &mut reply),
            Some(1)
        );
        assert_eq!(reply[0], 1);
        assert_eq!(
            device.control(&[0x40, 0x33, 0, 0, 0, 0, 0, 0], &mut reply),
            None
        );
        Ok(())
    }

    #[test]
    fn bulk_only_transport_reads_writes_and_reports_status() -> io::Result<()> {
        let (dir, mut device) = storage(8192, true)?;
        assert_eq!(device.ready(), Ready::Pending);
        command(&mut device, &cbw(7, 36, true, &[0x12, 0, 0, 0, 36, 0]))?;
        assert_eq!(device.ready(), Ready::Data);
        let (inquiry, csw) = data_in(&mut device, 36)?;
        assert_eq!(&inquiry[8..16], b"td-vmm  ");
        assert_eq!(
            &csw[..12],
            &[b'U', b'S', b'B', b'S', 7, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(csw[12], 0);

        // READ(10) of blocks 2 and 3.
        let read = [0x28, 0, 0, 0, 0, 2, 0, 0, 2, 0];
        command(&mut device, &cbw(8, 1024, true, &read))?;
        let (data, csw) = data_in(&mut device, 1024)?;
        assert_eq!((data[0], data[1023], csw[12]), (2, 3, 0));

        // A shorter answer than requested ends the transfer early.
        command(
            &mut device,
            &cbw(9, 512, true, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        )?;
        let (capacity, csw) = data_in(&mut device, 512)?;
        assert_eq!(capacity, [0, 0, 0, 15, 0, 0, 2, 0]);
        assert_eq!(&csw[8..12], &504u32.to_le_bytes());

        // WRITE(10) of block 1 across two OUT transfers.
        command(
            &mut device,
            &cbw(10, 512, false, &[0x2a, 0, 0, 0, 0, 1, 0, 0, 1, 0]),
        )?;
        assert_eq!(device.ready(), Ready::Pending);
        assert!(device.receive(&[0xab; 256])?);
        device.received()?;
        assert!(device.receive(&[0xcd; 256])?);
        device.received()?;
        assert_eq!(device.ready(), Ready::Data);
        let (_, csw) = data_in(&mut device, 0)?;
        assert_eq!(csw[12], 0);
        let image = fs::read(dir.path().join("disk"))?;
        assert_eq!((image[512], image[767], image[768]), (0xab, 0xab, 0xcd));
        Ok(())
    }

    #[test]
    fn a_host_direction_against_the_command_is_a_phase_error() -> io::Result<()> {
        let (dir, mut device) = storage(4096, true)?;
        // READ(10) flagged host-to-device moves nothing into the image.
        command(
            &mut device,
            &cbw(1, 512, false, &[0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0]),
        )?;
        assert!(device.receive(&[0xee; 512])?);
        device.received()?;
        let (_, csw) = data_in(&mut device, 0)?;
        assert_eq!(csw[12], 2);
        // WRITE(10) flagged device-to-host serves nothing from it.
        command(
            &mut device,
            &cbw(2, 512, true, &[0x2a, 0, 0, 0, 0, 0, 0, 0, 1, 0]),
        )?;
        let (data, csw) = data_in(&mut device, 512)?;
        assert!(data.is_empty());
        assert_eq!(csw[12], 2);
        assert_eq!(fs::read(dir.path().join("disk"))?[..512], [0; 512]);
        // Only LUN 0 and a 1 to 16 byte block are meaningful.
        let mut other = cbw(3, 0, false, &[0]);
        other[13] = 1;
        command(&mut device, &other)?;
        assert_eq!(device.ready(), Ready::Stall);
        Ok(())
    }

    #[test]
    fn failures_set_sense_and_invalid_wrappers_await_reset() -> io::Result<()> {
        let (dir, mut device) = storage(4096, false)?;
        // Past the end, then a write to a protected medium.
        command(
            &mut device,
            &cbw(1, 1024, true, &[0x28, 0, 0, 0, 0, 7, 0, 0, 2, 0]),
        )?;
        let (data, csw) = data_in(&mut device, 1024)?;
        assert!(data.is_empty());
        assert_eq!(csw[12], 1);
        command(&mut device, &cbw(2, 18, true, &[0x03, 0, 0, 0, 18, 0]))?;
        let (sense, _) = data_in(&mut device, 18)?;
        assert_eq!((sense[2], sense[12]), (0x05, 0x21));
        command(
            &mut device,
            &cbw(3, 512, false, &[0x2a, 0, 0, 0, 0, 0, 0, 0, 1, 0]),
        )?;
        assert!(device.receive(&[0xff; 512])?);
        device.received()?;
        let (_, csw) = data_in(&mut device, 0)?;
        assert_eq!(csw[12], 1);
        assert_eq!(fs::read(dir.path().join("disk"))?[0], 0);
        command(&mut device, &cbw(4, 4, true, &[0x1a, 0, 0x3f, 0, 4, 0]))?;
        let (mode, _) = data_in(&mut device, 4)?;
        assert_eq!(mode[2], 0x80);
        command(&mut device, &cbw(5, 0, false, &[0xff]))?;
        let (_, csw) = data_in(&mut device, 0)?;
        assert_eq!(csw[12], 1);

        // A wrapper of the wrong size stalls until mass storage reset.
        command(&mut device, &cbw(6, 0, false, &[0])[..30])?;
        assert_eq!(device.ready(), Ready::Stall);
        assert!(!device.receive(&[0; CBW])?);
        let mut reply = [0; 8];
        device.control(&[0x21, 0xff, 0, 0, 0, 0, 0, 0], &mut reply);
        assert_eq!(device.ready(), Ready::Pending);
        command(&mut device, &cbw(7, 0, false, &[0]))?;
        let (_, csw) = data_in(&mut device, 0)?;
        assert_eq!((csw[4], csw[12]), (7, 0));
        Ok(())
    }
}
