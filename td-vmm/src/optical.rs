//! A read-only optical drive: its SCSI commands answer the virtio-scsi
//! request queue and the AHCI packet port.
use crate::{
    block::open_image,
    invalid,
    virtio::{part, read_at, Descriptor},
};
use std::{fs::File, io, os::unix::fs::FileExt, path::Path};

pub(super) const SECTOR: u32 = 2048;
pub(super) const MAX_SECTORS: u32 = 2048; // virtio-scsi counts 512-byte sectors

pub(super) struct Drive {
    image: File,
    blocks: u32,
}

pub(super) enum Reply {
    Data(usize),
    Read { block: u32, count: u32 },
    Sense(u8, u8),
}

impl Drive {
    pub(super) fn duplicate(&self) -> io::Result<Self> {
        Ok(Self {
            image: self.image.try_clone()?,
            blocks: self.blocks,
        })
    }

    pub(super) fn blocks(&self) -> u32 {
        self.blocks
    }

    pub(super) fn read(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.image.read_exact_at(buf, offset)
    }

    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let (image, bytes) = open_image(path, false, SECTOR.into())?;
        let blocks = u32::try_from(bytes / u64::from(SECTOR))
            .map_err(|_| invalid("optical image exceeds READ CAPACITY(10)"))?;
        Ok(Self { image, blocks })
    }

    pub(super) fn command(&self, cdb: &[u8; 32], data: &mut [u8; 64]) -> io::Result<Reply> {
        let &[op, flags, page, _, allocation, _, track, _, _, format, ..] = cdb;
        let allocation16 = usize::from(u16::from_be_bytes(part(cdb, 7)?));
        Ok(match op {
            0x00 | 0x1e => Reply::Data(0), // ready, prevent/allow removal
            0x03 => {
                data[..18]
                    .copy_from_slice(&[0x70, 0, 0, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
                Reply::Data(18.min(allocation.into()))
            }
            0x12 if flags == 0 && page == 0 => {
                data[..8].copy_from_slice(&[5, 0x80, 5, 2, 31, 0, 0, 0]);
                data[8..36].copy_from_slice(b"td      Read-only CD-ROM0001");
                let requested = u16::from_be_bytes(part(cdb, 3)?);
                Reply::Data(36.min(usize::from(requested)))
            }
            0x25 => {
                data[..4].copy_from_slice(&(self.blocks - 1).to_be_bytes());
                data[4..8].copy_from_slice(&SECTOR.to_be_bytes());
                Reply::Data(8)
            }
            0x28 | 0xa8 => Reply::Read {
                block: u32::from_be_bytes(part(cdb, 2)?),
                count: if op == 0x28 {
                    u16::from_be_bytes(part(cdb, 7)?).into()
                } else {
                    u32::from_be_bytes(part(cdb, 6)?)
                },
            },
            0x43 if page & 15 == 0 && format >> 6 == 0 && matches!(track, 0 | 1 | 0xaa) => {
                // A single data track and the lead-out, in LBA or MSF.
                let first = track != 0xaa;
                let len = if first { 20 } else { 12 };
                data[..4].copy_from_slice(&[0, (len - 2) as u8, 1, 1]);
                let (tracks, _) = data[4..20].as_chunks_mut::<8>();
                for (descriptor, (number, lba)) in tracks.iter_mut().zip(
                    [(1, 0), (0xaa, self.blocks)]
                        .into_iter()
                        .skip(usize::from(!first)),
                ) {
                    let address = if flags & 2 == 0 {
                        lba.to_be_bytes()
                    } else {
                        let frames = u64::from(lba) + 150;
                        let Ok(minutes) = u8::try_from(frames / 4500) else {
                            return Ok(Reply::Sense(5, 0x24));
                        };
                        [0, minutes, ((frames / 75) % 60) as u8, (frames % 75) as u8]
                    };
                    *descriptor = [0, 0x14, number, 0, 0, 0, 0, 0];
                    descriptor[4..].copy_from_slice(&address);
                }
                Reply::Data(len.min(allocation16))
            }
            0x5a if matches!(page, 0x2a | 0x3f) => {
                // MMC capabilities page with no write or media-change capability.
                data[..10].copy_from_slice(&[0, 26, 0, 0x80, 0, 0, 0, 0, 0x2a, 18]);
                Reply::Data(28.min(allocation16))
            }
            0xa0 => {
                // One eight-byte LUN entry, LUN zero.
                data[..4].copy_from_slice(&8u32.to_be_bytes());
                Reply::Data(16.min(u32::from_be_bytes(part(cdb, 6)?) as usize))
            }
            0x2a | 0xaa => Reply::Sense(7, 0x27), // write protected
            0x12 | 0x43 | 0x5a => Reply::Sense(5, 0x24), // invalid field
            _ => Reply::Sense(5, 0x20),           // unsupported operation
        })
    }

    pub(super) fn control(mem: &File, chain: &[Descriptor]) -> io::Result<u32> {
        let [header, response] = chain else {
            return Err(invalid("invalid SCSI control chain"));
        };
        if header.flags & 2 != 0 || header.len < 4 || response.flags & 2 == 0 {
            return Err(invalid("invalid SCSI control framing"));
        }
        let kind = u32::from_le_bytes(read_at(mem, header.addr)?);
        let reply: &[u8] = match (kind, header.len) {
            (0, 24) => &[11],                // TMF function rejected
            (1 | 2, 16) => &[0, 0, 0, 0, 0], // no asynchronous events
            _ => return Err(invalid("unknown SCSI control request")),
        };
        if response.len < reply.len() as u32 {
            return Err(invalid("short SCSI control response"));
        }
        mem.write_all_at(reply, response.addr)?;
        Ok(reply.len() as u32)
    }

    pub(super) fn request(&self, mem: &File, chain: &[Descriptor]) -> io::Result<u32> {
        let (header, rest) = chain
            .split_first()
            .ok_or_else(|| invalid("missing SCSI request"))?;
        let first_in = rest
            .iter()
            .position(|d| d.flags & 2 != 0)
            .ok_or_else(|| invalid("missing SCSI response"))?;
        let (out, writable) = rest.split_at(first_in);
        let (response, input) = writable
            .split_first()
            .ok_or_else(|| invalid("missing SCSI response"))?;
        if header.flags & 2 != 0
            || header.len != 51
            || response.len < 108
            || input.iter().any(|d| d.flags & 2 == 0)
        {
            return Err(invalid("invalid SCSI descriptor framing"));
        }
        let capacity = input
            .iter()
            .chain(out)
            .try_fold(0u32, |sum, d| sum.checked_add(d.len))
            .ok_or_else(|| invalid("SCSI transfer size overflow"))?;
        let lun: [u8; 8] = read_at(mem, header.addr)?;
        let mut status = [0u8; 108];
        let mut transferred = 0;
        if lun != [1, 0, 0x40, 0, 0, 0, 0, 0] && lun != [1, 0, 0, 0, 0, 0, 0, 0] {
            status[11] = 3; // BAD_TARGET
        } else {
            let cdb = read_at(mem, header.addr + 19)?;
            let mut data = [0; 64];
            let reply = self.command(&cdb, &mut data)?;
            let sense = match reply {
                Reply::Sense(key, asc) => Some((key, asc)),
                _ if !out.is_empty() => Some((5, 0x24)),
                Reply::Data(len) => {
                    let mut bytes = data
                        .get(..len)
                        .ok_or_else(|| invalid("optical response size"))?;
                    for desc in input {
                        let (part, rest) = bytes.split_at(bytes.len().min(desc.len as usize));
                        mem.write_all_at(part, desc.addr)?;
                        transferred += part.len() as u32;
                        bytes = rest;
                    }
                    None
                }
                Reply::Read { block, count } => {
                    if block.checked_add(count).is_none_or(|end| end > self.blocks) {
                        Some((5, 0x21))
                    } else if count > MAX_SECTORS / 4 || count * SECTOR > capacity {
                        Some((5, 0x24))
                    } else {
                        let total = count * SECTOR;
                        let mut buf = [0u8; 16384];
                        for desc in input {
                            let length = desc.len.min(total - transferred);
                            let mut offset = 0;
                            while offset < length {
                                let n = (length - offset).min(buf.len() as u32);
                                let part = buf
                                    .get_mut(..n as usize)
                                    .ok_or_else(|| invalid("optical read size"))?;
                                self.image.read_exact_at(
                                    part,
                                    u64::from(block) * u64::from(SECTOR) + u64::from(transferred),
                                )?;
                                mem.write_all_at(part, desc.addr + u64::from(offset))?;
                                transferred += n;
                                offset += n;
                            }
                        }
                        None
                    }
                }
            };
            if let Some((key, asc)) = sense {
                status[..4].copy_from_slice(&18u32.to_le_bytes());
                status[10] = 2;
                status[12..30].copy_from_slice(&[
                    0x70, 0, key, 0, 0, 0, 0, 10, 0, 0, 0, 0, asc, 0, 0, 0, 0, 0,
                ]);
            }
        }
        status[4..8].copy_from_slice(&(capacity - transferred).to_le_bytes());
        mem.write_all_at(&status, response.addr)?;
        Ok(108 + transferred)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_optical_sector_scattered_and_invalid_commands_leave_medium_intact() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-optical")?;
        let path = dir.path().join("medium");
        let image = File::create_new(&path)?;
        image.set_len(4096)?;
        image.write_all_at(b"end", 4093)?;
        let drive = Drive::open(&path)?;
        let ram = File::create_new(dir.path().join("ram"))?;
        ram.set_len(8192)?;
        let descriptor = |addr, len, flags| Descriptor { addr, len, flags };
        let chain = [
            descriptor(0, 51, 1),
            descriptor(128, 108, 3),
            descriptor(256, 2046, 3),
            descriptor(4096, 2, 2),
        ];
        ram.write_all_at(&[1, 0, 0x40, 0, 0, 0, 0, 0], 0)?;
        ram.write_all_at(&[0x12, 0, 0, 1, 0, 0], 19)?;
        assert_eq!(drive.request(&ram, &chain)?, 108 + 36);
        assert_eq!(read_at::<8>(&ram, 256 + 8)?, *b"td      ");
        ram.write_all_at(&[0x28, 0, 0, 0, 0, 1, 0, 0, 1, 0], 19)?;
        assert_eq!(drive.request(&ram, &chain)?, 108 + 2048);
        assert_eq!(read_at::<1>(&ram, 256 + 2045)?, *b"e");
        assert_eq!(read_at::<2>(&ram, 4096)?, *b"nd");
        ram.write_all_at(&[2], 19 + 5)?;
        assert_eq!(drive.request(&ram, &chain)?, 108);
        assert_eq!(read_at::<1>(&ram, 128 + 10)?, [2]);
        assert_eq!(read_at::<1>(&ram, 128 + 24)?, [0x21]);
        ram.write_all_at(&[0x2a], 19)?;
        let write = [chain[0], descriptor(256, 2048, 1), chain[1]];
        assert_eq!(drive.request(&ram, &write)?, 108);
        assert_eq!(read_at::<1>(&ram, 128 + 24)?, [0x27]);
        assert_eq!(read_at::<3>(&image, 4093)?, *b"end");
        assert!(drive
            .request(&ram, &[chain[0], descriptor(128, 12, 2)])
            .is_err());
        Ok(())
    }
}
