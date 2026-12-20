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
        config[0x41] = (crate::acpi::PM_BASE >> 8) as u8;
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
const RSDP_ITEM: u16 = 0x21;
const TABLES_ITEM: u16 = 0x22;
const LOADER_ITEM: u16 = 0x23;
const DIRECTORY_ENTRY: usize = 64;
const DIRECTORY_LEN: usize = 4 + 4 * DIRECTORY_ENTRY;

#[derive(Debug, Eq, PartialEq)]
pub(super) struct BootOrder {
    path: &'static [u8],
}

impl BootOrder {
    const fn new(path: &'static [u8]) -> Self {
        Self { path }
    }
}

pub(super) struct Platform {
    start: Instant,
    boot_order: Option<&'static BootOrder>,
    acpi: crate::acpi::Tables,
    cpus: [u8; 2],
    directory: [u8; DIRECTORY_LEN],
    directory_len: usize,
    extended: [u8; 2],
    above_4g: [u8; 4],
    selector: u16,
    cursor: usize,
    /// PM1 status, enable and control registers.
    pm1: [u8; 6],
    powered_off: bool,
    /// A latched power button press, PM1 status bit 8.
    pressed: bool,
    /// The SCI level last driven.
    sci: bool,
    suspending: bool,
    woken: bool,
    tpm: Option<crate::tis::Tis<crate::tpm::Device>>,
}
impl Platform {
    pub(super) fn new(
        address_end: usize,
        boot_order: Option<&'static BootOrder>,
        tpm: Option<crate::tpm::Device>,
        control: bool,
        cpus: u8,
    ) -> io::Result<Self> {
        let low_end = address_end.min(crate::boot::LOW_LIMIT);
        // main places the same tables for a direct boot; keep the inputs equal.
        let acpi = crate::acpi::Tables::new(low_end, tpm.is_some(), control, cpus)
            .ok_or_else(|| invalid("ACPI tables exceed their storage"))?;
        let files = [
            (
                ORDER_ITEM,
                &b"bootorder"[..],
                boot_order.map(|order| order.path),
            ),
            (RSDP_ITEM, crate::acpi::RSDP_FILE, Some(acpi.rsdp())),
            (TABLES_ITEM, crate::acpi::TABLES_FILE, Some(acpi.tables())),
            (LOADER_ITEM, crate::acpi::LOADER_FILE, Some(acpi.loader())),
        ];
        // fw_cfg uses a big-endian count, size and selector and a padded name.
        let mut directory = [0; DIRECTORY_LEN];
        let mut count = 0usize;
        for (selector, name, data) in files {
            let Some(data) = data else { continue };
            let size = u32::try_from(data.len()).map_err(|_| invalid("fw_cfg file size"))?;
            let start = 4 + count * DIRECTORY_ENTRY;
            let entry = directory
                .get_mut(start..start + DIRECTORY_ENTRY)
                .ok_or_else(|| invalid("fw_cfg directory is full"))?;
            let (head, padded) = entry.split_at_mut(8);
            let (size_field, selector_field) = head.split_at_mut(4);
            size_field.copy_from_slice(&size.to_be_bytes());
            selector_field
                .get_mut(..2)
                .ok_or_else(|| invalid("fw_cfg directory entry"))?
                .copy_from_slice(&selector.to_be_bytes());
            // The name keeps at least one terminating zero.
            padded
                .get_mut(..name.len())
                .filter(|field| field.len() < DIRECTORY_ENTRY - 8)
                .ok_or_else(|| invalid("fw_cfg file name"))?
                .copy_from_slice(name);
            count += 1;
        }
        let (count_field, _) = directory.split_at_mut(4);
        count_field.copy_from_slice(&(count as u32).to_be_bytes());
        Ok(Self {
            start: Instant::now(),
            boot_order,
            acpi,
            cpus: [cpus, 0],
            directory,
            directory_len: 4 + count * DIRECTORY_ENTRY,
            extended: ((low_end.saturating_sub(16 << 20) >> 16) as u16).to_le_bytes(),
            above_4g: ((address_end.saturating_sub(crate::boot::HIGH_BASE) >> 16) as u32)
                .to_le_bytes(),
            selector: 0,
            cursor: 0,
            pm1: [0; 6],
            powered_off: false,
            pressed: false,
            sci: false,
            suspending: false,
            woken: false,
            tpm: tpm.map(crate::tis::Tis::new),
        })
    }

