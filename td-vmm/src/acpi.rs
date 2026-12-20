//! ACPI tables. Under firmware, OVMF installs them through QEMU's fw_cfg
//! linker/loader: it allocates each blob, adds blob addresses to pointer
//! fields and stores each listed checksum, and installs only tables whose
//! checksum then verifies. A direct boot gets the same tables, placed in
//! reserved RAM by applying the same commands (`Tables::place`).

pub(super) const RSDP_FILE: &[u8] = b"etc/acpi/rsdp";
pub(super) const TABLES_FILE: &[u8] = b"etc/acpi/tables";
pub(super) const LOADER_FILE: &[u8] = b"etc/table-loader";

/// The PIIX power-management I/O window the ISA bridge reports: PM1
/// status and enable, then PM1 control, then the PM timer.
pub(super) const PM_BASE: u16 = 0xb000;
pub(super) const PM_TIMER: u16 = PM_BASE + 8;
pub(super) const SCI_IRQ: u8 = 9;
const PCI_IRQ: u8 = crate::virtio::IRQ;
/// The PCI memory window ends below the IOAPIC, HPET and local APIC pages.
const WINDOW_END: u32 = 0xfebf_ffff;

const OEM_ID: &[u8; 6] = b"TDVMM ";
const OEM_TABLE: &[u8; 8] = b"TDVMM   ";

const RSDP_LEN: usize = 20;
const FACS_LEN: usize = 64;
const FADT_LEN: usize = 244;
const HEADER_LEN: usize = 36;
const COMMAND_LEN: usize = 128;
const FILE_NAME: usize = 56;

const ALLOCATE: u32 = 1;
const ADD_POINTER: u32 = 2;
const ADD_CHECKSUM: u32 = 3;
const ZONE_HIGH: u8 = 1;
const ZONE_FSEG: u8 = 2;

/// Fixed storage for the three fw_cfg files.
pub(super) struct Tables {
    pub(super) sleep: bool,
    /// A fixed-feature power button, which the control socket presses.
    pub(super) power_button: bool,
    rsdp: [u8; RSDP_LEN],
    tables: [u8; 4096],
    tables_len: usize,
    loader: [u8; COMMAND_LEN * 16],
    loader_len: usize,
}

impl Tables {
    /// Describes a platform whose low RAM ends at `low_end`, with the TIS
    /// TPM's device and TPM2 table when `tpm` is set. The monitor can
    /// restore only a single vCPU at the guest's S3 waking vector. A control
    /// socket also presses the fixed power button.
    pub(super) fn new(low_end: usize, tpm: bool, control: bool, cpus: u8) -> Option<Self> {
        let sleep = control && cpus == 1;
        let window = u32::try_from(low_end)
            .ok()
            .filter(|start| *start < WINDOW_END)?;
        let mut tables = [0; 4096];
        let mut out = Out::new(&mut tables);
        // The FACS needs 64-byte alignment, which the blob's allocation provides.
        let facs = out.len;
        out.bytes(b"FACS")?;
        out.u32(FACS_LEN as u32)?;
        out.bytes(&[0; 24])?;
        out.u8(2)?;
        out.bytes(&[0; 31])?;
        let dsdt = out.len;
        dsdt_table(&mut out, window, tpm, sleep)?;
        let fadt = out.len;
        fadt_table(&mut out, facs, dsdt, control)?;
        let tpm2 = if tpm {
            let start = out.len;
            tpm2_table(&mut out)?;
            Some(start)
        } else {
            None
        };
        let madt = if cpus > 1 {
            let start = out.len;
            out.header(b"APIC", 5)?;
            out.u32(0xfee0_0000)?;
            out.u32(1)?; // dual 8259
            for id in 0..cpus {
                out.bytes(&[0, 8, id, id])?;
                out.u32(1)?; // enabled local APIC
            }
            out.bytes(&[1, 12, cpus, 0])?;
            out.u32(0xfec0_0000)?;
            out.u32(0)?;
            // The KVM PIT reaches pin 2. PCI and SCI are level triggered.
            for (irq, pin, flags) in [(0, 2, 0), (PCI_IRQ, PCI_IRQ, 13), (SCI_IRQ, SCI_IRQ, 13)] {
                out.bytes(&[2, 10, 0, irq])?;
                out.u32(u32::from(pin))?;
                out.u16(flags)?;
            }
            out.finish(start)?;
            Some(start)
        } else {
            None
        };
        let rsdt = out.len;
        out.header(b"RSDT", 1)?;
        for table in [Some(fadt), tpm2, madt].into_iter().flatten() {
            out.u32(u32::try_from(table).ok()?)?;
        }
        out.finish(rsdt)?;
        let tables_len = out.len;

        let mut rsdp = [0; RSDP_LEN];
        let mut head = Out::new(&mut rsdp);
        head.bytes(b"RSD PTR ")?;
        head.u8(0)?;
        head.bytes(OEM_ID)?;
        head.u8(0)?;
        head.u32(u32::try_from(rsdt).ok()?)?;

        let mut loader = [0; COMMAND_LEN * 16];
        let mut commands = Loader {
            out: Out::new(&mut loader),
        };
        commands.allocate(RSDP_FILE, 16, ZONE_FSEG)?;
        commands.allocate(TABLES_FILE, 64, ZONE_HIGH)?;
        commands.checksum(&tables, dsdt)?;
        commands.pointer(TABLES_FILE, fadt + 36, TABLES_FILE, 4)?;
        commands.pointer(TABLES_FILE, fadt + 40, TABLES_FILE, 4)?;
        commands.checksum(&tables, fadt)?;
        if let Some(tpm2) = tpm2 {
            commands.checksum(&tables, tpm2)?;
        }
        if let Some(madt) = madt {
            commands.checksum(&tables, madt)?;
        }
        for entry in 0..1 + usize::from(tpm2.is_some()) + usize::from(madt.is_some()) {
            commands.pointer(TABLES_FILE, rsdt + HEADER_LEN + 4 * entry, TABLES_FILE, 4)?;
        }
        commands.checksum(&tables, rsdt)?;
        commands.pointer(RSDP_FILE, 16, TABLES_FILE, 4)?;
        commands.sum(RSDP_FILE, 8, 0, RSDP_LEN)?;
        let loader_len = commands.out.len;
        Some(Self {
            sleep,
            power_button: control,
            rsdp,
            tables,
            tables_len,
            loader,
            loader_len,
        })
    }

