//! Linux x86 boot protocol, 32-bit protected-mode entry.
use crate::invalid;
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
};

pub(super) const PARAMS: usize = 0x7000;
pub(super) const GDT: usize = 0x500;
const CMDLINE: usize = 0x20000;
const HIGH_RAM: usize = 0x100000;
pub(super) const LOW_LIMIT: usize = 3 << 30;
pub(super) const HIGH_BASE: usize = 4 << 30;

fn region(bytes: &mut [u8], start: usize, size: usize) -> io::Result<&mut [u8]> {
    bytes
        .get_mut(start..)
        .and_then(|rest| rest.get_mut(..size))
        .ok_or_else(|| invalid("boot field outside guest memory"))
}

fn put(bytes: &mut [u8], start: usize, value: &[u8]) -> io::Result<()> {
    region(bytes, start, value.len())?.copy_from_slice(value);
    Ok(())
}

fn field<const N: usize>(head: &[u8], offset: usize) -> io::Result<[u8; N]> {
    head.get(offset..)
        .and_then(|b| b.get(..N))
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| invalid("truncated kernel header"))
}

fn size(file: &File) -> io::Result<usize> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(invalid("expected a nonempty regular guest image"));
    }
    usize::try_from(metadata.len()).map_err(|_| invalid("image too large"))
}