    /// The TPM's locality windows, when the machine has one.
    pub(super) fn mmio(&mut self, addr: u64, data: &mut [u8], write: bool) -> io::Result<()> {
        match &mut self.tpm {
            Some(tpm) => tpm.access(addr, data, write),
            None => Ok(()),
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
                    0 => b"QEMU",          // fw_cfg signature
                    1 => &[1, 0, 0, 0],    // read-only PIO interface
                    5 | 0xf => &self.cpus, // boot CPUs and maximum CPUs
                    0x19 => self.directory.get(..self.directory_len).unwrap_or_default(),
                    ORDER_ITEM => self.boot_order.map_or(&[][..], |entry| entry.path),
                    RSDP_ITEM => self.acpi.rsdp(),
                    TABLES_ITEM => self.acpi.tables(),
                    LOADER_ITEM => self.acpi.loader(),
                    _ => &[],
                };
                *value = item.get(self.cursor).copied().unwrap_or(0);
                self.cursor = self.cursor.saturating_add(1);
            }
            (crate::acpi::PM_TIMER, bytes @ [_, _, _, _], true) => {
                let ticks = (self.start.elapsed().as_nanos() * 3_579_545 / 1_000_000_000) as u32;
                bytes.copy_from_slice(&(ticks & 0xff_ffff).to_le_bytes());
            }
            (base @ crate::acpi::PM_BASE..crate::acpi::PM_TIMER, word, read) => {
                let first = usize::from(base - crate::acpi::PM_BASE);
                for (index, byte) in word.iter_mut().enumerate() {
                    self.pm1_access(first + index, byte, read);
                }
            }
            _ => {}
        }
    }

    /// No PM1 event latches but the wake status a resume sets and a power
    /// button press, and with no SMI command port the platform is always in
    /// ACPI mode: SCI_EN reads set.
    fn pm1_access(&mut self, index: usize, byte: &mut u8, read: bool) {
        let Some(register) = self.pm1.get_mut(index) else {
            if read {
                *byte = 0xff;
            }
            return;
        };
        match (index, read) {
            (0, true) => *byte = 0,
            (1, true) => {
                *byte = (u8::from(self.woken) * WAK_STS) | (u8::from(self.pressed) * PWRBTN)
            }
            (4, true) => *byte = *register | 1,
            (_, true) => *byte = *register,
            (0, false) => {}
            // WAK_STS and PWRBTN_STS clear when written with one.
            (1, false) => {
                self.woken &= *byte & WAK_STS == 0;
                self.pressed &= *byte & PWRBTN == 0;
            }
            // GBL_RLS is write-only.
            (4, false) => *register = *byte & !0x04,
            // SLP_EN is write-only. SLP_TYP 0, the DSDT's S5, powers the
            // machine off; SLP_TYP 1, a direct boot's S3, suspends it.
            (5, false) => {
                *register = *byte & !0x20;
                match *byte & 0x3c {
                    0x20 => self.powered_off = true,
                    0x24 if self.acpi.sleep => self.suspending = true,
                    _ => {}
                }
            }
            (_, false) => *register = *byte,
        }
    }

    /// Whether the guest entered S5 through PM1 control.
    pub(super) fn powered_off(&self) -> bool {
        self.powered_off
    }

    /// Whether the guest just entered S3; asking clears it.
    pub(super) fn take_suspend(&mut self) -> bool {
        std::mem::take(&mut self.suspending)
    }

    /// The machine resumed from S3: PM1 status reports the wake.
    pub(super) fn resumed(&mut self) {
        self.woken = true;
    }

    /// Whether the guest has a fixed power button the control socket can
    /// press.
    pub(super) fn has_power_button(&self) -> bool {
        self.acpi.power_button
    }

    /// Latches a press: the guest reads PWRBTN_STS and, while it enables
    /// the button, sees an SCI until it clears that status.
    pub(super) fn press_power_button(&mut self) {
        self.pressed |= self.acpi.power_button;
    }

    /// The SCI level when it differs from the one last driven. Only the
    /// power button raises it.
    pub(super) fn sci_change(&mut self) -> Option<bool> {
        let enabled = self.pm1.get(3).is_some_and(|enable| enable & PWRBTN != 0);
        let level = self.pressed && enabled;
        (level != self.sci).then(|| {
            self.sci = level;
            level
        })
    }
}