    pub(super) fn rsdp(&self) -> &[u8] {
        &self.rsdp
    }

    pub(super) fn tables(&self) -> &[u8] {
        self.tables.get(..self.tables_len).unwrap_or_default()
    }

    pub(super) fn loader(&self) -> &[u8] {
        self.loader.get(..self.loader_len).unwrap_or_default()
    }

    /// Places the tables for a direct boot, where no firmware runs the
    /// loader: the RSDP in the legacy scan window and the tables after
    /// it, both in the reserved E820 range a kexec preserves, linked and
    /// checksummed by the same commands firmware would apply.
    pub(super) fn place(&self, ram: &mut [u8]) -> Option<()> {
        let blobs = [(RSDP_FILE, RSDP_AT), (TABLES_FILE, TABLES_AT)];
        let base = |name: &[u8]| {
            let name = name.split(|byte| *byte == 0).next()?;
            blobs
                .iter()
                .find(|(file, _)| *file == name)
                .map(|blob| blob.1)
        };
        // Both windows must fit RAM and stay below the cloud identity
        // before anything is written.
        let windows = [(self.rsdp(), RSDP_AT), (self.tables(), TABLES_AT)];
        let rsdp_end = RSDP_AT.checked_add(self.rsdp().len())?;
        let tables_end = TABLES_AT.checked_add(self.tables().len())?;
        if rsdp_end > TABLES_AT || tables_end > PLACED_END || tables_end > ram.len() {
            return None;
        }
        for (contents, at) in windows {
            ram.get_mut(at..at.checked_add(contents.len())?)?
                .copy_from_slice(contents);
        }
        let word = |command: &[u8], at: usize| -> Option<usize> {
            let bytes = command.get(at..at.checked_add(4)?)?.try_into().ok()?;
            usize::try_from(u32::from_le_bytes(bytes)).ok()
        };
        let span = |base: usize, start: usize, len: usize| -> Option<core::ops::Range<usize>> {
            let first = base.checked_add(start)?;
            Some(first..first.checked_add(len)?)
        };
        for command in self.loader().as_chunks::<COMMAND_LEN>().0 {
            match u32::try_from(word(command, 0)?).ok()? {
                ALLOCATE => {}
                ADD_POINTER => {
                    let dest = base(command.get(4..4 + FILE_NAME)?)?;
                    let source = base(command.get(60..60 + FILE_NAME)?)?;
                    let size = usize::from(*command.get(120)?);
                    let field = ram.get_mut(span(dest, word(command, 116)?, size)?)?;
                    let mut value = [0; 8];
                    value.get_mut(..size)?.copy_from_slice(field);
                    let patched = u64::from_le_bytes(value).checked_add(source as u64)?;
                    // As firmware refuses, a pointer must fit its field.
                    if size < 8 && patched >> (8 * size) != 0 {
                        return None;
                    }
                    field.copy_from_slice(patched.to_le_bytes().get(..size)?);
                }
                ADD_CHECKSUM => {
                    let blob = base(command.get(4..4 + FILE_NAME)?)?;
                    let (result, start, len) =
                        (word(command, 60)?, word(command, 64)?, word(command, 68)?);
                    let sum = ram
                        .get(span(blob, start, len)?)?
                        .iter()
                        .fold(0u8, |sum, byte| sum.wrapping_add(*byte));
                    let slot = ram.get_mut(blob.checked_add(result)?)?;
                    // As firmware does, the sum includes the stored byte.
                    *slot = 0u8.wrapping_sub(sum);
                }
                _ => return None,
            }
        }
        Some(())
    }
}

/// Where a direct boot's tables live: the RSDP where Linux scans for it,
/// the tables in the following page, all below the BIOS ROM window the
/// cloud identity's SMBIOS entry uses at 0xf0000.
const RSDP_AT: usize = 0xe0000;
const TABLES_AT: usize = 0xe1000;
/// A direct boot's firmware waking vector: the FACS opens the tables
/// blob, and the 32-bit real-mode vector is its fourth field.
pub(super) const DIRECT_WAKING_VECTOR: u64 = TABLES_AT as u64 + 12;
const PLACED_END: usize = 0xf0000;