pub(super) fn load(
    ram: &mut [u8],
    mut kernel: File,
    mut initrd: File,
    cmdline: &[u8],
    screen: bool,
) -> io::Result<usize> {
    let image_size = size(&kernel)?;
    let initrd_size = size(&initrd)?;
    let mut header = [0; 4096];
    kernel.read_exact(&mut header)?;
    if field::<2>(&header, 0x1fe)? != [0x55, 0xaa]
        || field::<4>(&header, 0x202)? != *b"HdrS"
        || u16::from_le_bytes(field(&header, 0x206)?) < 0x20c
        || field::<1>(&header, 0x211)?[0] & 1 == 0
        || u16::from_le_bytes(field(&header, 0x236)?) & 1 == 0
    {
        return Err(invalid(
            "expected a 64-bit Linux bzImage with boot protocol 2.12 or newer",
        ));
    }
    let setup = field::<1>(&header, 0x1f1)?[0];
    let payload_offset = (1 + usize::from(if setup == 0 { 4 } else { setup })) * 512;
    let image_bytes = image_size
        .checked_sub(payload_offset)
        .filter(|n| *n != 0)
        .ok_or_else(|| invalid("empty kernel payload"))?;
    let load = if field::<1>(&header, 0x234)? == [0] {
        u32::from_le_bytes(field(&header, 0x214)?) as usize
    } else {
        let align = u32::from_le_bytes(field(&header, 0x230)?) as usize;
        let preferred = usize::try_from(u64::from_le_bytes(field(&header, 0x258)?))
            .map_err(|_| invalid("invalid preferred kernel address"))?;
        if !align.is_power_of_two() || preferred % align != 0 {
            return Err(invalid("invalid preferred kernel alignment"));
        }
        preferred
    };
    if load < HIGH_RAM {
        return Err(invalid("kernel load address overlaps low memory"));
    }
    let footprint = u32::from_le_bytes(field(&header, 0x260)?) as usize;
    let initrd_max = u32::from_le_bytes(field(&header, 0x22c)?) as usize;
    let high_bytes = ram.len().saturating_sub(HIGH_BASE);
    let low_end = ram.len().min(LOW_LIMIT);
    let ram_len = if screen {
        crate::screen::base(low_end)?
    } else {
        low_end
    };
    let initrd_addr = ram_len
        .min(initrd_max + 1)
        .checked_sub(initrd_size)
        .ok_or_else(|| invalid("initramfs exceeds memory"))?
        & !4095;
    if load
        .checked_add(image_bytes.max(footprint))
        .is_none_or(|end| end > initrd_addr)
    {
        return Err(invalid("kernel and initramfs overlap"));
    }
    if cmdline.len() > 4095
        || cmdline.len() > u32::from_le_bytes(field(&header, 0x238)?) as usize
        || cmdline.contains(&0)
    {
        return Err(invalid("invalid kernel command line"));
    }
    let header_end = 0x202 + usize::from(field::<1>(&header, 0x201)?[0]);
    let setup_header = header
        .get(0x1f1..header_end)
        .filter(|h| h.len() >= 0x264 - 0x1f1)
        .ok_or_else(|| invalid("short setup header"))?;
    put(ram, PARAMS + 0x1f1, setup_header)?;
    put(ram, PARAMS + 0x210, &[0xff])?;
    put(ram, PARAMS + 0x214, &(load as u32).to_le_bytes())?;
    put(ram, PARAMS + 0x218, &(initrd_addr as u32).to_le_bytes())?;
    put(ram, PARAMS + 0x21c, &(initrd_size as u32).to_le_bytes())?;
    put(ram, PARAMS + 0x228, &(CMDLINE as u32).to_le_bytes())?;
    put(ram, CMDLINE, cmdline)?;
    if screen {
        use crate::screen::{HEIGHT, RESERVATION, WIDTH};
        let address = u32::try_from(ram_len).map_err(|_| invalid("framebuffer above 4 GiB"))?;
        put(ram, PARAMS + 0x0f, &[0x23])?; // VIDEO_TYPE_VLFB
        put(ram, PARAMS + 0x12, &(WIDTH as u16).to_le_bytes())?;
        put(ram, PARAMS + 0x14, &(HEIGHT as u16).to_le_bytes())?;
        put(ram, PARAMS + 0x16, &32u16.to_le_bytes())?;
        put(ram, PARAMS + 0x18, &address.to_le_bytes())?;
        put(
            ram,
            PARAMS + 0x1c,
            &((RESERVATION >> 16) as u32).to_le_bytes(),
        )?;
        put(ram, PARAMS + 0x24, &((WIDTH * 4) as u16).to_le_bytes())?;
        put(ram, PARAMS + 0x26, &[8, 16, 8, 8, 8, 0, 8, 24])?;
    }
    let entries = 3 + u8::from(screen) + u8::from(high_bytes != 0);
    put(ram, PARAMS + 0x1e8, &[entries])?;
    for (i, (base, len, kind)) in [
        (0u64, 0x9fc00u64, 1u32),
        (0x9fc00, 0x60400, 2),
        (
            HIGH_RAM as u64,
            ram_len
                .checked_sub(HIGH_RAM)
                .ok_or_else(|| invalid("missing high RAM"))? as u64,
            1,
        ),
        (
            ram_len as u64,
            if screen {
                crate::screen::RESERVATION as u64
            } else {
                0
            },
            2,
        ),
        (HIGH_BASE as u64, high_bytes as u64, 1),
    ]
    .into_iter()
    .filter(|(_, len, _)| *len != 0)
    .enumerate()
    {
        let p = PARAMS + 0x2d0 + i * 20;
        put(ram, p, &base.to_le_bytes())?;
        put(ram, p + 8, &len.to_le_bytes())?;
        put(ram, p + 16, &kind.to_le_bytes())?;
    }
    put(ram, GDT + 16, &0x00cf9b000000ffffu64.to_le_bytes())?;
    put(ram, GDT + 24, &0x00cf93000000ffffu64.to_le_bytes())?;
    kernel.seek(SeekFrom::Start(payload_offset as u64))?;
    kernel.read_exact(region(ram, load, image_bytes)?)?;
    initrd.read_exact(region(ram, initrd_addr, initrd_size)?)?;
    Ok(load)
}

#[derive(Clone, Copy)]
pub(super) enum Cloud {
    Azure,
    Ec2,
    Gce,
}

