//! Linux x86-64 amdgpu boundary for the fixed diagnostic (unsafe/td-gpu.md).
use super::{desktop, Chip, Device, Error, Image, Pass, Result, BASE, IB, PAGE, SLOT};
use std::mem::size_of_val;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};

#[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
compile_error!("td-gpu diagnostic requires Linux x86-64");

const SYS_MMAP: usize = 9;
const SYS_MUNMAP: usize = 11;
const SYS_IOCTL: usize = 16;
const SYS_PRCTL: usize = 157;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(super) enum Request {
    Version = 0xc040_6400,
    Close = 0x4008_6409,
    Create = 0xc020_6440,
    Offset = 0xc008_6441,
    Context = 0xc010_6442,
    Submit = 0xc018_6444,
    Info = 0x4020_6445,
    Va = 0x4040_6448,
    Wait = 0xc020_6449,
}

#[allow(unsafe_code)]
fn syscall(n: usize, args: [usize; 6]) -> isize {
    let [a, b, c, d, e, f] = args;
    let result: isize;
    // SAFETY: Linux x86-64 ABI. Typed callers keep all operands alive,
    // including nested CS pointers. The instruction can modify memory.
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") n as isize => result,
            in("rdi") a, in("rsi") b, in("rdx") c,
            in("r10") d, in("r8") e, in("r9") f,
            lateout("rcx") _, lateout("r11") _,
            options(nostack, preserves_flags),
        );
    }
    result
}

pub(super) fn watch_supervisor() -> Result<()> {
    use std::io::Write;
    // PR_SET_PDEATHSIG, SIGKILL. Catch a parent that already exited
    // by writing to the supervisor's private pipe after arming.
    if syscall(SYS_PRCTL, [1, 9, 0, 0, 0, 0]) != 0 {
        return Err(Error::Unsupported);
    }
    let mut pipe = std::io::stdout().lock();
    pipe.write_all(b"1\n")
        .and_then(|()| pipe.flush())
        .map_err(|_| Error::Unsupported)
}

fn ioctl<const N: usize>(card: BorrowedFd<'_>, op: Request, input: [u64; N]) -> Result<u64> {
    let size = (op as usize >> 16) & 0x3fff;
    if size != size_of_val(&input) {
        return Err(Error::Encoding);
    }
    let mut words;
    // Retry an interrupted query once. Never replay a mutation.
    let mut retry = matches!(op, Request::Wait | Request::Version | Request::Info)
        || (op == Request::Context && input.first() == Some(&4));
    loop {
        words = input;
        let rc = syscall(
            SYS_IOCTL,
            [
                card.as_raw_fd() as usize,
                op as usize,
                words.as_mut_ptr() as usize,
                0,
                0,
                0,
            ],
        );
        if rc == -4 && retry {
            retry = false;
            continue;
        }
        if rc != 0 {
            return Err(Error::System(op, (rc as i32).saturating_neg()));
        }
        break;
    }
    if op == Request::Version && words.get(2) != Some(&6) {
        return Err(Error::Unsupported);
    }
    words.first().copied().ok_or(Error::Encoding)
}

fn pair(low: u32, high: u32) -> u64 {
    u64::from(low) | (u64::from(high) << 32)
}
const COMPUTE: u32 = 1;

fn identify(info: [u32; 10]) -> Result<Chip> {
    let [_, _, _, _, align, length, rings, ip, _, _] = info;
    if rings & 1 == 0
        || align == 0
        || length == 0
        || !SLOT.is_multiple_of(u64::from(align))
        || !SLOT.is_multiple_of(u64::from(length))
    {
        return Err(Error::Unsupported);
    }
    Chip::from_gc(ip >> 16, (ip >> 8) & 255, ip & 255).ok_or(Error::Unsupported)
}

