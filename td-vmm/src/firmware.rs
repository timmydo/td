//! The reset ROM and PC platform registers used by the x64 OVMF disk boot.
use crate::{invalid, kvm::Ram};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Instant,
};

fn input(path: &Path) -> io::Result<(File, usize)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(0x800)
        .open(path)?;
    let info = file.metadata()?;
    if !info.is_file() || info.len() == 0 || info.len() > 4 << 20 || info.len() % 4096 != 0 {
        return Err(invalid(
            "expected a page-aligned OVMF image of at most 4 MiB",
        ));
    }
    Ok((file, info.len() as usize))
}

pub(super) struct Image {
    pub(super) rom: Ram,
    pub(super) vars: Flash,
}

pub(super) fn load(code: &Path, vars: &Path, budget: &td_alloc::Budget) -> io::Result<Image> {
    let (mut code, code_len) = input(code)?;
    let (mut vars, vars_len) = input(vars)?;
    let total = vars_len + code_len;
    if !matches!(total, 0x200000 | 0x400000) {
        return Err(invalid("expected a matching 2 or 4 MiB OVMF pair"));
    }
    let mut rom = Ram::new(code_len)?;
    code.read_exact(rom.bytes())?;
    let mut bytes = td_alloc::Buffer::filled(budget, vars_len, 0)
        .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
    vars.read_exact(&mut bytes)?;
    Ok(Image {
        rom,
        vars: Flash {
            base: (1u64 << 32) - total as u64,
            bytes,
            mode: Mode::Array,
            status: 0,
        },
    })
}

enum Mode {
    Array,
    Status,
    Program(usize),
    Erase(usize),
}

pub(super) struct Flash {
    base: u64,
    bytes: td_alloc::Buffer<u8>,
    mode: Mode,
    status: u8,
}

impl Flash {
    pub(super) fn access(&mut self, addr: u64, data: &mut [u8], write: bool) {
        let Some(offset) = addr
            .checked_sub(self.base)
            .and_then(|n| usize::try_from(n).ok())
        else {
            return;
        };
        if !write {
            if let Some(src) = self.bytes.get(offset..).and_then(|s| s.get(..data.len())) {
                if matches!(self.mode, Mode::Array) {
                    data.copy_from_slice(src);
                } else {
                    data.fill(self.status);
                }
            }
            return;
        }
        let [byte] = *data else { return };
        if offset >= self.bytes.len() {
            return;
        }
        match self.mode {
            Mode::Program(at) => {
                self.status = 0x90;
                if at == offset {
                    if let Some(value) = self.bytes.get_mut(at) {
                        if *value & byte == byte {
                            *value = byte;
                            self.status = 0x80;
                        }
                    }
                }
                self.mode = Mode::Status;
            }
            Mode::Erase(block) => {
                self.status = 0xa0;
                if byte == 0xd0 && offset / 4096 == block {
                    if let Some(page) = self
                        .bytes
                        .get_mut(block * 4096..)
                        .and_then(|s| s.get_mut(..4096))
                    {
                        page.fill(0xff);
                        self.status = 0x80;
                    }
                }
                self.mode = Mode::Status;
            }
            _ => match byte {
                0xff => self.mode = Mode::Array,
                0x50 => {
                    self.status = 0;
                    self.mode = Mode::Status;
                }
                0x70 => self.mode = Mode::Status,
                0x10 | 0x40 => self.mode = Mode::Program(offset),
                0x20 => self.mode = Mode::Erase(offset / 4096),
                _ => {
                    self.status = 0xb0;
                    self.mode = Mode::Status;
                }
            },
        }
    }
}

/// PIIX ISA bridge and its fixed, enabled power-management I/O window.
pub(super) fn bridge_config(pm: bool) -> [u8; 256] {
    let mut config = [0u8; 256];
    config[0] = 0x86;
    config[1] = 0x80;
    if pm {
        config[2] = 0x13;
        config[3] = 0x71;
        config[4] = 1;
        config[10] = 0x80;
        config[11] = 6;
        config[0x40] = 1;
        config[0x41] = 0xb0;
        config[0x80] = 1;
    } else {
        config[3] = 0x70;
        config[10] = 1;
        config[11] = 6;
        config[14] = 0x80;
    }
    config
}

