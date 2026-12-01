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

pub(super) fn load(code: &Path, vars: &Path) -> io::Result<Ram> {
    let (mut code, code_len) = input(code)?;
    let (mut vars, vars_len) = input(vars)?;
    let total = vars_len + code_len;
    if !matches!(total, 0x200000 | 0x400000) {
        return Err(invalid("expected a matching 2 or 4 MiB OVMF pair"));
    }
    let mut rom = Ram::new(total)?;
    let (template, executable) = rom
        .bytes()
        .split_at_mut_checked(vars_len)
        .ok_or_else(|| invalid("OVMF image layout"))?;
    vars.read_exact(template)?;
    code.read_exact(executable)?;
    Ok(rom)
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

pub(super) struct Platform {
    start: Instant,
    extended: [u8; 2],
    selector: u16,
    cursor: usize,
}
impl Platform {
    pub(super) fn new(ram_bytes: usize) -> Self {
        Self {
            start: Instant::now(),
            extended: ((ram_bytes.saturating_sub(16 << 20) >> 16) as u16).to_le_bytes(),
            selector: 0,
            cursor: 0,
        }
    }
    pub(super) fn memory_cmos(&self, index: u8) -> Option<u8> {
        self.extended
            .get(usize::from(index.checked_sub(0x34)?))
            .copied()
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
        let mut rom = load(&code, &vars)?;
        assert_eq!(rom.bytes().get(..4), Some(b"vars".as_slice()));
        assert_eq!(rom.bytes().get(4096..4100), Some(b"code".as_slice()));
        assert_eq!(
            rom.bytes().get((2 << 20) - 16..(2 << 20) - 11),
            Some(b"reset".as_slice())
        );
        v.set_len(8192)?;
        assert!(load(&code, &vars).is_err());
        v.set_len(1)?;
        assert!(load(&code, &vars).is_err());
        Ok(())
    }

    #[test]
    fn firmware_can_discover_memory_and_reread_fw_cfg_items() {
        let mut pc = Platform::new(2048 << 20);
        assert_eq!(
            (pc.memory_cmos(0x34), pc.memory_cmos(0x35)),
            (Some(0), Some(0x7f))
        );
        assert_eq!(pc.memory_cmos(0x36), None);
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