/// PM1 status and enable bit 8, the fixed power button, in each register's
/// high byte.
const PWRBTN: u8 = 0x01;

/// PM1 status bit 15, in the register's high byte.
const WAK_STS: u8 = 0x80;

/// The wake a suspended machine waits for, shared between the vCPU
/// thread and the control socket. A wake that arrives while the machine
/// still runs is kept for its next suspend, so a caller that waits for a
/// marker the guest prints before its final port write and then wakes it
/// cannot lose that race; the monitor's own `suspended to RAM` line
/// already follows that write. A monitor runs one machine, so the state
/// is one static.
pub(super) struct Power {
    state: std::sync::Mutex<Wake>,
    changed: std::sync::Condvar,
    // Keep the uncontended KVM entry path free of mutex operations.
    disk_paused: std::sync::atomic::AtomicBool,
}

pub(super) static POWER: Power = Power::new();

#[derive(PartialEq, Eq)]
enum Phase {
    Running,
    Suspended,
    Resuming,
}

#[derive(PartialEq, Eq)]
enum DiskPhase {
    Ready,
    Full,
    Retrying,
    Stopping,
}

struct Wake {
    phase: Phase,
    disk: DiskPhase,
    pending: bool,
    /// A power button press the button worker has not yet latched.
    button: bool,
    /// The machine is ending: the button worker returns.
    ended: bool,
}

impl Power {
    pub(super) const fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(Wake {
                phase: Phase::Running,
                disk: DiskPhase::Ready,
                pending: false,
                button: false,
                ended: false,
            }),
            changed: std::sync::Condvar::new(),
            disk_paused: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Only the storage worker calls this, outside the bus lock. Never
    /// retry sync errors: a later sync cannot restore lost writeback.
    /// The inner result belongs to the disk. A lock error ends the worker.
    pub(super) fn disk_write(
        &self,
        mut write: impl FnMut() -> io::Result<()>,
    ) -> io::Result<io::Result<()>> {
        use std::sync::atomic::Ordering;
        let poisoned = |_| invalid("power state poisoned");
        let mut result = write();
        while matches!(&result, Err(e) if matches!(e.kind(), io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded))
        {
            let mut state = self.state.lock().map_err(poisoned)?;
            if state.disk == DiskPhase::Stopping {
                return Ok(result);
            }
            self.disk_paused.store(true, Ordering::Release);
            state.disk = DiskPhase::Full;
            while state.disk == DiskPhase::Full {
                state = self.changed.wait(state).map_err(poisoned)?;
            }
            if state.disk == DiskPhase::Stopping {
                return Ok(result);
            }
            drop(state);
            result = write();
        }
        Ok(result)
    }

    /// A retry can fill the host again in a later chunk or descriptor.
    pub(super) fn finish_disk_request(&self) -> io::Result<()> {
        use std::sync::atomic::Ordering;
        if self.disk_paused.load(Ordering::Acquire) {
            let poisoned = |_| invalid("power state poisoned");
            let mut state = self.state.lock().map_err(poisoned)?;
            if state.disk == DiskPhase::Retrying {
                state.disk = DiskPhase::Ready;
                self.disk_paused.store(false, Ordering::Release);
                self.changed.notify_all();
            }
        }
        Ok(())
    }