pub(super) fn probe(card: BorrowedFd<'_>) -> Result<Chip> {
    let meta = std::fs::metadata("/proc/self/fd/0").map_err(|_| Error::Unsupported)?;
    if card.as_raw_fd() != 0
        || !meta.file_type().is_char_device()
        || meta.rdev() >> 8 != 226
        || meta.rdev() & 255 >= 64
    {
        return Err(Error::Unsupported);
    }
    let mut name = [0u8; 16];
    ioctl(
        card,
        Request::Version,
        [
            0,
            0,
            name.len() as u64,
            name.as_mut_ptr() as u64,
            0,
            0,
            0,
            0,
        ],
    )?;
    if !name.starts_with(b"amdgpu") {
        return Err(Error::Unsupported);
    }
    let mut info = [0u32; 10];
    ioctl(
        card,
        Request::Info,
        [info.as_mut_ptr() as u64, pair(40, 2), u64::from(COMPUTE), 0],
    )?;
    identify(info)
}

const BYTES: usize = size_of::<Image>() + 4 * desktop::WORDS;
pub(super) const LENGTHS: &[u64] = &[
    PAGE,
    PAGE,
    PAGE,
    PAGE,
    desktop::INPUT_WORDS as u64 * 4,
    desktop::OUTPUT_WORDS as u64 * 4,
];
// Both the shader cores and the command processor perform execute fetches.
pub(super) const ACCESS: &[u32] = &[2 | 8, 2 | 8, 2, 2 | 4, 2, 2 | 4];
const _: () = assert!(LENGTHS.len() == ACCESS.len() && BYTES == 13_225_984);

pub(super) fn ib_descriptor(pass: Pass) -> [u64; 4] {
    [
        pair(0, 1 << 6),
        IB + pass.offset(),
        pair(pass.bytes() as u32, COMPUTE),
        0,
    ]
}

pub(super) struct Compute<'a> {
    card: BorrowedFd<'a>,
    ctx: u32,
    handle: u32,
    offset: usize,
}

impl<'a> Compute<'a> {
    pub(super) fn create(card: BorrowedFd<'a>) -> Result<Self> {
        let ctx = ioctl(card, Request::Context, [1, 0])? as u32;
        let handle = ioctl(card, Request::Create, [BYTES as u64, PAGE, 2, 1])? as u32;
        let offset = ioctl(card, Request::Offset, [u64::from(handle)])? as usize;
        if offset == 0 || !offset.is_multiple_of(PAGE as usize) {
            return Err(Error::Mapping);
        }
        let device = Self {
            card,
            ctx,
            handle,
            offset,
        };
        device.bind(true)?;
        Ok(device)
    }

    fn bind(&self, map: bool) -> Result<()> {
        let mut offset = 0;
        for (&flags, &length) in ACCESS.iter().zip(LENGTHS) {
            let op = if map { pair(1, flags) } else { pair(2, 0) };
            ioctl(
                self.card,
                Request::Va,
                [
                    u64::from(self.handle),
                    op,
                    BASE + offset,
                    offset,
                    length,
                    0,
                    0,
                    0,
                ],
            )?;
            offset += length;
        }
        Ok(())
    }

