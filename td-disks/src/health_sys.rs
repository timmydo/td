//! The two requests that ask a disk for its health, each with fixed
//! contents (unsafe/td-disks.md).

use std::fs::File;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};
use td_disks::health::{Ask, Ata, Reply, PAGE, PATIENCE, SENSE};

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("td-disks requires Linux x86-64");

const IOCTL: usize = 16;
const NVME_IOCTL_ADMIN_CMD: usize = 0xc048_4e41;
const SG_IO: usize = 0x2285;

const TIMEOUT_MS: u32 = PATIENCE as u32 * 1000;

const NVME_GET_LOG_PAGE: u8 = 0x02;
const NVME_ALL_NAMESPACES: u32 = u32::MAX;
/// Log 2, SMART / Health Information, in its 128 dwords less one.
const NVME_HEALTH_LOG: u32 = 0x02 | 127 << 16;

const SG_NONE: i32 = -1;
const SG_FROM_DISK: i32 = -3;

/// `struct nvme_passthru_cmd`.
#[repr(C)]
#[derive(Default)]
struct NvmeCommand {
    opcode: u8,
    flags: u8,
    reserved: u16,
    namespace: u32,
    dwords_2_3: [u32; 2],
    metadata: u64,
    address: u64,
    metadata_length: u32,
    length: u32,
    dwords_10_15: [u32; 6],
    timeout_ms: u32,
    result: u32,
}
const _: () = assert!(size_of::<NvmeCommand>() == 72);
const _: () = assert!(offset_of!(NvmeCommand, address) == 24);
const _: () = assert!(offset_of!(NvmeCommand, dwords_10_15) == 40);

/// `struct sg_io_hdr`.
#[repr(C)]
struct SgIo {
    interface: i32,
    direction: i32,
    command_length: u8,
    sense_length: u8,
    vectors: u16,
    length: u32,
    data: usize,
    command: usize,
    sense: usize,
    timeout_ms: u32,
    flags: u32,
    pack: i32,
    user: usize,
    status: u8,
    masked_status: u8,
    message_status: u8,
    sense_written: u8,
    host_status: u16,
    driver_status: u16,
    residual: i32,
    duration: u32,
    info: u32,
}
const _: () = assert!(size_of::<SgIo>() == 88);
const _: () = assert!(offset_of!(SgIo, data) == 16);
const _: () = assert!(offset_of!(SgIo, timeout_ms) == 40);
const _: () = assert!(offset_of!(SgIo, status) == 64);
const _: () = assert!(offset_of!(SgIo, host_status) == 68);

/// Aligned as every disk's DMA wants it.
#[repr(C, align(512))]
struct Page([u8; PAGE]);