pub(super) const PRIMARY_DISK: &BootOrder = &BootOrder::new(b"/pci@i0cf8/scsi@2/disk@0,0\n\0");
pub(super) const SECONDARY_DISK: &BootOrder = &BootOrder::new(b"/pci@i0cf8/scsi@3/disk@0,0\n\0");
pub(super) const OPTICAL: &BootOrder = &BootOrder::new(b"/pci@i0cf8/scsi@2/channel@0/disk@0,0\n\0");
// OVMF names an NVMe controller by QEMU's legacy identity, whatever its ID.
pub(super) const NVME_PRIMARY: &BootOrder =
    &BootOrder::new(b"/pci@i0cf8/pci8086,5845@2/namespace@1,0\n\0");
pub(super) const NVME_SECONDARY: &BootOrder =
    &BootOrder::new(b"/pci@i0cf8/pci8086,5845@3/namespace@1,0\n\0");
// A packet device's boot option sits under its adapter's PCI slot, which
// OVMF translates generically for an unrecognized node name.
pub(super) const SATA_OPTICAL: &BootOrder = &BootOrder::new(b"/pci@i0cf8/sata@2\n\0");
// OVMF matches a USB device by its controller's PCI slot.
pub(super) const USB: &BootOrder =
    &BootOrder::new(b"/pci@i0cf8/usb@9/storage@1/channel@0/disk@0,0\n\0");
// OVMF translates the Q35 SATA form to the slot and port: Sata(0,0xFFFF,0).
pub(super) const AHCI_PRIMARY: &BootOrder =
    &BootOrder::new(b"/pci@i0cf8/pci8086,2922@2/drive@0/disk@0\n\0");
pub(super) const AHCI_SECONDARY: &BootOrder =
    &BootOrder::new(b"/pci@i0cf8/pci8086,2922@3/drive@0/disk@0\n\0");
const ORDER_ITEM: u16 = 0x20;

#[derive(Debug, Eq, PartialEq)]
pub(super) struct BootOrder {
    path: &'static [u8],
    directory: [u8; 68],
}

impl BootOrder {
    const fn new(path: &'static [u8]) -> Self {
        // fw_cfg uses big-endian count, size and selector and a padded file name.
        let mut directory = [0; 68];
        let (count, entry) = directory.split_at_mut(4);
        count.copy_from_slice(&1u32.to_be_bytes());
        let (size, entry) = entry.split_at_mut(4);
        size.copy_from_slice(&(path.len() as u32).to_be_bytes());
        let (selector, entry) = entry.split_at_mut(2);
        selector.copy_from_slice(&ORDER_ITEM.to_be_bytes());
        let (_, name) = entry.split_at_mut(2);
        name.split_at_mut(9).0.copy_from_slice(b"bootorder");
        Self { path, directory }
    }
}

pub(super) struct Platform {
    start: Instant,
    boot_order: Option<&'static BootOrder>,
    extended: [u8; 2],
    above_4g: [u8; 4],
    selector: u16,
    cursor: usize,
}
impl Platform {
    pub(super) fn new(address_end: usize, boot_order: Option<&'static BootOrder>) -> Self {
        Self {
            start: Instant::now(),
            boot_order,
            extended: ((address_end
                .min(crate::boot::LOW_LIMIT)
                .saturating_sub(16 << 20)
                >> 16) as u16)
                .to_le_bytes(),
            above_4g: ((address_end.saturating_sub(crate::boot::HIGH_BASE) >> 16) as u32)
                .to_le_bytes(),
            selector: 0,
            cursor: 0,
        }
    }
    pub(super) fn memory_cmos(&self, index: u8) -> Option<u8> {
        match index {
            0x34..=0x35 => self.extended.get(usize::from(index - 0x34)).copied(),
            0x5b..=0x5d => self.above_4g.get(usize::from(index - 0x5b)).copied(),
            _ => None,
        }
    }