/// SMBIOS 3 entry point in the legacy scan window and its table, both
/// inside the reserved E820 region so the selector's kexec preserves them.
pub(super) fn cloud_identity(ram: &mut [u8], cloud: Cloud) -> io::Result<()> {
    const ENTRY: usize = 0xf0000;
    const TABLE: usize = ENTRY + 0x100;
    // The Type 1 strings, and which of them is the product name.
    let (system, product): (&[u8], u8) = match cloud {
        Cloud::Azure => (b"Microsoft Corporation\0\0", 0),
        Cloud::Ec2 => (b"Amazon EC2\0\0", 0),
        Cloud::Gce => (b"Google\0Google Compute Engine\0\0", 2),
    };
    let mut cursor = TABLE;
    let mut append = |data: &[u8]| -> io::Result<()> {
        put(ram, cursor, data)?;
        cursor += data.len();
        Ok(())
    };
    let mut info = [0; 27];
    put(&mut info, 0, &[1, 27, 1, 0, 1, product])?;
    append(&info)?;
    append(system)?;
    if matches!(cloud, Cloud::Azure) {
        let mut chassis = [0; 22];
        put(&mut chassis, 0, &[3, 22, 3, 0, 0, 2, 0, 0, 1])?;
        append(&chassis)?;
        append(b"7783-7084-3265-9085-8269-3286-77\0\0")?;
    }
    append(&[127, 4, 0xff, 0xff, 0, 0])?;
    let mut ep = [0; 24];
    put(&mut ep, 0, b"_SM3_")?;
    put(&mut ep, 6, &[24, 3, 0, 0, 1])?;
    put(&mut ep, 12, &((cursor - TABLE) as u32).to_le_bytes())?;
    put(&mut ep, 16, &(TABLE as u64).to_le_bytes())?;
    let checksum = ep.iter().fold(0u8, |sum, byte| sum.wrapping_sub(*byte));
    put(&mut ep, 5, &[checksum])?;
    put(ram, ENTRY, &ep)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    #[allow(clippy::indexing_slicing)]
    fn cloud_entry_describes_its_table_in_reserved_memory() -> io::Result<()> {
        for (cloud, vendor, product, chassis) in [
            (Cloud::Ec2, b"Amazon EC2".as_slice(), 0, false),
            (Cloud::Azure, b"Microsoft Corporation".as_slice(), 0, true),
            (
                Cloud::Gce,
                b"Google\0Google Compute Engine".as_slice(),
                2,
                false,
            ),
        ] {
            let mut memory = vec![0; HIGH_RAM];
            cloud_identity(&mut memory, cloud)?;
            let entry = &memory[0xf0000..0xf0018];
            assert_eq!(&entry[..5], b"_SM3_");
            assert_eq!(entry[6] as usize, entry.len());
            assert_eq!(entry.iter().copied().fold(0u8, u8::wrapping_add), 0);
            let address = u64::from_le_bytes(field(entry, 16)?) as usize;
            let size = u32::from_le_bytes(field(entry, 12)?) as usize;
            let table = &memory[address..address + size];
            assert_eq!(&table[..6], &[1, 27, 1, 0, 1, product]);
            let strings = &table[27..];
            assert!(strings.starts_with(vendor));
            let tail = &strings[vendor.len() + 2..];
            if chassis {
                assert_eq!(tail[0], 3);
                assert_eq!(tail[8], 1);
                assert!(
                    tail[tail[1] as usize..].starts_with(b"7783-7084-3265-9085-8269-3286-77\0\0")
                );
            } else {
                assert_eq!(tail.len(), 6);
            }
            assert!(table.ends_with(&[127, 4, 0xff, 0xff, 0, 0]));
        }
        Ok(())
    }

    #[test]
    fn kernel_and_archive_must_fit_at_distinct_guest_addresses() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-loader")?;
        let kernel = dir.path().join("kernel");
        let initrd = dir.path().join("archive");
        fs::write(&initrd, b"archive")?;
        let mut header = [0; 8192];
        put(&mut header, 0x1f1, &[7])?;
        put(&mut header, 0x1fe, &[0x55, 0xaa])?;
        put(&mut header, 0x201, &[0x6a])?;
        put(&mut header, 0x202, b"HdrS")?;
        put(&mut header, 0x206, &0x20cu16.to_le_bytes())?;
        put(&mut header, 0x211, &[1])?;
        put(&mut header, 0x214, &0x100000u32.to_le_bytes())?;
        put(&mut header, 0x22c, &u32::MAX.to_le_bytes())?;
        put(&mut header, 0x236, &1u16.to_le_bytes())?;
        put(&mut header, 0x238, &32u32.to_le_bytes())?;
        put(&mut header, 0x260, &4096u32.to_le_bytes())?;
        put(&mut header, 4096, b"payload")?;
        fs::write(&kernel, header)?;
        let mut memory = vec![0; 2 << 20];
        let run = |memory: &mut [u8], screen| {
            load(
                memory,
                File::open(&kernel)?,
                File::open(&initrd)?,
                b"console=ttyS0",
                screen,
            )
        };
        assert_eq!(run(&mut memory, false)?, HIGH_RAM);
        let high_length = PARAMS + 0x2d0 + 2 * 20 + 8;
        assert_eq!(
            u64::from_le_bytes(field(&memory, high_length)?),
            (memory.len() - HIGH_RAM) as u64
        );
        assert_eq!(
            memory.get(HIGH_RAM..HIGH_RAM + 7),
            Some(b"payload".as_slice())
        );
        assert_eq!(memory.get(0x1ff000..0x1ff007), Some(b"archive".as_slice()));
        assert_eq!(
            memory.get(CMDLINE..CMDLINE + 14),
            Some(b"console=ttyS0\0".as_slice())
        );
        assert!(run(&mut memory, true).is_err());
        let mut painted = vec![0; (2 << 20) + crate::screen::RESERVATION];
        assert_eq!(run(&mut painted, true)?, HIGH_RAM);
        assert_eq!(field::<1>(&painted, PARAMS + 0x1e8)?, [4]);
        assert_eq!(field::<1>(&memory, PARAMS + 0x0f)?, [0]);
        assert_eq!(field::<1>(&painted, PARAMS + 0x0f)?, [0x23]);
        for (offset, expected) in [(0x12, 1280), (0x14, 800), (0x16, 32), (0x24, 5120)] {
            assert_eq!(
                u16::from_le_bytes(field(&painted, PARAMS + offset)?),
                expected
            );
        }
        assert_eq!(u32::from_le_bytes(field(&painted, PARAMS + 0x1c)?), 64);
        assert_eq!(
            field::<8>(&painted, PARAMS + 0x26)?,
            [8, 16, 8, 8, 8, 0, 8, 24]
        );
        let fourth = PARAMS + 0x2d0 + 3 * 20;
        assert_eq!(u64::from_le_bytes(field(&painted, fourth)?), 2 << 20);
        assert_eq!(
            u64::from_le_bytes(field(&painted, fourth + 8)?),
            crate::screen::RESERVATION as u64
        );
        assert_eq!(u32::from_le_bytes(field(&painted, fourth + 16)?), 2);
        assert_eq!(u32::from_le_bytes(field(&painted, PARAMS + 0x18)?), 2 << 20);
        assert_eq!(
            u32::from_le_bytes(field(&painted, PARAMS + 0x218)?),
            0x1ff000
        );
        assert_eq!(
            u64::from_le_bytes(field(&painted, high_length)?),
            (2 << 20) - HIGH_RAM as u64
        );
        put(&mut header, 0x260, &0x100000u32.to_le_bytes())?;
        fs::write(&kernel, header)?;
        assert!(run(&mut memory, false).is_err());
        Ok(())
    }
}