struct Out<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> Out<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    fn bytes(&mut self, bytes: &[u8]) -> Option<()> {
        let end = self.len.checked_add(bytes.len())?;
        self.buf.get_mut(self.len..end)?.copy_from_slice(bytes);
        self.len = end;
        Some(())
    }

    fn u8(&mut self, value: u8) -> Option<()> {
        self.bytes(&[value])
    }

    fn u16(&mut self, value: u16) -> Option<()> {
        self.bytes(&value.to_le_bytes())
    }

    fn u32(&mut self, value: u32) -> Option<()> {
        self.bytes(&value.to_le_bytes())
    }

    fn put(&mut self, at: usize, bytes: &[u8]) -> Option<()> {
        let end = at.checked_add(bytes.len()).filter(|end| *end <= self.len)?;
        self.buf.get_mut(at..end)?.copy_from_slice(bytes);
        Some(())
    }

    /// A standard table header whose length and checksum `finish` fills.
    fn header(&mut self, signature: &[u8; 4], revision: u8) -> Option<()> {
        self.bytes(signature)?;
        self.u32(0)?;
        self.u8(revision)?;
        self.u8(0)?;
        self.bytes(OEM_ID)?;
        self.bytes(OEM_TABLE)?;
        self.u32(1)?;
        self.bytes(b"TDVM")?;
        self.u32(1)
    }

    /// Fills the table's length. Its checksum byte stays zero: the loader
    /// sums the whole range, that byte included, after patching pointers.
    fn finish(&mut self, start: usize) -> Option<()> {
        let len = u32::try_from(self.len.checked_sub(start)?).ok()?;
        self.put(start + 4, &len.to_le_bytes())
    }

    /// Opens an AML PkgLength; `close` encodes it in the fewest bytes.
    fn open(&mut self) -> Option<usize> {
        let at = self.len;
        self.u8(0)?;
        Some(at)
    }

    fn close(&mut self, at: usize) -> Option<()> {
        let body = self.len.checked_sub(at + 1)?;
        let extra = match body {
            0..=0x3e => 0,
            0x3f..=0xffd => 1,
            0xffe..=0xf_fffc => 2,
            0xf_fffd..=0xfff_fffb => 3,
            _ => return None,
        };
        let total = body + 1 + extra;
        let end = self.len.checked_add(extra)?;
        if end > self.buf.len() {
            return None;
        }
        self.buf.copy_within(at + 1..self.len, at + 1 + extra);
        self.len = end;
        let lead = if extra == 0 {
            total as u8
        } else {
            ((extra as u8) << 6) | (total & 0xf) as u8
        };
        self.put(at, &[lead])?;
        for index in 0..extra {
            self.put(at + 1 + index, &[(total >> (4 + 8 * index)) as u8])?;
        }
        Some(())
    }

    fn integer(&mut self, value: u32) -> Option<()> {
        match value {
            0 => self.u8(0x00),
            1 => self.u8(0x01),
            2..=0xff => self.bytes(&[0x0a, value as u8]),
            0x100..=0xffff => {
                self.u8(0x0b)?;
                self.u16(value as u16)
            }
            _ => {
                self.u8(0x0c)?;
                self.u32(value)
            }
        }
    }

    fn name(&mut self, name: &[u8; 4]) -> Option<()> {
        self.u8(0x08)?;
        self.bytes(name)
    }
}

fn dsdt_table(out: &mut Out<'_>, window: u32, tpm: bool, sleep: bool) -> Option<()> {
    let start = out.len;
    out.header(b"DSDT", 2)?;
    // Name (\_S5, Package () { 0, 0, 0, 0 }): soft-off is SLP_TYP 0, and
    // Name (\_S3, Package () { 1, 1, 0, 0 }): suspend-to-RAM is SLP_TYP 1.
    for (name, kind) in [(b"\\_S5_", Some(0)), (b"\\_S3_", sleep.then_some(1))] {
        let Some(kind) = kind else { continue };
        out.u8(0x08)?;
        out.bytes(name)?;
        out.u8(0x12)?;
        let package = out.open()?;
        out.bytes(&[4, kind, kind, 0, 0])?;
        out.close(package)?;
    }
    // Scope (\_SB) { Device (PCI0) { ... } }
    out.u8(0x10)?;
    let scope = out.open()?;
    out.bytes(b"\\_SB_")?;
    out.bytes(&[0x5b, 0x82])?;
    let device = out.open()?;
    out.bytes(b"PCI0")?;
    out.name(b"_HID")?;
    out.integer(0x030a_d041)?; // EisaId ("PNP0A03")
    out.name(b"_ADR")?;
    out.integer(0)?;
    out.name(b"_UID")?;
    out.integer(0)?;
    out.name(b"_CRS")?;
    resources(out, window)?;
    // Each slot routes INTA through INTD to the shared global line.
    out.name(b"_PRT")?;
    out.u8(0x12)?;
    let routes = out.open()?;
    out.u8(128)?;
    for slot in 0..32u32 {
        for pin in 0..4 {
            out.u8(0x12)?;
            let route = out.open()?;
            out.u8(4)?;
            out.integer((slot << 16) | 0xffff)?;
            out.integer(pin)?;
            out.integer(0)?;
            out.integer(u32::from(PCI_IRQ))?;
            out.close(route)?;
        }
    }
    out.close(routes)?;
    out.close(device)?;
    if tpm {
        // Device (TPM_) { _HID "MSFT0101", _STA 0x0f, _CRS the windows }
        out.bytes(&[0x5b, 0x82])?;
        let device = out.open()?;
        out.bytes(b"TPM_")?;
        out.name(b"_HID")?;
        out.u8(0x0d)?;
        out.bytes(b"MSFT0101\0")?;
        out.name(b"_STA")?;
        out.integer(0x0f)?;
        out.name(b"_CRS")?;
        out.u8(0x11)?;
        let buffer = out.open()?;
        out.integer(14)?;
        // Memory32Fixed (ReadWrite, base, length), then the end tag.
        out.bytes(&[0x86, 0x09, 0x00, 0x01])?;
        out.u32(crate::tis::BASE as u32)?;
        out.u32(crate::tis::SIZE as u32)?;
        out.bytes(&[0x79, 0x00])?;
        out.close(buffer)?;
        out.close(device)?;
    }
    out.close(scope)?;
    out.finish(start)
}