    /// Park at the next entry boundary, without holding any device locks.
    pub(super) fn before_entry(&self) -> io::Result<()> {
        if self.disk_paused.load(std::sync::atomic::Ordering::Acquire) {
            let poisoned = |_| invalid("power state poisoned");
            let mut state = self.state.lock().map_err(poisoned)?;
            while matches!(state.disk, DiskPhase::Full | DiskPhase::Retrying) {
                state = self.changed.wait(state).map_err(poisoned)?;
            }
        }
        Ok(())
    }

    pub(super) fn stop_storage(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.disk = DiskPhase::Stopping;
        self.changed.notify_all();
    }

    /// Publish the transition before the host can see the suspend line.
    pub(super) fn suspend(&self) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| invalid("power state poisoned"))?;
        state.phase = if std::mem::take(&mut state.pending) {
            Phase::Resuming
        } else {
            Phase::Suspended
        };
        Ok(())
    }

    pub(super) fn wait_for_wake(&self) -> io::Result<()> {
        let poisoned = |_| invalid("power state poisoned");
        let mut state = self.state.lock().map_err(poisoned)?;
        while state.phase == Phase::Suspended {
            state = self.changed.wait(state).map_err(poisoned)?;
        }
        Ok(())
    }

    pub(super) fn resumed(&self) -> io::Result<()> {
        self.state
            .lock()
            .map_err(|_| invalid("power state poisoned"))?
            .phase = Phase::Running;
        Ok(())
    }

    /// The control socket's press, which the button worker latches into
    /// PM1. Presses before it takes one are one press.
    pub(super) fn press_button(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.button = true;
            self.changed.notify_all();
        }
    }

    /// Waits for a press, leaving it pending, or returns false once the
    /// machine ends.
    pub(super) fn wait_for_button(&self) -> io::Result<bool> {
        let poisoned = |_| invalid("power state poisoned");
        let mut state = self.state.lock().map_err(poisoned)?;
        while !state.button && !state.ended {
            state = self.changed.wait(state).map_err(poisoned)?;
        }
        Ok(!state.ended)
    }

    /// Takes the pending press while the machine runs. The worker calls it
    /// under the platform lock, so a press it has not latched stays one.
    pub(super) fn take_button(&self) -> io::Result<bool> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| invalid("power state poisoned"))?;
        Ok(!state.ended && std::mem::take(&mut state.button))
    }

    pub(super) fn stop_button(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.ended = true;
        self.changed.notify_all();
    }

    /// Only the integration oracle's wake can precede SLP_EN. A manager
    /// resume of a running VM must not change its next suspend.
    pub(super) fn wake(&self) {
        if let Ok(mut state) = self.state.lock() {
            if state.phase == Phase::Suspended {
                state.phase = Phase::Resuming;
                self.changed.notify_all();
            } else {
                state.pending = true;
            }
        }
    }

    pub(super) fn status(&self, resume: bool) -> Option<&'static [u8]> {
        let mut state = self.state.lock().ok()?;
        // An outstanding disk write takes precedence over a concurrent
        // S3 transition. Only a second resume can release the latter.
        if resume && state.disk == DiskPhase::Full {
            state.disk = DiskPhase::Retrying;
            self.changed.notify_all();
        }
        match state.disk {
            DiskPhase::Full => return Some(b"nospace"),
            DiskPhase::Retrying => return Some(b"resuming"),
            DiskPhase::Stopping => return None,
            DiskPhase::Ready => (),
        }
        if resume && state.phase == Phase::Suspended {
            state.phase = Phase::Resuming;
            self.changed.notify_all();
        }
        Some(match state.phase {
            Phase::Running => b"running",
            Phase::Suspended => b"suspended",
            Phase::Resuming => b"resuming",
        })
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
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
            let mut pc = Platform::new(2048 << 20, expected, None, false, 1).unwrap();
            let files = directory(&mut pc);
            let names: Vec<_> = files.iter().map(|(_, _, name)| name.as_str()).collect();
            let acpi = ["etc/acpi/rsdp", "etc/acpi/tables", "etc/table-loader"];
            let mut order = vec![0; expected.map_or(1, |entry| entry.path.len())];
            read(&mut pc, 0x20, &mut order);
            if let Some(expected) = expected {
                assert_eq!(names, [&["bootorder"][..], &acpi].concat());
                assert_eq!(files[0], (order.len() as u32, 0x20, "bootorder".into()));
                assert_eq!(order, expected.path);
            } else {
                assert_eq!(names, acpi);
                assert_eq!(order, [0]);
            }
        }
    }

    fn read(pc: &mut Platform, selector: u16, bytes: &mut [u8]) {
        pc.port(0x510, &mut selector.to_le_bytes(), false);
        for byte in bytes {
            pc.port(0x511, std::slice::from_mut(byte), true);
        }
    }

    /// Each file's size, selector and name, as firmware reads them.
    fn directory(pc: &mut Platform) -> Vec<(u32, u16, String)> {
        let mut count = [0; 4];
        read(pc, 0x19, &mut count);
        let count = u32::from_be_bytes(count) as usize;
        let mut entries = vec![0; 4 + count * 64];
        read(pc, 0x19, &mut entries);
        entries[4..]
            .as_chunks::<64>()
            .0
            .iter()
            .map(|entry| {
                let name = &entry[8..];
                let end = name.iter().position(|byte| *byte == 0).unwrap();
                (
                    u32::from_be_bytes(entry[..4].try_into().unwrap()),
                    u16::from_be_bytes([entry[4], entry[5]]),
                    String::from_utf8(name[..end].to_vec()).unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn boot_and_maximum_cpu_counts_match() {
        for count in [1, 3, 8, crate::MAX_CPUS] {
            let mut pc = Platform::new(2048 << 20, None, None, false, count).unwrap();
            for selector in [5, 0xf] {
                let mut bytes = [0xff; 2];
                read(&mut pc, selector, &mut bytes);
                assert_eq!(bytes, [count, 0]);
            }
        }
    }

    #[test]
    fn acpi_files_read_back_whole_through_their_selectors() {
        let mut pc = Platform::new(2048 << 20, None, None, false, 1).unwrap();
        let expected = [
            pc.acpi.rsdp().to_vec(),
            pc.acpi.tables().to_vec(),
            pc.acpi.loader().to_vec(),
        ];
        let files = directory(&mut pc);
        for ((size, selector, _), expected) in files.into_iter().zip(expected) {
            let mut bytes = vec![0xff; size as usize + 1];
            read(&mut pc, selector, &mut bytes);
            assert_eq!(bytes[..size as usize], expected);
            assert_eq!(bytes[size as usize], 0);
        }
    }

    #[test]
    fn a_direct_boot_suspends_on_s3_and_reports_its_wake_once() {
        // S3 exists only where the monitor resumes the guest itself.
        let mut firmware = Platform::new(2048 << 20, None, None, false, 1).unwrap();
        firmware.port(0xb005, &mut [0x24], false);
        assert!(!firmware.take_suspend() && !firmware.powered_off());
        let mut smp = Platform::new(2048 << 20, None, None, true, 4).unwrap();
        smp.port(0xb005, &mut [0x24], false);
        assert!(!smp.take_suspend() && !smp.powered_off());
        smp.port(0xb005, &mut [0x20], false);
        assert!(smp.powered_off());
        let mut direct = Platform::new(2048 << 20, None, None, true, 1).unwrap();
        direct.port(0xb004, &mut [0x01, 0x24], false);
        assert!(direct.take_suspend());
        assert!(!direct.take_suspend() && !direct.powered_off());
        let mut status = [0xff; 2];
        direct.port(0xb000, &mut status, true);
        assert_eq!(status, [0, 0]);
        direct.resumed();
        direct.port(0xb000, &mut status, true);
        assert_eq!(status, [0, WAK_STS]);
        // Writing zero leaves the wake status; writing one clears it.
        direct.port(0xb001, &mut [0x7f], false);
        direct.port(0xb000, &mut status, true);
        assert_eq!(status, [0, WAK_STS]);
        direct.port(0xb001, &mut [WAK_STS], false);
        direct.port(0xb000, &mut status, true);
        assert_eq!(status, [0, 0]);
        // S5 still powers a direct boot off.
        direct.port(0xb005, &mut [0x20], false);
        assert!(direct.powered_off());
    }

    struct StopWrites<'a>(&'a Power);

    impl Drop for StopWrites<'_> {
        fn drop(&mut self) {
            self.0.stop_storage();
        }
    }

    fn wait_full(power: &Power) {
        let until = Instant::now() + std::time::Duration::from_secs(5);
        while power.status(false) != Some(b"nospace".as_slice()) {
            assert!(Instant::now() < until, "write never paused");
            std::thread::yield_now();
        }
    }

    #[test]
    fn full_disk_waits_for_each_retry_without_consuming_an_s3_wake() -> io::Result<()> {
        use std::io::ErrorKind;
        let power = Power::new();
        assert_eq!(power.status(true), Some(b"running".as_slice()));
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                let mut attempts = 0;
                power.disk_write(|| {
                    attempts += 1;
                    match attempts {
                        1 => Err(ErrorKind::StorageFull.into()),
                        2 => Err(ErrorKind::QuotaExceeded.into()),
                        _ => Ok(()),
                    }
                })??;
                let between = power.status(false);
                let mut full = true;
                power.disk_write(|| {
                    if std::mem::take(&mut full) {
                        Err(ErrorKind::StorageFull.into())
                    } else {
                        Ok(())
                    }
                })??;
                power.finish_disk_request()?;
                Ok::<_, io::Error>((attempts, between))
            });
            let _stop = StopWrites(&power);
            wait_full(&power);
            let cpu = scope.spawn(|| power.before_entry());
            power.suspend()?;
            assert_eq!(power.status(false), Some(b"nospace".as_slice()));
            assert_eq!(power.status(true), Some(b"resuming".as_slice()));
            wait_full(&power);
            assert!(!cpu.is_finished());
            assert_eq!(power.status(true), Some(b"resuming".as_slice()));
            wait_full(&power);
            assert_eq!(power.status(true), Some(b"resuming".as_slice()));
            assert_eq!(writer.join().unwrap()?, (3, Some(b"resuming".as_slice())));
            cpu.join().unwrap()?;
            assert_eq!(power.status(false), Some(b"suspended".as_slice()));
            assert_eq!(power.status(true), Some(b"resuming".as_slice()));
            power.wait_for_wake()?;
            power.resumed()?;
            assert_eq!(power.status(false), Some(b"running".as_slice()));
            Ok(())
        })
    }

    #[test]
    fn failed_retry_releases_cpus_and_shutdown_cancels_a_pending_write() {
        use std::io::ErrorKind;
        for shutdown in [false, true] {
            let power = Power::new();
            std::thread::scope(|scope| {
                let writer = scope.spawn(|| {
                    let mut error = ErrorKind::StorageFull;
                    let outcome = power.disk_write(|| {
                        Err(std::mem::replace(&mut error, ErrorKind::Other).into())
                    })?;
                    power.finish_disk_request()?;
                    outcome
                });
                let _stop = StopWrites(&power);
                wait_full(&power);
                let cpu = scope.spawn(|| power.before_entry());
                power.wake();
                assert_eq!(power.status(false), Some(b"nospace".as_slice()));
                if shutdown {
                    power.stop_storage();
                } else {
                    assert_eq!(power.status(true), Some(b"resuming".as_slice()));
                }
                let error = writer.join().unwrap().unwrap_err();
                cpu.join().unwrap().unwrap();
                if shutdown {
                    assert_eq!(error.kind(), ErrorKind::StorageFull);
                    assert_eq!(power.status(false), None);
                    assert!(power
                        .disk_write(|| Err(ErrorKind::StorageFull.into()))
                        .unwrap()
                        .is_err());
                } else {
                    assert_eq!(error.kind(), ErrorKind::Other);
                    assert_eq!(power.status(false), Some(b"running".as_slice()));
                    power.suspend().unwrap();
                    assert_eq!(power.status(false), Some(b"resuming".as_slice()));
                }
            });
        }
    }

    fn suspended(power: &Power) -> bool {
        power
            .state
            .lock()
            .is_ok_and(|state| state.phase == Phase::Suspended)
    }

    #[test]
    fn a_suspended_machine_waits_for_its_wake() {
        let power = Power::new();
        assert!(!suspended(&power));
        // A wake before the suspend is kept for it, once.
        power.wake();
        power.suspend().unwrap();
        power.wait_for_wake().unwrap();
        power.resumed().unwrap();
        assert!(!suspended(&power));
        std::thread::scope(|scope| {
            power.suspend().unwrap();
            let sleeper = scope.spawn(|| power.wait_for_wake());
            assert!(!sleeper.is_finished());
            let status = power.status(false);
            let ack = power.status(true);
            assert_eq!(status, Some(&b"suspended"[..]));
            assert_eq!(ack, Some(&b"resuming"[..]));
            assert_eq!(power.status(true), ack);
            sleeper.join().unwrap().unwrap();
        });
        assert!(!suspended(&power));
        power.resumed().unwrap();
        assert_eq!(power.status(true), Some(&b"running"[..]));
        assert_eq!(power.status(false), Some(&b"running"[..]));
        assert!(!power.state.lock().unwrap().pending);
    }

    /// The control socket's press reaches Linux's fixed power button as
    /// PWRBTN_STS and an SCI on line 9 while PWRBTN_EN is set.
    #[test]
    fn the_power_button_latches_and_drives_the_sci_while_enabled() {
        let status = |pc: &mut Platform| {
            let mut bytes = [0xff; 2];
            pc.port(0xb000, &mut bytes, true);
            bytes
        };
        let mut pc = Platform::new(256 << 20, None, None, true, 2).unwrap();
        assert!(pc.has_power_button());
        assert_eq!(pc.sci_change(), None);
        // A press before the guest enables the button sets only the status.
        pc.press_power_button();
        assert_eq!(status(&mut pc), [0, 1]);
        assert_eq!(pc.sci_change(), None);
        pc.port(0xb002, &mut [0, 1], false);
        assert_eq!(pc.sci_change(), Some(true));
        assert_eq!(pc.sci_change(), None);
        // Writing zero to the status keeps the press; one clears it.
        pc.port(0xb000, &mut [0xff, 0], false);
        assert_eq!(status(&mut pc), [0, 1]);
        assert_eq!(pc.sci_change(), None);
        pc.port(0xb001, &mut [1], false);
        assert_eq!(status(&mut pc), [0, 0]);
        assert_eq!(pc.sci_change(), Some(false));
        // Another press raises it again; disabling the button lowers it.
        pc.press_power_button();
        assert_eq!(pc.sci_change(), Some(true));
        pc.port(0xb003, &mut [0], false);
        assert_eq!(pc.sci_change(), Some(false));
        assert_eq!(status(&mut pc), [0, 1]);
        // The wake status a resume sets reads beside it.
        pc.resumed();
        assert_eq!(status(&mut pc), [0, 0x81]);
        // Without a control socket the guest has no button to press.
        let mut plain = Platform::new(256 << 20, None, None, false, 1).unwrap();
        assert!(!plain.has_power_button());
        plain.port(0xb002, &mut [0, 1], false);
        plain.press_power_button();
        assert_eq!(status(&mut plain), [0, 0]);
        assert_eq!(plain.sci_change(), None);
    }

    #[test]
    fn presses_reach_the_button_worker_until_the_machine_ends() {
        let power = Power::new();
        assert!(!power.take_button().unwrap());
        // Presses the worker has not taken are one press, and waiting
        // leaves the press for the take under the platform lock.
        power.press_button();
        power.press_button();
        assert!(power.wait_for_button().unwrap());
        assert!(power.wait_for_button().unwrap());
        assert!(power.take_button().unwrap());
        assert!(!power.take_button().unwrap());
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| power.wait_for_button());
            power.press_button();
            assert!(worker.join().unwrap().unwrap());
            assert!(power.take_button().unwrap());
            let worker = scope.spawn(|| power.wait_for_button());
            power.stop_button();
            assert!(!worker.join().unwrap().unwrap());
        });
        // A press pending when the machine ends is never latched.
        power.press_button();
        assert!(!power.wait_for_button().unwrap());
        assert!(!power.take_button().unwrap());
    }

    #[test]
    fn pm1_control_reports_acpi_mode_and_never_latches_sleep() {
        let mut pc = Platform::new(2048 << 20, None, None, false, 1).unwrap();
        let mut control = [0xff; 2];
        pc.port(0xb004, &mut control, true);
        assert_eq!(control, [1, 0]);
        pc.port(0xb004, &mut [0x01, 0x34], false);
        pc.port(0xb004, &mut control, true);
        assert_eq!(control, [1, 0x14]);
        let mut events = [0xff; 4];
        pc.port(0xb000, &mut [0xff, 0xff, 0x21, 0x01], false);
        pc.port(0xb000, &mut events, true);
        assert_eq!(events, [0, 0, 0x21, 0x01]);
        let mut beyond = [0; 2];
        pc.port(0xb005, &mut beyond, true);
        assert_eq!(beyond, [0x14, 0xff]);
        // GBL_RLS reads back clear; a sleep type other than S5 is ignored.
        pc.port(0xb004, &mut [0x05, 0x24], false);
        pc.port(0xb004, &mut control, true);
        assert_eq!(control, [1, 0x04]);
        assert!(!pc.powered_off());
        // SLP_TYP 0 with SLP_EN, written as one word or its high byte.
        pc.port(0xb004, &mut [0x01, 0x20], false);
        assert!(pc.powered_off());
        let mut byte = Platform::new(2048 << 20, None, None, false, 1).unwrap();
        byte.port(0xb005, &mut [0x20], false);
        assert!(byte.powered_off());
    }

    #[test]
    fn firmware_can_discover_memory_and_reread_fw_cfg_items() {
        let mut pc = Platform::new(2048 << 20, None, None, false, 1).unwrap();
        assert_eq!(
            (pc.memory_cmos(0x34), pc.memory_cmos(0x35)),
            (Some(0), Some(0x7f))
        );
        assert_eq!(pc.memory_cmos(0x36), None);
        let large =
            Platform::new(crate::boot::HIGH_BASE + (1 << 30), None, None, false, 1).unwrap();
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
        // A 12 GiB guest has 9 GiB above the PCI hole, in 64 KiB units.
        let build =
            Platform::new(crate::boot::HIGH_BASE + (9 << 30), None, None, false, 1).unwrap();
        assert_eq!(
            (
                build.memory_cmos(0x5b),
                build.memory_cmos(0x5c),
                build.memory_cmos(0x5d)
            ),
            (Some(0), Some(0x40), Some(2))
        );
        // The largest guest has 61 GiB above the hole.
        let largest =
            Platform::new(crate::boot::HIGH_BASE + (61 << 30), None, None, false, 1).unwrap();
        assert_eq!(
            (
                largest.memory_cmos(0x5b),
                largest.memory_cmos(0x5c),
                largest.memory_cmos(0x5d)
            ),
            (Some(0), Some(0x40), Some(0x0f))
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