#[allow(unsafe_code)]
fn syscall3(number: usize, first: usize, second: usize, third: usize) -> io::Result<usize> {
    let result: isize;
    unsafe {
        std::arch::asm!(
            "syscall",
            inlateout("rax") number => result,
            in("rdi") first,
            in("rsi") second,
            in("rdx") third,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    if result < 0 {
        Err(io::Error::from_raw_os_error((-result) as i32))
    } else {
        Ok(result as usize)
    }
}

/// Whether a request that gave nothing took all of the kernel's patience,
/// but for a second in which its clock may differ. This clock stands still
/// while the computer is suspended, and so does the kernel's.
pub(crate) fn gave_up(took: Duration) -> bool {
    took + Duration::from_secs(1) >= Duration::from_secs(PATIENCE)
}

fn failed(asked: Instant, error: io::Error) -> io::Error {
    if gave_up(asked.elapsed()) {
        return io::ErrorKind::TimedOut.into();
    }
    error
}

/// Whether a request came back with what was asked of the disk: its data, or
/// else its registers. The kernel marks those of a command that ended well
/// as "recovered error, ATA pass through information available". After a
/// timeout it writes sense bytes as well, with another key.
pub(crate) fn answered(data: Option<bool>, sense: &[u8]) -> bool {
    let byte = |at: usize| sense.get(at).copied().unwrap_or_default();
    data.unwrap_or_else(|| match byte(0) & 0x7f {
        0x72 | 0x73 => (byte(1) & 0xf, byte(2), byte(3)) == (1, 0, 0x1d),
        0x70 | 0x71 => (byte(2) & 0xf, byte(12), byte(13)) == (1, 0, 0x1d),
        _ => false,
    })
}

/// The SAT ATA PASS-THROUGH (16) command block for `what`: a command without
/// data that asks for the registers, or one sector by PIO from the disk.
pub(crate) fn command_block(what: Ata) -> [u8; 16] {
    const PASS: u8 = 0x85;
    const NO_DATA: u8 = 3 << 1;
    const REGISTERS: u8 = 0x20;
    const PIO_IN: u8 = 4 << 1;
    const ONE_SECTOR_IN: u8 = 0x0e;
    const SMART: u8 = 0xb0;
    match what {
        Ata::Power => [
            PASS, NO_DATA, REGISTERS, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xe5, 0,
        ],
        Ata::Status => [
            PASS, NO_DATA, REGISTERS, 0, 0xda, 0, 0, 0, 0, 0, 0x4f, 0, 0xc2, 0, SMART, 0,
        ],
        Ata::Data => [
            PASS,
            PIO_IN,
            ONE_SECTOR_IN,
            0,
            0xd0,
            0,
            1,
            0,
            0,
            0,
            0x4f,
            0,
            0xc2,
            0,
            SMART,
            0,
        ],
    }
}

/// An open disk, which is only ever asked.
pub struct Disk(pub File);

impl Ask for Disk {
    fn nvme(&self) -> io::Result<[u8; PAGE]> {
        let mut page = Page([0; PAGE]);
        let mut command = NvmeCommand {
            opcode: NVME_GET_LOG_PAGE,
            namespace: NVME_ALL_NAMESPACES,
            address: page.0.as_mut_ptr() as u64,
            length: PAGE as u32,
            dwords_10_15: [NVME_HEALTH_LOG, 0, 0, 0, 0, 0],
            timeout_ms: TIMEOUT_MS,
            ..NvmeCommand::default()
        };
        let asked = Instant::now();
        let status = syscall3(
            IOCTL,
            self.0.as_raw_fd() as usize,
            NVME_IOCTL_ADMIN_CMD,
            &raw mut command as usize,
        )
        .map_err(|error| failed(asked, error))?;
        if status != 0 {
            let error = io::Error::other("the disk refused its health log");
            return Err(failed(asked, error));
        }
        Ok(page.0)
    }

    fn ata(&self, what: Ata) -> io::Result<Reply> {
        let block = command_block(what);
        let mut sense = [0; SENSE];
        let mut page = Page([0; PAGE]);
        let data = what == Ata::Data;
        let mut request = SgIo {
            interface: i32::from(b'S'),
            direction: if data { SG_FROM_DISK } else { SG_NONE },
            command_length: block.len() as u8,
            sense_length: SENSE as u8,
            vectors: 0,
            length: if data { PAGE as u32 } else { 0 },
            data: if data {
                page.0.as_mut_ptr() as usize
            } else {
                0
            },
            command: block.as_ptr() as usize,
            sense: sense.as_mut_ptr() as usize,
            timeout_ms: TIMEOUT_MS,
            flags: 0,
            pack: 0,
            user: 0,
            status: 0,
            masked_status: 0,
            message_status: 0,
            sense_written: 0,
            host_status: 0,
            driver_status: 0,
            residual: 0,
            duration: 0,
            info: 0,
        };
        let asked = Instant::now();
        syscall3(
            IOCTL,
            self.0.as_raw_fd() as usize,
            SG_IO,
            &raw mut request as usize,
        )
        .map_err(|error| failed(asked, error))?;
        let whole =
            data && request.host_status == 0 && request.status == 0 && request.residual == 0;
        let sensed = usize::from(request.sense_written);
        let written = sense.get(..sensed).unwrap_or_default();
        let answered = request.host_status == 0 && answered(data.then_some(whole), written);
        if !answered && gave_up(asked.elapsed()) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if request.host_status != 0 {
            return Err(io::Error::other("the disk's adapter gave up on it"));
        }
        Ok(Reply {
            sense,
            sensed,
            data: whole.then_some(page.0),
        })
    }
}