/// A client TPM 2.0 whose start method 6 is the memory-mapped FIFO.
fn tpm2_table(out: &mut Out<'_>) -> Option<()> {
    let start = out.len;
    out.header(b"TPM2", 4)?;
    out.u16(0)?;
    out.u16(0)?;
    out.bytes(&[0; 8])?;
    out.u32(6)?;
    out.finish(start)
}

/// The root bridge's bus numbers, I/O ports and 32-bit memory windows.
fn resources(out: &mut Out<'_>, window: u32) -> Option<()> {
    out.u8(0x11)?;
    let buffer = out.open()?;
    let size = out.len;
    out.integer(0xffff)?; // patched below
    let data = out.len;
    let word = |out: &mut Out<'_>, kind: u8, specific: u8, min: u16, max: u16| {
        out.bytes(&[0x88, 0x0d, 0x00, kind, 0x0c, specific])?;
        for value in [0, min, max, 0, max.wrapping_sub(min).wrapping_add(1)] {
            out.u16(value)?;
        }
        Some(())
    };
    word(out, 2, 0, 0, 0xff)?;
    out.bytes(&[0x47, 0x01, 0xf8, 0x0c, 0xf8, 0x0c, 0x01, 0x08])?;
    word(out, 1, 3, 0, 0x0cf7)?;
    word(out, 1, 3, 0x0d00, 0xffff)?;
    for (min, max) in [(0xa_0000, 0xb_ffff), (window, WINDOW_END)] {
        out.bytes(&[0x87, 0x17, 0x00, 0, 0x0c, 0x03])?;
        for value in [0, min, max, 0, max - min + 1] {
            out.u32(value)?;
        }
    }
    out.bytes(&[0x79, 0x00])?;
    let len = u16::try_from(out.len - data).ok()?;
    out.put(size + 1, &len.to_le_bytes())?;
    out.close(buffer)
}

fn fadt_table(out: &mut Out<'_>, facs: usize, dsdt: usize, power_button: bool) -> Option<()> {
    let start = out.len;
    out.header(b"FACP", 3)?;
    out.u32(u32::try_from(facs).ok()?)?;
    out.u32(u32::try_from(dsdt).ok()?)?;
    out.bytes(&[0, 0])?;
    out.u16(u16::from(SCI_IRQ))?;
    // No SMI command port: the platform is always in ACPI mode.
    out.bytes(&[0; 8])?;
    let pm = u32::from(PM_BASE);
    for block in [pm, 0, pm + 4, 0, 0, u32::from(PM_TIMER), 0, 0] {
        out.u32(block)?;
    }
    out.bytes(&[4, 2, 0, 4, 0, 0, 0, 0])?;
    // C2 and C3 latencies above their limits mark both states unsupported.
    out.u16(0x0fff)?;
    out.u16(0x0fff)?;
    out.bytes(&[0; 8])?;
    out.u8(crate::rtc::CENTURY)?;
    // Legacy devices and an i8042 keyboard controller are present.
    out.u16(0x0003)?;
    out.u8(0)?;
    // WBINVD, C1 on all processors, no fixed sleep button, and a fixed
    // power button only when PWR_BUTTON (bit 4) is clear.
    out.u32(if power_button { 0x25 } else { 0x35 })?;
    out.bytes(&[0; FADT_LEN - 116])?;
    if out.len - start != FADT_LEN {
        return None;
    }
    out.finish(start)
}

struct Loader<'a> {
    out: Out<'a>,
}

