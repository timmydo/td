//! Static ELF32 fixture with one executable load segment.
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

pub(super) fn write_probe(path: &Path) -> io::Result<()> {
    const BASE: u32 = 0x0804_8000;
    const EHDR: u16 = 52;
    const PHDR: u16 = 32;
    const ENTRY: u32 = (EHDR + PHDR) as u32;
    const CODE: &[u8] = &[
        0xb8, 20, 0, 0, 0, 0xcd, 0x80, // getpid
        0x31, 0xdb, 0x85, 0xc0, 0x0f, 0x9e, 0xc3, // ebx = (eax <= 0)
        0xb8, 1, 0, 0, 0, 0xcd, 0x80, // exit(ebx)
    ];
    let size = ENTRY + CODE.len() as u32;
    let mut elf = Vec::from(*b"\x7fELF\x01\x01\x01\0\0\0\0\0\0\0\0\0");
    for field in [2_u16, 3] {
        // ET_EXEC, EM_386
        elf.extend(field.to_le_bytes());
    }
    for field in [1, BASE + ENTRY, u32::from(EHDR), 0, 0] {
        elf.extend(field.to_le_bytes());
    }
    for field in [EHDR, PHDR, 1, 0, 0, 0] {
        elf.extend(field.to_le_bytes());
    }
    // PT_LOAD with offset zero, PF_R | PF_X, aligned to one page.
    for field in [1, 0, BASE, BASE, size, size, 5, 4096] {
        elf.extend(field.to_le_bytes());
    }
    elf.extend(CODE);
    fs::write(path, elf)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}