    #[allow(unsafe_code)]
    fn transfer(&self, transfer: Transfer<'_>) -> Result<()> {
        let prot = match transfer {
            Transfer::Upload(_) => 3,
            Transfer::Read(..) => 1,
        };
        let address = syscall(
            SYS_MMAP,
            [
                0,
                BYTES,
                prot,
                1,
                self.card.as_raw_fd() as usize,
                self.offset,
            ],
        );
        if address <= 0 {
            return Err(Error::Mapping);
        }
        let data = address as *mut u32;
        let mut result = Ok(());
        // SAFETY: the whole object is mapped, page aligned, with the
        // requested protections. Both loops stay within its word count.
        // The GPU is idle and no reference is formed into the mapping.
        unsafe {
            match transfer {
                Transfer::Upload(image) => {
                    let words = image
                        .as_flattened()
                        .iter()
                        .copied()
                        .chain((0..desktop::WORDS).map(desktop::initial));
                    for (i, word) in words.take(BYTES / 4).enumerate() {
                        data.wrapping_add(i).write_volatile(word);
                    }
                }
                Transfer::Read(image, pass) => {
                    let head = image.as_flattened_mut();
                    for i in 0..BYTES / 4 {
                        let actual = data.wrapping_add(i).read_volatile();
                        if let Some(word) = head.get_mut(i) {
                            *word = actual;
                        } else {
                            let expected = desktop::expected(i - head.len(), pass);
                            if actual != expected {
                                result = Err(Error::Mismatch {
                                    word: i,
                                    expected,
                                    actual,
                                });
                                break;
                            }
                        }
                    }
                }
            }
        }
        if syscall(SYS_MUNMAP, [address as usize, BYTES, 0, 0, 0, 0]) != 0 {
            return Err(Error::Mapping);
        }
        result
    }
}

enum Transfer<'a> {
    Upload(&'a Image),
    Read(&'a mut Image, Pass),
}

impl Device for Compute<'_> {
    fn state(&self) -> Result<()> {
        let flags = ioctl(self.card, Request::Context, [4, u64::from(self.ctx)])?;
        if flags != 0 {
            return Err(Error::Reset(flags));
        }
        Ok(())
    }

    fn upload(&self, image: &Image) -> Result<()> {
        self.transfer(Transfer::Upload(image))
    }
    fn read(&self, image: &mut Image, pass: Pass) -> Result<()> {
        self.transfer(Transfer::Read(image, pass))
    }

    fn submit(&self, pass: Pass) -> Result<u64> {
        // One resident object and one compute IB. EMIT_MEM_SYNC asks the
        // kernel to acquire memory before executing our command buffer.
        let entry = u64::from(self.handle);
        let list = [0, pair(1, 8), std::ptr::from_ref(&entry) as u64];
        let ib = ib_descriptor(pass);
        let handles = [pair(6, 6), list.as_ptr() as u64];
        let commands = [pair(1, 8), ib.as_ptr() as u64];
        let chunks = [handles.as_ptr() as u64, commands.as_ptr() as u64];
        let seq = ioctl(
            self.card,
            Request::Submit,
            [u64::from(self.ctx), 2, chunks.as_ptr() as u64],
        )?;
        if matches!(seq, 0 | u64::MAX) {
            return Err(Error::Fence);
        }
        Ok(seq)
    }

    fn done(&self, seq: u64) -> Result<bool> {
        match ioctl(
            self.card,
            Request::Wait,
            [seq, 0, u64::from(COMPUTE), pair(0, self.ctx)],
        )? {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(Error::Fence),
        }
    }

    // Only the successful path retires storage. A failed run cannot
    // submit again and leaves the bounded allocation on the DRM file.
    fn release(self) -> Result<()> {
        self.bind(false)?;
        ioctl(self.card, Request::Close, [u64::from(self.handle)])?;
        ioctl(self.card, Request::Context, [2, u64::from(self.ctx)])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_supported_compute_ring_and_discovery_ip() {
        let mut info = [11, 0, 0, 0, 32, 32, 1, 0x0b0001, 0, 0];
        assert_eq!(identify(info), Ok(Chip::Gfx1103));
        let [_, _, _, _, _, _, _, ip, _, _] = &mut info;
        *ip = 0x0b0501;

        assert_eq!(identify(info), Ok(Chip::Gfx1151));
        for (start, len, rings, ip) in [
            (0, 32, 1, 0x0b0001),
            (32, 512, 1, 0x0b0001),
            (32, 32, 2, 0x0b0001),
            (32, 32, 1, 0x0b0003),
        ] {
            assert_eq!(
                identify([11, 0, 0, 0, start, len, rings, ip, 0, 0]),
                Err(Error::Unsupported)
            );
        }
    }
}