    pub(super) fn port(&mut self, port: u16, word: &mut [u8], read: bool) {
        match (port, word, read) {
            (0x510, [lo, hi], false) => {
                self.selector = u16::from_le_bytes([*lo, *hi]);
                self.cursor = 0;
            }
            (0x511, [value], true) => {
                let item: &[u8] = match self.selector {
                    0 => b"QEMU",       // fw_cfg signature
                    1 => &[1, 0, 0, 0], // read-only PIO interface
                    5 | 0xf => &[1, 0], // boot CPUs and maximum CPUs
                    0x19 => self.boot_order.map_or(&[][..], |entry| &entry.directory),
                    ORDER_ITEM => self.boot_order.map_or(&[][..], |entry| entry.path),
                    _ => &[],
                };
                *value = item.get(self.cursor).copied().unwrap_or(0);
                self.cursor = self.cursor.saturating_add(1);
            }
            (0xb008, bytes @ [_, _, _, _], true) => {
                let ticks = (self.start.elapsed().as_nanos() * 3_579_545 / 1_000_000_000) as u32;
                bytes.copy_from_slice(&(ticks & 0xff_ffff).to_le_bytes());
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vars_precede_code_and_reset_vector_in_private_rom() -> io::Result<()> {
        use std::os::unix::fs::FileExt;
        let dir = td_fs::TempDir::new("td-ovmf")?;
        let vars = dir.path().join("vars.fd");
        let code = dir.path().join("code.fd");
        let v = File::create(&vars)?;
        let c = File::create(&code)?;
        v.set_len(4096)?;
        c.set_len((2 << 20) - 4096)?;
        v.write_all_at(b"vars", 0)?;
        c.write_all_at(b"code", 0)?;
        c.write_all_at(b"reset", (2 << 20) - 4096 - 16)?;
        let policy = |bytes, attempts| {
            td_alloc::Budget::with_reservation_limit(bytes, attempts)
                .map_err(|_| io::ErrorKind::OutOfMemory)
        };
        let budget = policy(8192, 1)?;
        let small = policy(4095, 1)?;
        let refused = policy(8192, 0)?;
        assert_eq!(
            load(&code, &vars, &refused).err().map(|e| e.kind()),
            Some(io::ErrorKind::OutOfMemory)
        );
        assert_eq!(
            load(&code, &vars, &small).err().map(|e| e.kind()),
            Some(io::ErrorKind::OutOfMemory)
        );
        let Image {
            mut rom,
            vars: flash,
        } = load(&code, &vars, &budget)?;
        assert_eq!(flash.bytes.get(..4), Some(b"vars".as_slice()));
        assert_eq!(rom.bytes().get(..4), Some(b"code".as_slice()));
        assert_eq!(
            rom.bytes()
                .get((2 << 20) - 4096 - 16..(2 << 20) - 4096 - 11),
            Some(b"reset".as_slice())
        );
        v.set_len(8192)?;
        assert!(load(&code, &vars, &budget).is_err());
        v.set_len(1)?;
        assert!(load(&code, &vars, &budget).is_err());
        Ok(())
    }

    #[test]
    fn flash_commands_only_change_the_selected_byte_or_erase_block(
    ) -> Result<(), td_alloc::BudgetError> {
        let base = 0xffc0_0000;
        let mut flash = Flash {
            base,
            bytes: td_alloc::Buffer::filled(
                &td_alloc::Budget::with_reservation_limit(16384, 1)?,
                8192,
                0xff,
            )?,
            mode: Mode::Array,
            status: 0,
        };
        let mut read = [0xff];
        flash.access(base, &mut [0x50], true);
        flash.access(base, &mut [0x70], true);
        flash.access(base, &mut read, false);
        assert_eq!(read, [0]);
        for (addr, value) in [(base + 2, 0x73), (base + 4096, 0x40)] {
            flash.access(addr, &mut [0x10], true);
            flash.access(addr, &mut [value], true);
        }
        flash.access(base + 2, &mut [0x10], true);
        flash.access(base + 2, &mut [0xff], true);
        flash.access(base + 2, &mut read, false);
        assert_ne!(read[0] & 0x10, 0);
        flash.access(base + 2, &mut [0xff], true);
        flash.access(base + 2, &mut read, false);
        assert_eq!(read, [0x73]);
        flash.access(base + 2, &mut [0x20], true);
        flash.access(base + 2, &mut [0xd0], true);
        flash.access(base, &mut [0xff], true);
        assert!(flash
            .bytes
            .get(..4096)
            .is_some_and(|page| page.iter().all(|b| *b == 0xff)));
        assert_eq!(flash.bytes.get(4096), Some(&0x40));
        flash.access(base - 1, &mut [0x20], true);
        flash.access(base + 8192, &mut [0xd0], true);
        assert_eq!(flash.bytes.get(4096), Some(&0x40));
        Ok(())
    }

    #[test]
    fn installer_boot_order_describes_the_requested_medium() {
        for expected in [
            None,
            Some(PRIMARY_DISK),
            Some(SECONDARY_DISK),
            Some(OPTICAL),
            Some(NVME_PRIMARY),
            Some(NVME_SECONDARY),
            Some(AHCI_PRIMARY),
            Some(AHCI_SECONDARY),
            Some(USB),
            Some(SATA_OPTICAL),
        ] {
            let mut pc = Platform::new(2048 << 20, expected);
            let mut read = |selector: u16, bytes: &mut [u8]| {
                pc.port(0x510, &mut selector.to_le_bytes(), false);
                for byte in bytes {
                    pc.port(0x511, std::slice::from_mut(byte), true);
                }
            };
            let mut directory = [0; 68];
            read(0x19, &mut directory);
            let mut order = vec![0; expected.map_or(1, |entry| entry.path.len())];
            read(0x20, &mut order);
            if let Some(expected) = expected {
                assert_eq!(&directory[..4], &1u32.to_be_bytes());
                assert_eq!(&directory[4..8], &(order.len() as u32).to_be_bytes());
                assert_eq!(&directory[8..12], &[0, 0x20, 0, 0]);
                assert_eq!(&directory[12..22], b"bootorder\0");
                assert_eq!(order, expected.path);
            } else {
                assert!(directory.iter().chain(&order).all(|byte| *byte == 0));
            }
        }
    }

    #[test]
    fn firmware_can_discover_memory_and_reread_fw_cfg_items() {
        let mut pc = Platform::new(2048 << 20, None);
        assert_eq!(
            (pc.memory_cmos(0x34), pc.memory_cmos(0x35)),
            (Some(0), Some(0x7f))
        );
        assert_eq!(pc.memory_cmos(0x36), None);
        let large = Platform::new(crate::boot::HIGH_BASE + (1 << 30), None);
        assert_eq!(
            (large.memory_cmos(0x34), large.memory_cmos(0x35)),
            (Some(0), Some(0xbf))
        );
        assert_eq!(
            (
                large.memory_cmos(0x5b),
                large.memory_cmos(0x5c),
                large.memory_cmos(0x5d)
            ),
            (Some(0), Some(0x40), Some(0))
        );
        for (selector, expected) in [
            (0u16, b"QEMU\0".as_slice()),
            (5, &[1, 0, 0]),
            (0, b"QEMU"),
            (0x20, &[0]),
        ] {
            pc.port(0x510, &mut selector.to_le_bytes(), false);
            for &byte in expected {
                let mut value = [0xff];
                pc.port(0x511, &mut value, true);
                assert_eq!(value, [byte]);
            }
        }
    }
}