impl Loader<'_> {
    fn command(&mut self, kind: u32, fields: &[&[u8]]) -> Option<()> {
        let start = self.out.len;
        self.out.u32(kind)?;
        for field in fields {
            self.out.bytes(field)?;
        }
        let used = self.out.len - start;
        self.out.bytes([0; COMMAND_LEN].get(used..)?)
    }

    fn allocate(&mut self, file: &[u8], align: u32, zone: u8) -> Option<()> {
        let name = file_name(file)?;
        self.command(ALLOCATE, &[&name, &align.to_le_bytes(), &[zone]])
    }

    /// Adds `source`'s address to the `size`-byte field at `offset` in `dest`.
    fn pointer(&mut self, dest: &[u8], offset: usize, source: &[u8], size: u8) -> Option<()> {
        let offset = u32::try_from(offset).ok()?;
        self.command(
            ADD_POINTER,
            &[
                &file_name(dest)?,
                &file_name(source)?,
                &offset.to_le_bytes(),
                &[size],
            ],
        )
    }

    fn sum(&mut self, file: &[u8], offset: usize, start: usize, len: usize) -> Option<()> {
        let [offset, start, len] = [offset, start, len].map(|value| u32::try_from(value).ok());
        self.command(
            ADD_CHECKSUM,
            &[
                &file_name(file)?,
                &offset?.to_le_bytes(),
                &start?.to_le_bytes(),
                &len?.to_le_bytes(),
            ],
        )
    }

    /// The checksum of the finished table at `start` in the tables blob.
    fn checksum(&mut self, tables: &[u8], start: usize) -> Option<()> {
        let len = tables.get(start + 4..start + 8)?.try_into().ok()?;
        let len = usize::try_from(u32::from_le_bytes(len)).ok()?;
        self.sum(TABLES_FILE, start + 9, start, len)
    }
}

fn file_name(file: &[u8]) -> Option<[u8; FILE_NAME]> {
    let mut name = [0; FILE_NAME];
    name.get_mut(..file.len())
        .filter(|_| file.len() < FILE_NAME)?
        .copy_from_slice(file);
    Some(name)
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    type Blobs = [(u64, Vec<u8>); 2];

    fn checksum(bytes: &[u8]) -> u8 {
        0u8.wrapping_sub(bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)))
    }

    fn read_u32(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
    }

    /// Applies the loader commands as OVMF does, with each blob at a
    /// distinct base address, and returns the patched blobs.
    fn load(tables: &Tables) -> Blobs {
        load_at(tables, 0xf_0000, 0x7f00_0000)
    }

    fn load_at(tables: &Tables, rsdp: u64, blob: u64) -> Blobs {
        let mut blobs = [
            (rsdp, tables.rsdp().to_vec()),
            (blob, tables.tables().to_vec()),
        ];
        let index = |name: &[u8]| {
            let end = name.iter().position(|b| *b == 0).unwrap();
            match &name[..end] {
                RSDP_FILE => 0,
                TABLES_FILE => 1,
                other => panic!("unknown blob {other:?}"),
            }
        };
        let loader = tables.loader();
        assert_eq!(loader.len() % COMMAND_LEN, 0);
        let mut allocated = [false; 2];
        for command in loader.as_chunks::<COMMAND_LEN>().0 {
            match read_u32(command, 0) {
                ALLOCATE => {
                    let blob = index(&command[4..60]);
                    let align = read_u32(command, 60);
                    assert!(blobs[blob].0.is_multiple_of(u64::from(align)));
                    allocated[blob] = true;
                }
                ADD_POINTER => {
                    let (dest, source) = (index(&command[4..60]), index(&command[60..116]));
                    assert!(allocated[dest] && allocated[source]);
                    let offset = read_u32(command, 116) as usize;
                    let size = usize::from(command[120]);
                    let field = &mut blobs[dest].1[offset..offset + size];
                    let mut value = [0; 8];
                    value[..size].copy_from_slice(field);
                    let patched = u64::from_le_bytes(value) + blobs[source].0;
                    field.copy_from_slice(&patched.to_le_bytes()[..size]);
                }
                ADD_CHECKSUM => {
                    let blob = index(&command[4..60]);
                    let [offset, start, len] =
                        [60, 64, 68].map(|at| read_u32(command, at) as usize);
                    let bytes = &mut blobs[blob].1;
                    // As OVMF does, the sum includes the current checksum byte.
                    bytes[offset] = checksum(&bytes[start..start + len]);
                }
                other => panic!("unexpected loader command {other}"),
            }
        }
        assert_eq!(allocated, [true; 2]);
        blobs
    }

    fn table(blobs: &Blobs, address: u64, signature: &[u8; 4]) -> Vec<u8> {
        let (base, bytes) = &blobs[1];
        let start = usize::try_from(address - base).unwrap();
        assert_eq!(&bytes[start..start + 4], signature);
        let len = read_u32(bytes, start + 4) as usize;
        let table = bytes[start..start + len].to_vec();
        if signature != b"FACS" {
            assert_eq!(checksum(&table), 0, "{signature:?} checksum");
        }
        table
    }

    fn linked(low_end: usize) -> (Blobs, Vec<u8>, Vec<u8>) {
        let blobs = load(&Tables::new(low_end, false, false, 1).unwrap());
        let rsdt = table(&blobs, u64::from(read_u32(&blobs[0].1, 16)), b"RSDT");
        let fadt = table(&blobs, u64::from(read_u32(&rsdt, HEADER_LEN)), b"FACP");
        (blobs, rsdt, fadt)
    }

    #[test]
    fn multicore_tables_link_every_apic_and_interrupt_override() {
        for count in [2, 3, 4, 8, 16, 32, crate::MAX_CPUS] {
            let blobs = load(&Tables::new(256 << 20, true, false, count).unwrap());
            let rsdt = table(&blobs, u64::from(read_u32(&blobs[0].1, 16)), b"RSDT");
            assert_eq!(rsdt.len(), HEADER_LEN + 12);
            table(&blobs, u64::from(read_u32(&rsdt, HEADER_LEN + 4)), b"TPM2");
            let madt = table(&blobs, u64::from(read_u32(&rsdt, HEADER_LEN + 8)), b"APIC");
            assert_eq!(read_u32(&madt, HEADER_LEN), 0xfee0_0000);
            assert_eq!(read_u32(&madt, HEADER_LEN + 4), 1);
            let mut records = &madt[HEADER_LEN + 8..];
            for id in 0..count {
                assert_eq!(records[..8], [0, 8, id, id, 1, 0, 0, 0]);
                records = &records[8..];
            }
            assert_eq!(records[..4], [1, 12, count, 0]);
            assert_eq!(read_u32(records, 4), 0xfec0_0000);
            assert_eq!(read_u32(records, 8), 0);
            assert_eq!(
                records[12..],
                [
                    2, 10, 0, 0, 2, 0, 0, 0, 0, 0, 2, 10, 0, 11, 11, 0, 0, 0, 13, 0, 2, 10, 0, 9,
                    9, 0, 0, 0, 13, 0,
                ]
            );
        }
    }

    /// Linux adds its fixed power button when FADT flag PWR_BUTTON is clear.
    #[test]
    fn a_control_socket_gives_the_fadt_a_fixed_power_button() {
        for (control, count, flags) in [(false, 1, 0x35), (true, 1, 0x25), (true, 4, 0x25)] {
            let tables = Tables::new(256 << 20, false, control, count).unwrap();
            assert_eq!(tables.power_button, control);
            let blobs = load(&tables);
            let rsdt = table(&blobs, u64::from(read_u32(&blobs[0].1, 16)), b"RSDT");
            let fadt = table(&blobs, u64::from(read_u32(&rsdt, HEADER_LEN)), b"FACP");
            assert_eq!(read_u32(&fadt, 112), flags);
        }
    }

    #[test]
    fn the_loader_links_rsdp_rsdt_fadt_facs_and_dsdt() {
        let (blobs, rsdt, fadt) = linked(2048 << 20);
        let rsdp = &blobs[0].1;
        assert_eq!(&rsdp[..8], b"RSD PTR ");
        assert_eq!(checksum(rsdp), 0);
        assert_eq!(rsdp[15], 0);
        assert_eq!(rsdt.len(), HEADER_LEN + 4);
        assert_eq!(fadt.len(), FADT_LEN);
        let facs = table(&blobs, u64::from(read_u32(&fadt, 36)), b"FACS");
        assert_eq!(facs.len(), FACS_LEN);
        assert_eq!((u64::from(read_u32(&fadt, 36)) - blobs[1].0) % 64, 0);
        table(&blobs, u64::from(read_u32(&fadt, 40)), b"DSDT");
        // SCI 9, PM1a event and control blocks, PM timer, register lengths.
        assert_eq!(u16::from_le_bytes([fadt[46], fadt[47]]), 9);
        assert_eq!(read_u32(&fadt, 48), 0);
        assert_eq!(
            [56, 64, 76].map(|at| read_u32(&fadt, at)),
            [0xb000, 0xb004, 0xb008]
        );
        assert_eq!(fadt[88..92], [4, 2, 0, 4]);
        assert_eq!(fadt[108], 0x32);
        assert_eq!(u16::from_le_bytes([fadt[109], fadt[110]]), 3);
        assert_eq!(read_u32(&fadt, 112), 0x35);
        assert!(fadt[116..].iter().all(|byte| *byte == 0));
    }

    /// Decodes a PkgLength, returning the package's total length and the
    /// encoding's own size.
    fn pkg_length(bytes: &[u8]) -> (usize, usize) {
        let extra = usize::from(bytes[0] >> 6);
        if extra == 0 {
            return (usize::from(bytes[0] & 0x3f), 1);
        }
        let mut total = usize::from(bytes[0] & 0xf);
        for index in 0..extra {
            total |= usize::from(bytes[1 + index]) << (4 + 8 * index);
        }
        (total, 1 + extra)
    }

    #[test]
    fn package_lengths_use_the_shortest_encoding_at_each_boundary() {
        for body in [0, 0x3e, 0x3f, 0xffd, 0xffe, 0x1000] {
            let mut storage = vec![0; body + 8];
            let mut out = Out::new(&mut storage);
            let at = out.open().unwrap();
            for _ in 0..body {
                out.u8(0xaa).unwrap();
            }
            out.close(at).unwrap();
            let (total, size) = pkg_length(&storage[at..]);
            let expected = match body {
                0..=0x3e => 1,
                0x3f..=0xffd => 2,
                _ => 3,
            };
            assert_eq!((total, size), (body + expected, expected), "{body}");
            assert!(storage[size..size + body].iter().all(|b| *b == 0xaa));
        }
        let mut small = [0u8; 4];
        let mut out = Out::new(&mut small);
        let at = out.open().unwrap();
        out.bytes(&[1; 3]).unwrap();
        assert_eq!(out.u8(1), None);
        out.close(at).unwrap();
        assert_eq!(small, [4, 1, 1, 1]);
        let mut full = [0u8; 0x41];
        let mut out = Out::new(&mut full);
        let at = out.open().unwrap();
        out.bytes(&[1; 0x40]).unwrap();
        assert_eq!(out.close(at), None);
    }

    fn integer(bytes: &[u8]) -> (u32, usize) {
        match bytes[0] {
            0x00 => (0, 1),
            0x01 => (1, 1),
            0x0a => (u32::from(bytes[1]), 2),
            0x0b => (u32::from(u16::from_le_bytes([bytes[1], bytes[2]])), 3),
            0x0c => (read_u32(bytes, 1), 5),
            other => panic!("not an integer: {other:#x}"),
        }
    }

    fn descriptors(data: &[u8]) -> Vec<Vec<u8>> {
        let mut descriptors = Vec::new();
        let mut cursor = 0;
        while data[cursor] != 0x79 {
            let tag = data[cursor];
            let len = if tag & 0x80 != 0 {
                3 + usize::from(u16::from_le_bytes([data[cursor + 1], data[cursor + 2]]))
            } else {
                1 + usize::from(tag & 7)
            };
            descriptors.push(data[cursor..cursor + len].to_vec());
            cursor += len;
        }
        assert_eq!(cursor + 2, data.len());
        descriptors
    }

    fn routes(body: &[u8], at: usize, end: usize) {
        let mut cursor = at;
        assert_eq!(body[cursor], 128);
        cursor += 1;
        let mut count = 0u32;
        while cursor < end {
            assert_eq!(body[cursor], 0x12);
            let (len, size) = pkg_length(&body[cursor + 1..]);
            let mut field = cursor + 1 + size;
            assert_eq!(body[field], 4);
            field += 1;
            let mut values = [0; 4];
            for value in &mut values {
                let (decoded, size) = integer(&body[field..]);
                *value = decoded;
                field += size;
            }
            assert_eq!(field, cursor + 1 + len);
            assert_eq!(values, [(count / 4) << 16 | 0xffff, count % 4, 0, 11]);
            count += 1;
            cursor = field;
        }
        assert_eq!((count, cursor), (128, end));
    }

    #[test]
    fn the_dsdt_describes_one_pci_root_with_its_windows_and_routes() {
        let (blobs, _, fadt) = linked(256 << 20);
        let dsdt = table(&blobs, u64::from(read_u32(&fadt, 40)), b"DSDT");
        // Name (\_S5, Package () { 0, 0, 0, 0 })
        let (soft_off, aml) = dsdt[HEADER_LEN..].split_at(13);
        assert_eq!(soft_off, b"\x08\\_S5_\x12\x06\x04\x00\x00\x00\x00");
        assert_eq!(aml[0], 0x10);
        let (scope, size) = pkg_length(&aml[1..]);
        assert_eq!(1 + scope, aml.len());
        let body = &aml[1 + size..];
        assert_eq!(&body[..5], b"\\_SB_");
        assert_eq!(body[5..7], [0x5b, 0x82]);
        let (device, size) = pkg_length(&body[7..]);
        assert_eq!(7 + device, body.len());
        let mut at = 7 + size;
        assert_eq!(&body[at..at + 4], b"PCI0");
        at += 4;
        let mut names = Vec::new();
        while at < body.len() {
            assert_eq!(body[at], 0x08);
            let name: [u8; 4] = body[at + 1..at + 5].try_into().unwrap();
            names.push(name);
            at += 5;
            match &name {
                b"_HID" | b"_ADR" | b"_UID" => {
                    let (value, size) = integer(&body[at..]);
                    let expected = if &name == b"_HID" { 0x030a_d041 } else { 0 };
                    assert_eq!(value, expected);
                    at += size;
                }
                b"_CRS" => {
                    assert_eq!(body[at], 0x11);
                    let (len, size) = pkg_length(&body[at + 1..]);
                    let (buffer, int) = integer(&body[at + 1 + size..]);
                    let data = &body[at + 1 + size + int..at + 1 + len];
                    assert_eq!(data.len(), buffer as usize);
                    let found = descriptors(data);
                    let tags: Vec<_> = found.iter().map(|d| d[0]).collect();
                    assert_eq!(tags, [0x88, 0x47, 0x88, 0x88, 0x87, 0x87]);
                    let [min, max, span] = [10, 14, 22].map(|at| read_u32(&found[5], at));
                    assert_eq!((min, max, span), (256 << 20, WINDOW_END, max - min + 1));
                    assert_eq!(found[0][3], 2);
                    assert_eq!(u16::from_le_bytes([found[0][10], found[0][11]]), 0xff);
                    at += 1 + len;
                }
                b"_PRT" => {
                    assert_eq!(body[at], 0x12);
                    let (len, size) = pkg_length(&body[at + 1..]);
                    routes(body, at + 1 + size, at + 1 + len);
                    at += 1 + len;
                }
                other => panic!("unexpected name {other:?}"),
            }
        }
        assert_eq!(names, [*b"_HID", *b"_ADR", *b"_UID", *b"_CRS", *b"_PRT"]);
    }

    #[test]
    fn a_tpm_adds_its_table_and_its_device_beside_the_root_bridge() {
        let blobs = load(&Tables::new(2048 << 20, true, false, 1).unwrap());
        let rsdt = table(&blobs, u64::from(read_u32(&blobs[0].1, 16)), b"RSDT");
        assert_eq!(rsdt.len(), HEADER_LEN + 8);
        let fadt = table(&blobs, u64::from(read_u32(&rsdt, HEADER_LEN)), b"FACP");
        let tpm2 = table(&blobs, u64::from(read_u32(&rsdt, HEADER_LEN + 4)), b"TPM2");
        assert_eq!(tpm2.len(), 52);
        assert_eq!(tpm2[8], 4);
        assert_eq!(
            tpm2[HEADER_LEN..],
            [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 6, 0, 0, 0]
        );
        let dsdt = table(&blobs, u64::from(read_u32(&fadt, 40)), b"DSDT");
        let device = b"TPM_\x08_HID\x0dMSFT0101\x00\x08_STA\x0a\x0f\x08_CRS\x11\x11\x0a\x0e\
            \x86\x09\x00\x01\x00\x00\xd4\xfe\x00\x50\x00\x00\x79\x00";
        let at = dsdt
            .windows(device.len())
            .position(|window| window == device)
            .unwrap();
        // The device's PkgLength covers its name and three objects exactly.
        assert_eq!(dsdt[at - 3..at - 1], [0x5b, 0x82]);
        assert_eq!(usize::from(dsdt[at - 1]), device.len() + 1);
        assert_eq!(at + device.len(), dsdt.len());
        let (plain_blobs, _, plain) = linked(2048 << 20);
        let plain_dsdt = table(&plain_blobs, u64::from(read_u32(&plain, 40)), b"DSDT");
        assert!(!plain_dsdt.windows(8).any(|window| window == b"MSFT0101"));
    }

    #[test]
    fn only_a_controlled_single_cpu_direct_boot_offers_suspend_to_ram() {
        let s3 = b"\x08\\_S3_\x12\x06\x04\x01\x01\x00\x00";
        for (control, cpus, offered) in [
            (false, 1, false),
            (true, 1, true),
            (true, 2, false),
            (true, 8, false),
            (true, crate::MAX_CPUS, false),
        ] {
            let (blobs, _, fadt) = {
                let blobs = load(&Tables::new(256 << 20, false, control, cpus).unwrap());
                let rsdt = table(&blobs, u64::from(read_u32(&blobs[0].1, 16)), b"RSDT");
                let fadt = table(&blobs, u64::from(read_u32(&rsdt, HEADER_LEN)), b"FACP");
                (blobs, rsdt, fadt)
            };
            let dsdt = table(&blobs, u64::from(read_u32(&fadt, 40)), b"DSDT");
            let found = dsdt.windows(s3.len()).any(|window| window == s3);
            assert_eq!(found, offered);
            // The waking vector the monitor reads is the FACS's fourth field.
            let facs = u64::from(read_u32(&fadt, 36));
            assert_eq!(
                facs - blobs[1].0 + TABLES_AT as u64 + 12,
                DIRECT_WAKING_VECTOR
            );
        }
    }

    #[test]
    fn a_direct_boot_places_linked_tables_where_linux_scans() {
        for (sleep, count) in [(true, 1), (false, crate::MAX_CPUS)] {
            let tables = Tables::new(256 << 20, true, sleep, count).unwrap();
            let mut ram = vec![0u8; 1 << 20];
            tables.place(&mut ram).unwrap();
            let len = tables.tables().len();
            let placed: Blobs = [
                (RSDP_AT as u64, ram[RSDP_AT..RSDP_AT + RSDP_LEN].to_vec()),
                (TABLES_AT as u64, ram[TABLES_AT..TABLES_AT + len].to_vec()),
            ];
            // The same links and checksums the firmware loader produces.
            assert_eq!(placed, load_at(&tables, RSDP_AT as u64, TABLES_AT as u64));
            let rsdp = &placed[0].1;
            assert_eq!((&rsdp[..8], checksum(rsdp)), (&b"RSD PTR "[..], 0));
            assert_eq!(RSDP_AT % 16, 0);
            let rsdt = table(&placed, u64::from(read_u32(rsdp, 16)), b"RSDT");
            let fadt = table(&placed, u64::from(read_u32(&rsdt, HEADER_LEN)), b"FACP");
            assert_eq!(fadt[108], 0x32);
            table(&placed, u64::from(read_u32(&rsdt, HEADER_LEN + 4)), b"TPM2");
            table(&placed, u64::from(read_u32(&fadt, 40)), b"DSDT");
            table(&placed, u64::from(read_u32(&fadt, 36)), b"FACS");
            assert!(TABLES_AT + len <= PLACED_END);
            // Nothing outside the two blobs is written.
            assert!(ram[..RSDP_AT].iter().all(|byte| *byte == 0));
            assert!(ram[RSDP_AT + RSDP_LEN..TABLES_AT]
                .iter()
                .all(|byte| *byte == 0));
            assert!(ram[TABLES_AT + len..].iter().all(|byte| *byte == 0));
            // RAM ending inside the window refuses before writing anything.
            let mut short = vec![0u8; TABLES_AT + 16];
            assert!(tables.place(&mut short).is_none());
            assert!(short.iter().all(|byte| *byte == 0));
        }
    }

    #[test]
    fn the_memory_window_starts_at_the_end_of_low_ram() {
        assert!(Tables::new(0xfec0_0000, false, false, 1).is_none());
        assert!(Tables::new(usize::MAX, true, true, 1).is_none());
        for low_end in [256 << 20, 2048 << 20, 3 << 30] {
            assert!(Tables::new(low_end, true, true, 1).is_some());
        }
    }
}
