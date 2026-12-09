//! Native guest installation into an exclusively created, disposable disk.
use super::serial_shell::ShellStep;
use super::*;
use td_engine::allocation::Alloc;
use td_engine::cpio::{Entry, Kind};

pub(super) use td_recipe::td_install_qemu_protocol as protocol;

pub(super) const TARGET_DRIVE_ID: &str = "install-target";
const MINIMUM_TARGET_BYTES: u64 = 6 * 1024 * 1024 * 1024;
// Verifying the full deployment fills page cache before kexec allocates its
// pages with __GFP_NORETRY. td-kexec drops the clean page cache and retries
// once on ENOMEM; the room above the 3 GiB payload is a deliberate margin so
// the oracle does not depend on that fallback.
pub(super) const INSTALLED_SYSTEM_MEMORY_MIB: &str = "4096";

/// Only this module can create a writable installation target, in owned scratch.
pub(super) struct TargetDisk {
    pub(super) path: PathBuf,
    read_only: bool,
    sector_size: SectorSize,
    pub(super) bus: DiskBus,
}

impl TargetDisk {
    pub(super) fn attach(
        &self,
        command: &mut Command,
        serial: &str,
        boot_index: Option<u8>,
    ) -> Result<(), String> {
        self.bus.attach(
            command,
            TARGET_DRIVE_ID,
            serial,
            boot_index,
            self.sector_size,
        )
    }

    /// A virtio source disk takes the first virtio name, not an NVMe one.
    fn install_name(&self, source: &str) -> &'static str {
        self.bus
            .name(source == "/dev/vda" && matches!(self.bus, DiskBus::Virtio))
    }

    pub(super) fn fingerprint(&self) -> Result<(u64, String), String> {
        image_fingerprint(&self.path)
    }

    pub(super) fn seed_preservation_canaries(&self) -> Result<(), String> {
        let mut file = OpenOptions::new()
            .write(true)
            .open(&self.path)
            .map_err(|error| format!("open {}: {error}", self.path.display()))?;
        let bytes = b"existing installation target contents\n";
        let len = file
            .metadata()
            .map_err(|error| format!("stat {}: {error}", self.path.display()))?
            .len();
        let end = len.checked_sub(bytes.len() as u64).ok_or_else(|| {
            format!(
                "{} has {len} bytes; canaries require at least {}",
                self.path.display(),
                bytes.len()
            )
        })?;
        for offset in [0, end / 2, end] {
            file.seek(SeekFrom::Start(offset))
                .and_then(|_| file.write_all(bytes))
                .map_err(|error| format!("seed {} at {offset}: {error}", self.path.display()))?;
        }
        file.sync_all()
            .map_err(|error| format!("sync {}: {error}", self.path.display()))
    }

    fn copy_volume_identity(&self, source: &TargetDisk) -> Result<(), String> {
        let mut input = File::open(&source.path).map_err(|error| error.to_string())?;
        // The formatter's fixed GPT profile places the volume after the ESP.
        let offset = td_boot_protocol::PARTITION_ALIGN_BYTES + td_boot_protocol::ESP_BYTES + 65536;
        input
            .seek(SeekFrom::Start(offset))
            .map_err(|error| error.to_string())?;
        let mut superblock = [0; 4096];
        input
            .read_exact(&mut superblock)
            .map_err(|error| error.to_string())?;
        if superblock.get(64..72) != Some(b"_BHRfS_M".as_slice()) {
            return Err("fixture did not find the installed Btrfs superblock".into());
        }
        let mut output = OpenOptions::new()
            .write(true)
            .open(&self.path)
            .map_err(|error| error.to_string())?;
        output
            .seek(SeekFrom::Start(65536))
            .map_err(|error| error.to_string())?;
        output
            .write_all(&superblock)
            .and_then(|()| output.sync_all())
            .map_err(|error| error.to_string())
    }

    /// A new private image `name` in `scratch` holding this one's bytes,
    /// attached as this one is. On a copy-on-write filesystem the kernel
    /// shares the extents rather than copying them.
    pub(super) fn copy_to(&self, scratch: &Path, name: &str) -> Result<Self, String> {
        let path = scratch.join(name);
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("create {}: {e}", path.display()))?;
        let mut input =
            File::open(&self.path).map_err(|e| format!("open {}: {e}", self.path.display()))?;
        std::io::copy(&mut input, &mut output)
            .and_then(|_| output.sync_all())
            .map_err(|e| format!("copy {} to {}: {e}", self.path.display(), path.display()))?;
        Ok(Self {
            path,
            read_only: self.read_only,
            sector_size: self.sector_size,
            bus: self.bus,
        })
    }

    fn create(scratch: &Path, name: &str) -> Result<Self, String> {
        Self::with_capacity(scratch, name, MINIMUM_TARGET_BYTES)
    }

    pub(super) fn with_capacity(scratch: &Path, name: &str, bytes: u64) -> Result<Self, String> {
        let path = scratch.join(name);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("create {}: {e}", path.display()))?;
        file.set_len(bytes)
            .map_err(|e| format!("size {}: {e}", path.display()))?;
        Ok(Self {
            path,
            read_only: false,
            sector_size: SectorSize::Bytes512,
            bus: DiskBus::Virtio,
        })
    }
}

fn writable_media_bytes(source_bytes: u64) -> Result<u64, String> {
    source_bytes
        .max(MINIMUM_TARGET_BYTES)
        .checked_add(511)
        .map(|bytes| bytes & !511)
        .ok_or_else(|| "writable installer fixture capacity overflows sector alignment".into())
}

fn image_fingerprint(path: &Path) -> Result<(u64, String), String> {
    let len = fs::metadata(path)
        .map_err(|error| format!("stat {}: {error}", path.display()))?
        .len();
    let digest = crate::sha256::sha256_file(path)
        .map_err(|error| format!("hash {}: {error}", path.display()))?;
    Ok((len, digest))
}

pub(super) fn target_drive_arg(target: &TargetDisk) -> OsString {
    let protection = if target.read_only { ",readonly=on" } else { "" };
    let mut arg = OsString::from(format!(
        "if=none,format=raw,id={TARGET_DRIVE_ID}{protection},file="
    ));
    let mut bytes = Vec::new();
    for &byte in target.path.as_os_str().as_bytes() {
        if byte == b',' {
            bytes.push(b',');
        }
        bytes.push(byte);
    }
    arg.push(OsString::from_vec(bytes));
    arg
}

const OUTPUTS: &[&str] = &[
    "td-install-qemu-test",
    "linux-x86-64",
    "td-install",
    "td-firstboot",
    "td-init",
    "td-boot",
    "td-kexec",
    "td-btrfs",
    "tzdata",
];

pub(super) fn read(path: &Path) -> Result<Vec<u8>, String> {
    let (file, len) = efi::input(path)?;
    let mut bytes = Vec::new();
    file.take(len + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if bytes.len() as u64 != len {
        return Err(format!("{} changed length", path.display()));
    }
    Ok(bytes)
}

pub(super) fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("create {}: {e}", path.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("write {}: {e}", path.display()))
}

pub(super) type PackedFile = (String, u32, Vec<u8>);

pub(super) fn initramfs<'a>(
    admission: &Alloc,
    base: &[u8],
    common: &'a [PackedFile],
    phase: &str,
    extra: impl IntoIterator<Item = &'a PackedFile, IntoIter: Clone>,
) -> Result<Vec<u8>, String> {
    use td_engine::allocation::{push_in, with_capacity_in};
    let files = common.iter().chain(extra);
    let mut parents = Vec::new();
    let mut count = 1usize;
    for (name, _, _) in files.clone() {
        count = count
            .checked_add(1 + usize::from(phase == "selector\n" && name == "bin/td-init"))
            .ok_or_else(String::new)?;
        let mut parent = Path::new(name).parent();
        while let Some(path) = parent.filter(|path| !path.as_os_str().is_empty()) {
            let name = path.to_str().ok_or("non-UTF-8 fixture parent")?;
            if parents.contains(&name) {
                break;
            }
            push_in(admission, &mut parents, name).map_err(|_| String::new())?;
            parent = path.parent();
        }
    }
    parents.sort_unstable();
    let count = count.checked_add(parents.len()).ok_or_else(String::new)?;
    let mut entries = with_capacity_in(admission, count).map_err(|_| String::new())?;
    let mut push = |entry| push_in(admission, &mut entries, entry).map_err(|_| String::new());
    for name in parents {
        push(Entry {
            name,
            mode: 0o755,
            kind: Kind::Directory,
        })?;
    }
    push(Entry {
        name: "fixture-phase",
        mode: 0o644,
        kind: Kind::File(phase.as_bytes()),
    })?;
    for (name, mode, bytes) in files {
        if phase == "selector\n" && name == "bin/td-init" {
            push(Entry {
                name: "bin/boot-menu",
                mode: *mode,
                kind: Kind::File(bytes),
            })?;
        }
        push(Entry {
            name,
            mode: *mode,
            kind: Kind::File(bytes),
        })?;
    }
    td_engine::cpio::build_prefixed(base, &entries, |size| {
        with_capacity_in(admission, size).map_err(|_| String::new())
    })
}

pub(super) struct LiveInstaller {
    pub(super) kernel: PathBuf,
    pub(super) base: Vec<u8>,
    pub(super) common: Vec<PackedFile>,
    pub(super) extra: Vec<PackedFile>,
}

impl LiveInstaller {
    pub(super) fn load(runner: &RecipeCheckRunner) -> Result<Self, String> {
        let outputs = runner.build_and_stage("td-install-qemu-test", OUTPUTS)?;
        let [probe, linux, installer, firstboot, init, boot, kexec, btrfs, tzdata] =
            outputs.as_slice()
        else {
            return Err("installation fixture output roster mismatch".into());
        };
        let kernel = linux.join("bzImage");
        let base = read(&linux.join("initramfs.cpio"))?;
        let mut common = Vec::new();
        for (name, source) in [
            ("init", probe.join("bin/td-install-qemu-test")),
            ("bin/td-init", init.join("bin/td-init")),
            ("bin/mount", init.join("bin/td-init")),
            ("bin/umount", init.join("bin/td-init")),
            ("bin/losetup", init.join("bin/td-init")),
            ("bin/td-boot", boot.join("bin/td-boot")),
            ("bin/td-kexec", kexec.join("bin/td-kexec")),
        ] {
            common.push((name.to_owned(), 0o755, read(&source)?));
        }
        let mut extra = vec![
            (
                "bin/td-firstboot".into(),
                0o755,
                read(&firstboot.join("bin/td-firstboot"))?,
            ),
            (
                "bin/td-install".into(),
                0o755,
                read(&installer.join("bin/td-install"))?,
            ),
            (
                "bin/mkfs.btrfs".into(),
                0o755,
                read(&btrfs.join("bin/mkfs.btrfs"))?,
            ),
        ];
        let zoneinfo = tzdata.join("share/zoneinfo");
        let catalog = td_recipe::td_install_timezones::Catalog::load(&zoneinfo)
            .map_err(|error| format!("load fixture timezone catalog: {error}"))?;
        for name in ["iso3166.tab", "zone1970.tab"]
            .into_iter()
            .chain(catalog.ids())
        {
            extra.push((
                format!("etc/zoneinfo/{name}"),
                0o644,
                read(&zoneinfo.join(name))?,
            ));
        }
        Ok(Self {
            kernel,
            base,
            common,
            extra,
        })
    }
}

enum FixtureMachine<'a> {
    Qemu(String),
    Native(&'a Path),
}

impl FixtureMachine<'_> {
    fn boot(
        &self,
        admission: &Alloc,
        source: BootSource<'_>,
        plan: BootPlan<'_>,
        root: &Path,
        timeout: Duration,
    ) -> Result<BootResult, String> {
        match self {
            Self::Qemu(qemu) => boot_source(admission, qemu, source, plan, root, timeout),
            Self::Native(vmm) => native::boot(admission, vmm, source, plan, timeout, false),
        }
    }
}

mod native;

pub(crate) fn run(runner: &RecipeCheckRunner) -> Result<(), String> {
    run_fixture(runner, FixtureMachine::Qemu(find_qemu()?))
}

pub(crate) fn run_native(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    run_fixture(runner, FixtureMachine::Native(vmm))
}

type Medium = (&'static str, FirmwareAttachment, &'static str);

/// The installer media for a target bus: case name, attachment and the
/// source device the guest sees. Both runners boot AHCI and NVMe targets
/// from a SATA CD-ROM and USB storage; td-vmm adds a raw virtio source,
/// and boots its virtio targets from the virtio-scsi CD-ROM.
fn installer_media(native: bool, bus: DiskBus) -> [Option<Medium>; 3] {
    let usb = match bus {
        DiskBus::Virtio => None,
        DiskBus::Ahci => Some(("usb", FirmwareAttachment::Usb, "/dev/sdb")),
        DiskBus::Nvme => Some(("usb", FirmwareAttachment::Usb, "/dev/sda")),
    };
    if !native && usb.is_none() {
        return [None, None, None];
    }
    // QEMU's optical drive is q35's SATA CD-ROM.
    let optical = if native && usb.is_some() {
        ("sata", FirmwareAttachment::SataOptical, "/dev/sr0")
    } else {
        ("optical", FirmwareAttachment::Optical, "/dev/sr0")
    };
    let raw = native.then_some(("raw", FirmwareAttachment::NativeRawSource, "/dev/vda"));
    [Some(optical), raw, usb]
}

fn run_fixture(runner: &RecipeCheckRunner, machine: FixtureMachine<'_>) -> Result<(), String> {
    use super::release_delivery::fixture_temp::TempDir;
    let scratch = TempDir::new_in(runner.scratch_dir(), "install").map_err(|e| {
        td_engine::allocation::format_in(
            runner.admission,
            format_args!("create install fixture: {e}"),
        )
        .unwrap_or_default()
    })?;
    let (code, vars_template) = match &machine {
        FixtureMachine::Qemu(qemu) => efi::firmware(qemu)?,
        FixtureMachine::Native(_) => super::native_server::firmware(runner, scratch.path())?,
    };
    let native = matches!(machine, FixtureMachine::Native(_));
    let timeout = installation_timeout(env::var("TD_QEMU_BOOT_TIMEOUT_SECS").ok().as_deref(), 180);
    let label = if native {
        "native-install"
    } else {
        "qemu-install"
    };
    let LiveInstaller {
        kernel,
        base,
        common,
        extra,
    } = LiveInstaller::load(runner)?;
    let installed = initramfs(runner.admission, &base, &common, "installed\n", &[])?;
    let deployment = scratch.path().join("source");
    fs::create_dir(&deployment).map_err(|e| format!("create deployment: {e}"))?;
    write(&deployment.join("bzImage"), &read(&kernel)?)?;
    write(&deployment.join("initramfs.cpio"), &installed)?;
    drop(installed);
    let root = scratch.path().join("root");
    fs::create_dir(&root).map_err(|e| format!("create fixture root: {e}"))?;
    write(&root.join("installed.txt"), b"td installation fixture\n")?;
    let status = runner
        .builder_command()
        .arg("mkfs-erofs")
        .arg(&root)
        .arg(deployment.join("root.erofs"))
        .status()
        .map_err(|e| format!("build fixture EROFS: {e}"))?;
    if !status.success() {
        return Err(format!("fixture EROFS build failed: {status}"));
    }
    let mut manifest = String::from("td-deployment-v1\n");
    for name in ["bzImage", "initramfs.cpio", "root.erofs"] {
        let digest = crate::sha256::sha256_file(&deployment.join(name))
            .map_err(|e| format!("hash {name}: {e}"))?;
        manifest.push_str(&format!("{digest}  {name}\n"));
    }
    write(&deployment.join("manifest"), manifest.as_bytes())?;
    verify_deployment(&deployment)?;
    let id = crate::sha256::sha256_file(&deployment.join("manifest"))
        .map_err(|e| format!("hash manifest: {e}"))?;
    // No volume identity, as the stock template carries none: the guest's
    // `prepare-selector` appends it, and the installed boots read it.
    let selector = initramfs(runner.admission, &base, &common, "selector\n", &[])?;
    write(&scratch.path().join("selector.cpio"), &selector)?;
    drop(selector);
    let payloads: Vec<_> = protocol::MEDIA_FILES
        .iter()
        .map(|(iso_name, name)| (*iso_name, scratch.path().join(name)))
        .collect();
    let live = scratch.path().join("installer.cpio");
    write(
        &live,
        &initramfs(runner.admission, &base, &common, "install\n", &extra)?,
    )?;
    let iso = scratch.path().join("installer.iso");
    media::write_image_with_payloads(&iso, &kernel, &live, &payloads)?;
    let mut volume_ids = std::collections::BTreeSet::new();
    for (bus, sector_size) in [
        (DiskBus::Virtio, SectorSize::Bytes512),
        (DiskBus::Virtio, SectorSize::Bytes4096),
        (DiskBus::Ahci, SectorSize::Bytes512),
        (DiskBus::Nvme, SectorSize::Bytes512),
        (DiskBus::Nvme, SectorSize::Bytes4096),
    ] {
        for (name, attachment, source_device) in installer_media(native, bus).into_iter().flatten()
        {
            let name = format!("{name}-{}-{}", bus.label(), sector_size.bytes());
            let mut target = TargetDisk::create(scratch.path(), &format!("{name}.img"))?;
            target.sector_size = sector_size;
            target.bus = bus;
            let mut install = |case: &str, target: &TargetDisk| -> Result<String, String> {
                let vars = scratch.path().join(format!("{case}-install-vars.fd"));
                efi::copy_input(&vars_template, &vars)?;
                println!("   [{label}] installing through {case} media");
                let result = machine.boot(
                    runner.admission,
                    BootSource::Firmware {
                        code: &code,
                        vars: &vars,
                        attachment,
                        installation_target: Some(target),
                    },
                    plan(&iso, true, protocol::INSTALL_MARKER),
                    scratch.path(),
                    timeout,
                )?;
                let uuid = record_volume_identity(&result, target, source_device, &mut volume_ids)?;
                require_installation(&result, &uuid, source_device, target)?;
                require_live_reports(
                    &result,
                    target,
                    source_device,
                    &iso,
                    true,
                    InventoryBefore::Fresh,
                    Some(&id),
                )?;
                require(
                    &result,
                    &format!("{} {}", protocol::SECTOR_BYTES_MARKER, sector_size.bytes()),
                    "target sector geometry",
                )?;
                Ok(uuid)
            };
            let uuid = install(&name, &target)?;
            if native
                && matches!(bus, DiskBus::Virtio)
                && matches!(attachment, FirmwareAttachment::Optical)
                && matches!(sector_size, SectorSize::Bytes512)
            {
                let fresh = TargetDisk::create(scratch.path(), "second-install.img")?;
                install("second-optical-virtio-512", &fresh)?;
            }
            let mut duplicate =
                TargetDisk::create(scratch.path(), &format!("{name}-duplicate.img"))?;
            duplicate.sector_size = sector_size;
            duplicate.bus = bus;
            duplicate.copy_volume_identity(&target)?;
            let vars = scratch.path().join(format!("{name}-duplicate-vars.fd"));
            efi::copy_input(&vars_template, &vars)?;
            let refused = concat!(
                "TD-INSTALL-REFUSED: volume resolution failed: ",
                "td-boot: ambiguous td volume identity"
            );
            println!("   [{label}] refusing duplicate volume identity before selection");
            let result = machine.boot(
                runner.admission,
                BootSource::Firmware {
                    code: &code,
                    vars: &vars,
                    attachment: FirmwareAttachment::InstalledFixtureReordered,
                    installation_target: Some(&duplicate),
                },
                target_plan(&target, protocol::REFUSAL_COMPLETE_MARKER),
                scratch.path(),
                timeout,
            )?;
            require(
                &result,
                protocol::REFUSAL_COMPLETE_MARKER,
                "refusal completion",
            )?;
            require(&result, refused, "duplicate volume refusal")?;
            if result.evidence.selected_current || result.evidence.selected_previous {
                return Err("ambiguous volume reached deployment selection".into());
            }
            for (count, marker) in [
                (1, protocol::FIRST_BOOT_MARKER),
                (2, protocol::SECOND_BOOT_MARKER),
            ] {
                let decoy = if count == 2 {
                    let mut disk =
                        TargetDisk::create(scratch.path(), &format!("{name}-decoy.img"))?;
                    disk.sector_size = sector_size;
                    disk.bus = bus;
                    Some(disk)
                } else {
                    None
                };
                let vars = scratch.path().join(format!("{name}-boot-{count}-vars.fd"));
                efi::copy_input(&vars_template, &vars)?;
                println!("   [{label}] cold installed boot {count}, {name} media detached");
                let expected = format!("{marker} {id}");
                let result = machine.boot(
                    runner.admission,
                    BootSource::Firmware {
                        code: &code,
                        vars: &vars,
                        attachment: if count == 2 {
                            FirmwareAttachment::InstalledFixtureReordered
                        } else {
                            FirmwareAttachment::InstalledFixture
                        },
                        installation_target: decoy.as_ref(),
                    },
                    target_plan(&target, &expected),
                    scratch.path(),
                    timeout,
                )?;
                let expected_device = format!("/dev/{}", partition_name(bus.name(count == 2), 2));
                validate_fixture_boot(&result, &expected, &uuid, &expected_device, &id)?;
            }
        }
    }
    if native && volume_ids.len() != 14 {
        return Err("native-install requires fourteen independent volume identities".into());
    }
    let interrupted_live = scratch.path().join("interrupted.cpio");
    write(
        &interrupted_live,
        &initramfs(runner.admission, &base, &common, "interrupt\n", &extra)?,
    )?;
    let interrupted_iso = scratch.path().join("interrupted.iso");
    media::write_image_with_payloads(&interrupted_iso, &kernel, &interrupted_live, &payloads)?;
    let kernel_bytes = fs::metadata(&kernel)
        .map_err(|error| error.to_string())?
        .len();
    let (name, attachment, source_device) = if native {
        ("optical", FirmwareAttachment::Optical, "/dev/sr0")
    } else {
        ("usb", FirmwareAttachment::Usb, "/dev/sda")
    };
    let target = TargetDisk::create(scratch.path(), &format!("interrupted-{name}.img"))?;
    let boot = |phase: &str, source: &Path, attachment, live: bool, marker: &str| {
        let vars = scratch
            .path()
            .join(format!("interrupted-{name}-{phase}-vars.fd"));
        efi::copy_input(&vars_template, &vars)?;
        machine.boot(
            runner.admission,
            BootSource::Firmware {
                code: &code,
                vars: &vars,
                attachment,
                installation_target: if live { Some(&target) } else { None },
            },
            plan(source, live, marker),
            scratch.path(),
            timeout,
        )
    };
    println!("   [{label}] interrupting mounted publication through {name} media");
    let interrupted = boot(
        "copy",
        &interrupted_iso,
        attachment,
        true,
        protocol::INTERRUPTED_MARKER,
    )?;
    let uuid = record_volume_identity(&interrupted, &target, source_device, &mut volume_ids)?;
    validate_interruption(&interrupted, kernel_bytes, &uuid, source_device)?;
    require_live_reports(
        &interrupted,
        &target,
        source_device,
        &interrupted_iso,
        true,
        InventoryBefore::Fresh,
        Some(&id),
    )?;
    println!("   [{label}] refusing an incomplete installation, {name} media detached");
    let refused = format!(
        "{} /bin/td-boot failed: exit status: 1",
        protocol::REFUSED_PREFIX
    );
    let broken = boot(
        "refuse",
        &target.path,
        FirmwareAttachment::InstalledFixture,
        false,
        protocol::REFUSAL_COMPLETE_MARKER,
    )?;
    validate_interrupted_boot(&broken, &refused, &uuid)?;
    println!("   [{label}] reinstalling after interrupted publication through {name} media");
    let repaired = boot("repair", &iso, attachment, true, protocol::INSTALL_MARKER)?;
    let uuid = record_volume_identity(&repaired, &target, source_device, &mut volume_ids)?;
    require_installation(&repaired, &uuid, source_device, &target)?;
    require_live_reports(
        &repaired,
        &target,
        source_device,
        &iso,
        true,
        InventoryBefore::Reinstall,
        Some(&id),
    )?;
    let expected = format!("{} {id}", protocol::FIRST_BOOT_MARKER);
    let installed = boot(
        "reboot",
        &target.path,
        FirmwareAttachment::InstalledFixture,
        false,
        &expected,
    )?;
    validate_fixture_boot(&installed, &expected, &uuid, "/dev/vda2", &id)?;
    let refuse = |case: &str,
                  image: &Path,
                  bytes: u64,
                  read_only: bool,
                  source_id: Option<&str>|
     -> Result<BootResult, String> {
        let mut target =
            TargetDisk::with_capacity(scratch.path(), &format!("{case}-{name}.img"), bytes)?;
        target.seed_preservation_canaries()?;
        let before = target.fingerprint()?;
        target.read_only = read_only;
        let vars = scratch.path().join(format!("{case}-{name}-vars.fd"));
        efi::copy_input(&vars_template, &vars)?;
        println!("   [{label}] checking {case} refusal through {name} media");
        let result = machine.boot(
            runner.admission,
            BootSource::Firmware {
                code: &code,
                vars: &vars,
                attachment,
                installation_target: Some(&target),
            },
            refusal_plan(image),
            scratch.path(),
            timeout,
        )?;
        if target.fingerprint()? != before {
            return Err(format!(
                "{case} {name} refusal changed the destination\n{}",
                tail(&result.console, 80)
            ));
        }
        require_live_reports(
            &result,
            &target,
            source_device,
            image,
            false,
            InventoryBefore::Fresh,
            source_id,
        )?;
        Ok(result)
    };
    for (case, bytes, read_only, diagnostic) in [
        (
            "undersized",
            td_boot_protocol::ESP_BYTES,
            false,
            "destination is too small",
        ),
        (
            "read-only",
            MINIMUM_TARGET_BYTES,
            true,
            "td-install: Operation not permitted (os error 1)",
        ),
    ] {
        let result = refuse(case, &iso, bytes, read_only, None)?;
        validate_target_refusal(&result, source_device, diagnostic)?;
    }
    let limited_live = scratch.path().join("limited-scratch.cpio");
    write(
        &limited_live,
        &initramfs(
            runner.admission,
            &base,
            &common,
            "install-scratch\n",
            &extra,
        )?,
    )?;
    let limited_iso = scratch.path().join("limited-scratch.iso");
    media::write_image_with_payloads(&limited_iso, &kernel, &limited_live, &payloads)?;
    let refused = refuse(
        "scratch",
        &limited_iso,
        MINIMUM_TARGET_BYTES,
        false,
        Some(&id),
    )?;
    validate_scratch_refusal(&refused, source_device)?;

    // Retain the authentic manifest and replace only one payload.
    let corrupt_root = scratch.path().join("corrupt-root.erofs");
    write(&corrupt_root, b"tampered installation payload\n")?;
    let mut corrupt_payloads = payloads.clone();
    let root_payload = corrupt_payloads
        .iter_mut()
        .find(|(name, _)| *name == "ROOT.EROFS")
        .ok_or("installation media has no root payload")?;
    root_payload.1 = corrupt_root;
    let corrupt_iso = scratch.path().join("corrupt-root.iso");
    media::write_image_with_payloads(&corrupt_iso, &kernel, &live, &corrupt_payloads)?;
    let refused = refuse(
        "corrupt-root",
        &corrupt_iso,
        MINIMUM_TARGET_BYTES,
        false,
        None,
    )?;
    require(
        &refused,
        protocol::REFUSAL_COMPLETE_MARKER,
        "refusal completion",
    )?;
    require(
        &refused,
        &format!("{} {source_device}", protocol::MEDIA_MARKER),
        "refused media access",
    )?;
    if !refused.console.lines().any(|line| {
        line.strip_prefix(protocol::REFUSED_PREFIX)
            .is_some_and(|rest| rest.starts_with(' '))
    }) || !refused.console.contains("root.erofs hash mismatch:")
        || refused.console.contains(protocol::INSTALL_MARKER)
    {
        return Err(format!(
            "corrupt-root {name} fixture did not prove root.erofs hash mismatch\n{}",
            tail(&refused.console, 80)
        ));
    }
    let FixtureMachine::Native(vmm) = machine else {
        println!("PASS: optical/USB NVMe installations on 512-byte and 4Kn disks, optical/USB AHCI installations on 512-byte disks, USB interruption recovery and refusals");
        return Ok(());
    };
    let protected_live = scratch.path().join("protected-media.cpio");
    write(
        &protected_live,
        &initramfs(runner.admission, &base, &common, "protect-media\n", &extra)?,
    )?;
    let protected_iso = scratch.path().join("protected-media.iso");
    media::write_image_with_payloads(&protected_iso, &kernel, &protected_live, &payloads)?;
    // Model flashing an ISO onto a larger thumbdrive, with usable geometry.
    let medium = OpenOptions::new()
        .write(true)
        .open(&protected_iso)
        .map_err(|error| format!("open private writable installer image: {error}"))?;
    let bytes = writable_media_bytes(medium.metadata().map_err(|error| error.to_string())?.len())?;
    medium
        .set_len(bytes)
        .and_then(|()| medium.sync_all())
        .map_err(|error| format!("pad private writable installer image: {error}"))?;
    drop(medium);
    let target = TargetDisk::create(scratch.path(), "protected-media-target.img")?;
    target.seed_preservation_canaries()?;
    let source_before = image_fingerprint(&protected_iso)?;
    if !candidate_geometry(source_before.0, 512) {
        return Err("writable installer fixture must fit the ordinary destination geometry".into());
    }
    let target_before = target.fingerprint()?;
    println!("   [native-install] checking formatter refusals on mounted writable source media");
    let protected = native::boot_writable_source(
        runner.admission,
        vmm,
        &kernel,
        &protected_live,
        &protected_iso,
        &target,
        timeout,
    )?;
    if image_fingerprint(&protected_iso)? != source_before {
        return Err("writable-media claim test changed the source image".into());
    }
    if target.fingerprint()? != target_before {
        return Err("writable-media claim test changed the destination image".into());
    }
    validate_media_protection(&protected)?;
    validate_live_reports(
        &protected,
        &InventoryExpected {
            target_bytes: target_before.0,
            source_bytes: source_before.0,
            source_read_only: false,
            sector_bytes: 512,
            read_only: false,
            source_name: "vda",
            target_name: "vdb",
            before: InventoryBefore::Fresh,
        },
        false,
        false,
        None,
    )?;
    println!(
        "PASS: native optical and raw disk installation on 512-byte and 4Kn virtio and NVMe disks and 512-byte AHCI disks, also from USB storage, UUID binding, persistent reordered boots, interruption recovery and refusals. The mounted writable source refused all formatters and released its claim after unmount. Both disks retained their contents."
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum InventoryBefore {
    Fresh,
    Reinstall,
}

struct InventoryExpected<'a> {
    target_bytes: u64,
    source_bytes: u64,
    source_read_only: bool,
    sector_bytes: u64,
    read_only: bool,
    source_name: &'a str,
    target_name: &'a str,
    before: InventoryBefore,
}

#[derive(Debug, Eq, PartialEq)]
struct InventoryIdentity {
    target_number: String,
    target_sequence: u64,
    source_number: String,
    source_sequence: u64,
}

fn report_field<'a>(
    value: &'a td_engine::json::Json,
    name: &str,
) -> Result<&'a td_engine::json::Json, String> {
    let td_engine::json::Json::Obj(fields) = value else {
        return Err("report value is not an object".into());
    };
    let mut found = fields.iter().filter(|(key, _)| key == name);
    let (_, value) = found.next().ok_or_else(|| format!("report lacks {name}"))?;
    if found.next().is_some() {
        return Err(format!("report duplicates {name}"));
    }
    Ok(value)
}

fn report_number(value: &td_engine::json::Json, name: &str) -> Result<u64, String> {
    let td_engine::json::Json::Num(number) = report_field(value, name)? else {
        return Err(format!("report {name} is not an integer"));
    };
    number
        .parse()
        .map_err(|_| format!("report {name} is not an unsigned integer"))
}

fn report_expect_field(
    value: &td_engine::json::Json,
    subject: &str,
    field: &str,
    expected: &td_engine::json::Json,
) -> Result<(), String> {
    let actual = report_field(value, field).map_err(|error| format!("{subject}: {error}"))?;
    if actual != expected {
        return Err(format!(
            "report {subject}.{field}: expected {expected:?}, observed {actual:?}"
        ));
    }
    Ok(())
}

fn report_expect_number(
    value: &td_engine::json::Json,
    subject: &str,
    field: &str,
    expected: u64,
) -> Result<(), String> {
    let actual = report_number(value, field).map_err(|error| format!("{subject}: {error}"))?;
    if actual != expected {
        return Err(format!(
            "report {subject}.{field}: expected {expected}, observed {actual}"
        ));
    }
    Ok(())
}

fn diagnostic_document(text: &str, limit: usize) -> Result<td_engine::json::Json, String> {
    if text.len() >= limit {
        return Err("report exceeds fixture byte limit".into());
    }
    // Bound nesting before entering the shared recursive JSON parser.
    const MAX_REPORT_DEPTH: usize = 8;
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for byte in text.bytes() {
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
        } else {
            match byte {
                b'"' => quoted = true,
                b'{' | b'[' => {
                    depth += 1;
                    if depth > MAX_REPORT_DEPTH {
                        return Err("report nesting exceeds fixture limit".into());
                    }
                }
                b'}' | b']' => depth = depth.checked_sub(1).ok_or("unbalanced report JSON")?,
                _ => {}
            }
        }
    }
    td_engine::json::parse(text).map_err(|error| format!("invalid report JSON: {error}"))
}

fn diagnostic_frame(
    console: &str,
    marker: &str,
    limit: usize,
) -> Result<td_engine::json::Json, String> {
    let prefix = format!("{marker} ");
    let mut lines = console.lines().filter(|line| line.starts_with(marker));
    let line = lines.next().ok_or_else(|| format!("missing {marker}"))?;
    if lines.next().is_some() {
        return Err(format!("duplicate {marker}"));
    }
    let line = line
        .strip_prefix(&prefix)
        .ok_or_else(|| format!("malformed {marker} prefix"))?;
    let (length, payload) = line.split_once(' ').ok_or("report lacks byte framing")?;
    let length = length
        .parse::<usize>()
        .map_err(|_| "invalid report byte length")?;
    if length >= limit {
        return Err("report exceeds fixture byte limit".into());
    }
    let json = payload.get(..length).ok_or("truncated report bytes")?;
    diagnostic_document(json, limit)
}

fn inventory_snapshot(
    console: &str,
    marker: &str,
    expected: &InventoryExpected<'_>,
    partitioned: bool,
) -> Result<InventoryIdentity, String> {
    use td_engine::json::Json;
    let document = diagnostic_frame(console, marker, protocol::MAX_INVENTORY_BYTES)?;
    if report_number(&document, "version")? != 1
        || report_field(&document, "scope")?.as_str() != Some("inventory-only")
    {
        return Err("inventory has the wrong version or scope".into());
    }
    let devices = report_field(&document, "devices")?
        .as_arr()
        .ok_or("inventory devices is not an array")?;
    let mut by_name = std::collections::BTreeMap::new();
    let mut numbers = std::collections::BTreeSet::new();
    let mut target_partitions = 0usize;
    for device in devices {
        let name = report_field(device, "name")?
            .as_str()
            .ok_or("inventory device name is not text")?;
        let number = report_field(device, "device_number")?
            .as_str()
            .ok_or("inventory device number is not text")?;
        if !numbers.insert(number) {
            return Err(format!(
                "inventory {name}.device_number duplicates {number}"
            ));
        }
        match report_field(device, "parent")? {
            Json::Null => {}
            Json::Str(parent) => {
                if parent == expected.target_name {
                    target_partitions += 1;
                }
            }
            _ => return Err(format!("inventory {name}.parent is not text or null")),
        }
        if by_name.insert(name, device).is_some() {
            return Err("inventory duplicates a device name".into());
        }
    }
    let target = by_name
        .get(expected.target_name)
        .ok_or("inventory lacks the fixture target")?;
    let source = by_name
        .get(expected.source_name)
        .ok_or("inventory lacks the source media")?;
    for (name, device, capacity, read_only) in [
        (
            expected.target_name,
            target,
            expected.target_bytes,
            expected.read_only,
        ),
        (
            expected.source_name,
            source,
            expected.source_bytes,
            expected.source_read_only,
        ),
    ] {
        report_expect_number(device, name, "capacity_bytes", capacity)?;
        report_expect_field(device, name, "read_only", &Json::Bool(read_only))?;
        report_expect_field(device, name, "parent", &Json::Null)?;
        report_expect_field(device, name, "partition_number", &Json::Null)?;
    }
    let target_disk = report_field(target, "disk")?;
    let source_disk = report_field(source, "disk")?;
    report_expect_number(
        target_disk,
        &format!("{}.disk", expected.target_name),
        "logical_sector_bytes",
        expected.sector_bytes,
    )?;
    report_expect_field(
        target_disk,
        &format!("{}.disk", expected.target_name),
        "serial",
        &Json::Str(protocol::TARGET_SERIAL.into()),
    )?;
    report_expect_number(
        source_disk,
        &format!("{}.disk", expected.source_name),
        "logical_sector_bytes",
        if expected.source_name == "sr0" {
            2048
        } else {
            512
        },
    )?;
    let identity = InventoryIdentity {
        target_number: report_field(target, "device_number")?
            .as_str()
            .ok_or("missing target device number")?
            .into(),
        target_sequence: report_number(target_disk, "sequence")?,
        source_number: report_field(source, "device_number")?
            .as_str()
            .ok_or("missing source device number")?
            .into(),
        source_sequence: report_number(source_disk, "sequence")?,
    };
    if identity.target_sequence == 0
        || identity.source_sequence == 0
        || identity.target_number == identity.source_number
    {
        return Err(format!(
            "inventory has invalid whole-disk identities: {identity:?}"
        ));
    }
    if !partitioned && matches!(expected.before, InventoryBefore::Fresh) && target_partitions != 0 {
        return Err(format!(
            "inventory fresh {} has {target_partitions} partitions",
            expected.target_name
        ));
    }
    if partitioned {
        let disk_sectors = expected
            .target_bytes
            .checked_div(expected.sector_bytes)
            .ok_or("invalid fixture target sector size")?;
        let last_usable = td_engine::gpt::last_usable_lba(expected.sector_bytes, disk_sectors)?;
        let volume_bytes = last_usable
            .checked_add(1)
            .and_then(|end| end.checked_mul(expected.sector_bytes))
            .and_then(|end| end.checked_sub(td_boot_protocol::PARTITION_ALIGN_BYTES))
            .and_then(|end| end.checked_sub(td_boot_protocol::ESP_BYTES))
            .filter(|bytes| *bytes >= td_boot_protocol::MIN_VOLUME_BYTES)
            .ok_or("invalid fixture volume capacity")?;
        if target_partitions != 2 {
            return Err(format!(
                "inventory {}: expected two target partitions, observed {target_partitions}",
                expected.target_name
            ));
        }
        for number in 1..=2 {
            let name = partition_name(expected.target_name, number);
            let partition = by_name
                .get(name.as_str())
                .ok_or_else(|| format!("inventory lacks {name} after formatting"))?;
            report_expect_field(
                partition,
                &name,
                "parent",
                &Json::Str(expected.target_name.into()),
            )?;
            report_expect_number(partition, &name, "partition_number", number)?;
            report_expect_field(partition, &name, "disk", &Json::Null)?;
            report_expect_field(partition, &name, "read_only", &Json::Bool(false))?;
            report_expect_number(
                partition,
                &name,
                "capacity_bytes",
                if number == 1 {
                    td_boot_protocol::ESP_BYTES
                } else {
                    volume_bytes
                },
            )?;
        }
    }
    Ok(identity)
}

fn validate_inventories(
    console: &str,
    expected: &InventoryExpected<'_>,
    partitioned: bool,
) -> Result<(), String> {
    let before = inventory_snapshot(console, protocol::INVENTORY_BEFORE_MARKER, expected, false)?;
    if partitioned {
        let after = inventory_snapshot(console, protocol::INVENTORY_AFTER_MARKER, expected, true)?;
        if before != after {
            return Err(format!(
                "inventory whole-disk identity changed: before {before:?}, after {after:?}"
            ));
        }
    } else if console
        .lines()
        .any(|line| line.starts_with(protocol::INVENTORY_AFTER_MARKER))
    {
        return Err("refusal unexpectedly reported a formatted inventory".into());
    }
    Ok(())
}

fn validate_preview(
    console: &str,
    capacity: u64,
    sector: u64,
    partitioned: bool,
) -> Result<(), String> {
    if !partitioned {
        if console
            .lines()
            .any(|line| line.starts_with(protocol::PREVIEW_MARKER))
        {
            return Err("refusal unexpectedly reported a layout preview".into());
        }
        return Ok(());
    }
    if !matches!(sector, 512 | 4096) || !capacity.is_multiple_of(sector) {
        return Err("invalid preview oracle geometry".into());
    }
    let document = diagnostic_frame(
        console,
        protocol::PREVIEW_MARKER,
        protocol::MAX_PREVIEW_BYTES,
    )?;
    report_expect_number(&document, "layout-preview", "version", 1)?;
    report_expect_field(
        &document,
        "layout-preview",
        "scope",
        &td_engine::json::Json::Str("layout-preview".into()),
    )?;
    report_expect_number(&document, "layout-preview", "logical_sector_bytes", sector)?;
    report_expect_number(&document, "layout-preview", "capacity_bytes", capacity)?;
    let parts = report_field(&document, "partitions")?
        .as_arr()
        .ok_or("preview partitions is not an array")?;
    if parts.len() != 2 {
        return Err("preview must describe exactly two partitions".into());
    }
    let esp_start = td_boot_protocol::PARTITION_ALIGN_BYTES / sector;
    let volume_start =
        (td_boot_protocol::PARTITION_ALIGN_BYTES + td_boot_protocol::ESP_BYTES) / sector;
    let last = td_engine::gpt::last_usable_lba(sector, capacity / sector)?;
    for (part, (number, purpose, start, end)) in parts.iter().zip([
        (1, "efi-system", esp_start, volume_start - 1),
        (2, "system-volume", volume_start, last),
    ]) {
        let bytes = end
            .checked_sub(start)
            .and_then(|v| v.checked_add(1))
            .and_then(|v| v.checked_mul(sector))
            .ok_or("invalid preview oracle partition range")?;
        report_expect_field(
            part,
            purpose,
            "purpose",
            &td_engine::json::Json::Str(purpose.into()),
        )?;
        let offset = start
            .checked_mul(sector)
            .ok_or("preview oracle offset overflow")?;
        for (field, expected) in [
            ("number", number),
            ("start_lba", start),
            ("end_lba", end),
            ("offset_bytes", offset),
            ("capacity_bytes", bytes),
        ] {
            report_expect_number(part, purpose, field, expected)?;
        }
    }
    Ok(())
}

fn candidate_geometry(capacity: u64, sector: u64) -> bool {
    if !matches!(sector, 512 | 4096) || !capacity.is_multiple_of(sector) {
        return false;
    }
    // The fixed ESP begins at one alignment unit in both supported geometries.
    let prefix = td_boot_protocol::PARTITION_ALIGN_BYTES + td_boot_protocol::ESP_BYTES;
    td_engine::gpt::last_usable_lba(sector, capacity / sector)
        .ok()
        .and_then(|last| last.checked_add(1))
        .and_then(|end| end.checked_mul(sector))
        .and_then(|end| end.checked_sub(prefix))
        .is_some_and(|bytes| bytes >= td_boot_protocol::MIN_VOLUME_BYTES)
}

fn validate_candidates(
    console: &str,
    expected: &InventoryExpected<'_>,
    partitioned: bool,
) -> Result<(), String> {
    let inventory = diagnostic_frame(
        console,
        protocol::INVENTORY_BEFORE_MARKER,
        protocol::MAX_INVENTORY_BYTES,
    )?;
    let target = report_field(&inventory, "devices")?
        .as_arr()
        .ok_or("inventory devices is not an array")?
        .iter()
        .find(|device| {
            report_field(device, "name")
                .ok()
                .and_then(|name| name.as_str())
                == Some(expected.target_name)
        })
        .ok_or("candidate comparison lacks target inventory")?;
    for (marker, required, available) in [
        (
            protocol::CANDIDATES_BEFORE_MARKER,
            true,
            !expected.read_only && candidate_geometry(expected.target_bytes, expected.sector_bytes),
        ),
        (protocol::CANDIDATES_HELD_MARKER, partitioned, false),
        (protocol::CANDIDATES_MOUNTED_MARKER, partitioned, false),
    ] {
        if !required {
            if console.lines().any(|line| line.starts_with(marker)) {
                return Err(format!("unexpected {marker} on refused installation"));
            }
            continue;
        }
        let document = diagnostic_frame(console, marker, protocol::MAX_INVENTORY_BYTES)?;
        if report_number(&document, "version")? != 1
            || report_field(&document, "scope")?.as_str() != Some("candidate-only")
        {
            return Err(format!("{marker}: wrong version or scope"));
        }
        let devices = report_field(&document, "devices")?
            .as_arr()
            .ok_or("candidate devices is not an array")?;
        // This fixture has exactly one supported writable target; all other
        // devices must be absent, including the installation medium.
        if available {
            if devices.len() != 1 || devices.first() != Some(target) {
                return Err(format!(
                    "{marker}: expected only the unchanged target inventory"
                ));
            }
        } else if !devices.is_empty() {
            return Err(format!("{marker}: expected no destination candidates"));
        }
    }
    Ok(())
}

fn validate_candidate_record(console: &str, attempted: bool) -> Result<(), String> {
    let count = console
        .lines()
        .filter(|line| super::reports_marker(line, protocol::CANDIDATE_RECORD_MARKER))
        .count();
    if count == usize::from(attempted) {
        Ok(())
    } else {
        Err(format!(
            "binary candidate record: expected {} guest verdict(s), saw {count}",
            usize::from(attempted)
        ))
    }
}

fn validate_plan_observation(
    console: &str,
    expected: &InventoryExpected<'_>,
    partitioned: bool,
    attempted: bool,
    source_id: Option<&str>,
) -> Result<(), String> {
    if !attempted {
        if console.lines().any(|line| {
            line.starts_with(protocol::PLAN_OBSERVATION_MARKER)
                || super::reports_marker(line, protocol::PLAN_STALE_MARKER)
                || super::reports_marker(line, protocol::PLAN_BUSY_MARKER)
                || line.starts_with(protocol::SOURCE_PLAN_OBSERVATION_MARKER)
                || super::reports_marker(line, protocol::SOURCE_PLAN_STALE_MARKER)
                || super::reports_marker(line, protocol::SOURCE_PLAN_BUSY_MARKER)
                || super::reports_marker(line, protocol::SOURCE_PLAN_CLAIM_MARKER)
        }) {
            return Err("plan observation ran for an unavailable target".into());
        }
        return Ok(());
    }
    let document = diagnostic_frame(console, protocol::PLAN_OBSERVATION_MARKER, 256)?;
    if report_number(&document, "version")? != 1 {
        return Err("plan observation report version differs".into());
    }
    if report_field(&document, "scope")?.as_str() != Some("plan-observation-only") {
        return Err("plan observation report scope differs".into());
    }
    if report_field(&document, "destination")?.as_str() != Some(expected.target_name) {
        return Err("plan observation did not name the reviewed target".into());
    }
    if let Some(expected_id) = source_id {
        let source = diagnostic_frame(console, protocol::SOURCE_PLAN_OBSERVATION_MARKER, 256)?;
        if report_number(&source, "version")? != 1
            || report_field(&source, "scope")?.as_str() != Some("held-source-plan-observation-only")
        {
            return Err("source plan observation has wrong version or scope".into());
        }
        if report_field(&source, "destination")?.as_str() != Some(expected.target_name) {
            return Err("source plan report differs from reviewed target".into());
        }
        if report_field(&source, "deployment")?.as_str() != Some(expected_id) {
            return Err("source plan report differs from fixture manifest ID".into());
        }
        if console
            .lines()
            .filter(|line| super::reports_marker(line, protocol::SOURCE_PLAN_STALE_MARKER))
            .count()
            != 1
        {
            return Err("stale source plan refusal has no unique completion marker".into());
        }
        if console
            .lines()
            .filter(|line| super::reports_marker(line, protocol::SOURCE_PLAN_CLAIM_MARKER))
            .count()
            != 1
        {
            return Err("source plan validation has no unique held-claim probe marker".into());
        }
        if console
            .lines()
            .filter(|line| super::reports_marker(line, protocol::SOURCE_PLAN_BUSY_MARKER))
            .count()
            != usize::from(partitioned)
        {
            return Err("busy source plan refusal has an unexpected completion marker".into());
        }
    } else if console.lines().any(|line| {
        line.starts_with(protocol::SOURCE_PLAN_OBSERVATION_MARKER)
            || super::reports_marker(line, protocol::SOURCE_PLAN_STALE_MARKER)
            || super::reports_marker(line, protocol::SOURCE_PLAN_BUSY_MARKER)
            || super::reports_marker(line, protocol::SOURCE_PLAN_CLAIM_MARKER)
    }) {
        return Err("source plan observation ran without a validated source".into());
    }
    if console
        .lines()
        .filter(|line| super::reports_marker(line, protocol::PLAN_STALE_MARKER))
        .count()
        != 1
    {
        return Err("stale plan refusal has no unique completion marker".into());
    }
    if console
        .lines()
        .filter(|line| super::reports_marker(line, protocol::PLAN_BUSY_MARKER))
        .count()
        != usize::from(partitioned)
    {
        return Err("busy plan refusal has an unexpected completion marker".into());
    }
    Ok(())
}

fn require_live_reports(
    result: &BootResult,
    target: &TargetDisk,
    source_device: &str,
    iso: &Path,
    partitioned: bool,
    before: InventoryBefore,
    source_id: Option<&str>,
) -> Result<(), String> {
    let expected = InventoryExpected {
        target_bytes: fs::metadata(&target.path)
            .map_err(|error| error.to_string())?
            .len(),
        source_bytes: fs::metadata(iso).map_err(|error| error.to_string())?.len(),
        source_read_only: true,
        sector_bytes: target.sector_size.bytes(),
        read_only: target.read_only,
        source_name: source_device
            .strip_prefix("/dev/")
            .ok_or("invalid fixture media path")?,
        target_name: target.install_name(source_device),
        before,
    };
    let plan_expected =
        !target.read_only && expected.target_bytes >= protocol::PLAN_PROBE_MINIMUM_SECTORS * 512;
    validate_live_reports(result, &expected, partitioned, plan_expected, source_id)
}

fn validate_live_reports(
    result: &BootResult,
    expected: &InventoryExpected<'_>,
    partitioned: bool,
    plan_expected: bool,
    source_id: Option<&str>,
) -> Result<(), String> {
    validate_preview(
        &result.console,
        expected.target_bytes,
        expected.sector_bytes,
        partitioned,
    )
    .map_err(|error| {
        format!(
            "installer layout preview: {error}\n{}",
            tail(&result.console, 80)
        )
    })?;
    validate_storage_reports(
        &result.console,
        expected,
        partitioned,
        plan_expected,
        source_id,
    )
    .map_err(|error| {
        format!(
            "installer storage reports: {error}\n{}",
            tail(&result.console, 80)
        )
    })
}

fn validate_storage_reports(
    console: &str,
    expected: &InventoryExpected<'_>,
    partitioned: bool,
    plan_expected: bool,
    source_id: Option<&str>,
) -> Result<(), String> {
    validate_inventories(console, expected, partitioned)
        .and_then(|()| validate_candidates(console, expected, partitioned))
        .and_then(|()| validate_candidate_record(console, plan_expected))
        .and_then(|()| {
            validate_plan_observation(console, expected, partitioned, plan_expected, source_id)
        })
}

fn refusal_plan(image: &Path) -> BootPlan<'_> {
    plan(image, true, protocol::REFUSAL_COMPLETE_MARKER)
}

fn validate_media_protection(result: &BootResult) -> Result<(), String> {
    let media = format!("{} /dev/vda", protocol::MEDIA_MARKER);
    require(result, &media, "read-only payload access")?;
    let media_records: Vec<_> = result
        .console
        .lines()
        .map(str::trim_end)
        .filter(|line| line.starts_with(protocol::MEDIA_MARKER))
        .collect();
    require(
        result,
        protocol::MEDIA_BUSY_MARKER,
        "mounted source formatter refusals",
    )?;
    require(
        result,
        protocol::MEDIA_RELEASED_MARKER,
        "released source exclusive claim",
    )?;
    let sequence: Vec<_> = result
        .console
        .lines()
        .map(str::trim_end)
        .filter(|line| {
            super::reports_marker(line, protocol::MEDIA_BUSY_MARKER)
                || super::reports_marker(line, protocol::MEDIA_RELEASED_MARKER)
        })
        .collect();
    if !super::reports_markers(
        &sequence,
        &[protocol::MEDIA_BUSY_MARKER, protocol::MEDIA_RELEASED_MARKER],
    ) || !super::reports_markers(&media_records, &[media.as_str()])
        || !result.evidence.target
        || !result.marker_killed
        || result.exited_clean
        || result.evidence.selected_current
        || result.evidence.selected_previous
        || [
            protocol::PARTITIONS_MARKER,
            protocol::DIRECT_MARKER,
            protocol::INSTALL_MARKER,
            protocol::REFUSED_PREFIX,
            protocol::REFUSAL_COMPLETE_MARKER,
        ]
        .iter()
        .any(|marker| result.console.contains(marker))
    {
        return Err(format!(
            "writable media protection failed: {}\n{}",
            result.reason,
            tail(&result.console, 80)
        ));
    }
    Ok(())
}

/// What td-btrfs reports when the bounded scratch cannot hold the image:
/// its first write, the 2 MiB wipe at the image's start, with its errno.
const SCRATCH_DIAGNOSTIC: &str = "write of 2097152 bytes at 0 failed: No space left on device";

fn validate_scratch_refusal(result: &BootResult, source_device: &str) -> Result<(), String> {
    require(
        result,
        protocol::SCRATCH_LIMIT_MARKER,
        "bounded scratch mount",
    )?;
    require(
        result,
        protocol::SCRATCH_EXHAUSTED_MARKER,
        "scratch ENOSPC probe",
    )?;
    validate_target_refusal(result, source_device, SCRATCH_DIAGNOSTIC)?;
    if !result
        .console
        .contains("/bin/mkfs.btrfs failed on the scratch image")
    {
        return Err(format!(
            "scratch refusal did not reach the filesystem formatter: {}\n{}",
            result.reason,
            tail(&result.console, 80)
        ));
    }
    Ok(())
}

fn validate_target_refusal(
    result: &BootResult,
    source_device: &str,
    diagnostic: &str,
) -> Result<(), String> {
    require(
        result,
        protocol::REFUSAL_COMPLETE_MARKER,
        "refusal completion",
    )?;
    require(
        result,
        &format!("{} {source_device}", protocol::MEDIA_MARKER),
        "target refusal media access",
    )?;
    require(
        result,
        &format!(
            "{} /bin/td-install failed: exit status: 1",
            protocol::REFUSED_PREFIX
        ),
        "td-install failure",
    )?;
    let missing = !result.console.contains(diagnostic);
    let unexpected = [
        protocol::PARTITIONS_MARKER,
        protocol::DIRECT_MARKER,
        protocol::INSTALL_MARKER,
    ]
    .into_iter()
    .find(|marker| result.console.contains(marker));
    if missing
        || result.evidence.selected_current
        || result.evidence.selected_previous
        || unexpected.is_some()
    {
        return Err(format!(
            "target refusal expected={diagnostic:?}, missing={missing}, current={}, previous={}, unexpected={unexpected:?}\n{}",
            result.evidence.selected_current,
            result.evidence.selected_previous,
            tail(&result.console, 80)
        ));
    }
    Ok(())
}

pub(super) fn interrupted_lengths(line: &str) -> Option<(u64, u64)> {
    let mut fields = line
        .strip_prefix(protocol::INTERRUPTED_MARKER)?
        .strip_prefix(' ')?
        .split_ascii_whitespace();
    let written = fields.next()?.parse().ok()?;
    let total = fields.next()?.parse().ok()?;
    fields.next().is_none().then_some((written, total))
}

fn validate_interruption(
    result: &BootResult,
    kernel_bytes: u64,
    uuid: &str,
    source_device: &str,
) -> Result<(), String> {
    let diagnostic = |reason: &str| {
        format!(
            "{reason}: expected={kernel_bytes}, target={}, killed={}, clean={}, current={}, previous={}\n{}",
            result.evidence.target, result.marker_killed, result.exited_clean,
            result.evidence.selected_current, result.evidence.selected_previous,
            tail(&result.console, 80)
        )
    };

    let mut reports = result.console.lines().filter(|line| {
        line.strip_prefix(protocol::INTERRUPTED_MARKER)
            .is_some_and(|suffix| suffix.starts_with(' '))
    });
    let report = reports
        .next()
        .ok_or_else(|| diagnostic("guest did not prove partial publication"))?;
    if reports.next().is_some() {
        return Err("duplicate interruption evidence".into());
    }
    let (written, total) = interrupted_lengths(report).ok_or("malformed interruption evidence")?;
    if !result.evidence.target
        || !result.marker_killed
        || result.exited_clean
        || result.evidence.selected_current
        || result.evidence.selected_previous
        || written == 0
        || written >= total
        || total != kernel_bytes
        || result.console.contains(protocol::INSTALL_MARKER)
        || result.console.contains(protocol::DIRECT_MARKER)
    {
        return Err(diagnostic(&format!(
            "guest did not stop before completing publication: written={written}, total={total}"
        )));
    }
    for expected in [
        format!("{} {uuid} /dev/vda2", protocol::PARTITIONS_MARKER),
        format!("{} {source_device}", protocol::MEDIA_MARKER),
    ] {
        if !result
            .console
            .lines()
            .any(|line| super::reports_marker(line, &expected))
        {
            return Err(format!("interrupted installation lacks {expected}"));
        }
    }
    Ok(())
}

fn validate_interrupted_boot(result: &BootResult, refused: &str, uuid: &str) -> Result<(), String> {
    require(
        result,
        protocol::REFUSAL_COMPLETE_MARKER,
        "refusal completion",
    )?;
    require(result, refused, "interrupted installation boot refusal")?;
    if result.evidence.selected_current || result.evidence.selected_previous {
        return Err("incomplete installation reached deployment selection".into());
    }
    for expected in [
        format!("TD-BOOT-VOLUME {uuid} /dev/vda2"),
        format!("TD-INSTALL-VOLUME {uuid} /dev/vda2"),
    ] {
        if !result
            .console
            .lines()
            .any(|line| super::reports_marker(line, &expected))
        {
            return Err(format!("interrupted boot lacks {expected}"));
        }
    }
    for slot in ["current", "previous"] {
        let missing = format!(
            "{slot} selector /volume/td/boot/{slot}: No such file or directory (os error 2)"
        );
        if !result.console.contains(&missing) {
            return Err(format!(
                "interrupted boot did not refuse the missing {slot} selector\n{}",
                tail(&result.console, 100)
            ));
        }
    }
    Ok(())
}

fn validate_fixture_boot(
    result: &BootResult,
    expected: &str,
    uuid: &str,
    expected_device: &str,
    id: &str,
) -> Result<(), String> {
    require(result, expected, "installed boot")?;
    require(
        result,
        "TD-INSTALL-STALE-MOUNT-RECOVERED",
        "closed-descriptor mount recovery",
    )?;
    let discovered: Vec<_> = result
        .console
        .lines()
        .map(str::trim_end)
        .filter_map(|line| line.strip_prefix("TD-INSTALL-VOLUME "))
        .collect();
    let expected_identity = format!("{uuid} {expected_device}");
    if discovered.len() != 2
        || discovered
            .iter()
            .any(|line| !super::reports_marker(line, &expected_identity))
    {
        return Err(format!(
            "selector/deployment did not resolve {expected_identity}: {discovered:?}\n{}",
            tail(&result.console, 80)
        ));
    }
    if !bound_selector_before_selection(&result.console, &expected_identity, id) {
        return Err(format!(
            "installed selector did not bind {expected_identity} before selecting {id}\n{}console tail (last 80 lines):\n{}",
            selector_binding_diagnostic(&result.console, &expected_identity, id),
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.selected_current
        || result.evidence.selected_previous
        || result.evidence.bookkeeping_unavailable
        || result.evidence.selected_current_id.as_deref() != Some(id)
    {
        return Err(format!("installed selector did not choose current {id}"));
    }
    if !result
        .console
        .lines()
        .any(|line| super::reports_marker(line, expected))
    {
        return Err(format!(
            "installed boot did not report expected deployment {id}"
        ));
    }
    Ok(())
}

/// Install the stock system through firmware, then retain identity on a cold reboot.
pub(crate) fn run_system(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    let timeout = installation_timeout(env::var("TD_QEMU_BOOT_TIMEOUT_SECS").ok().as_deref(), 900);
    let (_, selector, source) = build_system(runner)?;
    let LiveInstaller {
        kernel,
        base,
        common,
        mut extra,
    } = LiveInstaller::load(runner)?;
    let owned =
        release_delivery::fixture_temp::TempDir::new_in(runner.scratch_dir(), "installed-system")
            .map_err(|e| {
            native_console::error(runner.admission, "create native installation directory", e)
        })?;
    let scratch = owned.path();
    let (code, vars_template) = native_server::firmware(runner, scratch)?;
    let (mkfs, _) = build_btrfs_tools(runner)?;
    let deployment = scratch.join("source");
    fs::create_dir(&deployment).map_err(|error| format!("create system deployment: {error}"))?;
    let mut payload_bytes = 0u64;
    for name in ["bzImage", "initramfs.cpio", "root.erofs", "manifest"] {
        let copied = fs::copy(source.join(name), deployment.join(name))
            .map_err(|error| format!("stage system {name}: {error}"))?;
        payload_bytes = payload_bytes
            .checked_add(copied)
            .ok_or("system payload length overflow")?;
    }
    verify_deployment(&deployment)?;
    let id = crate::sha256::sha256_file(&deployment.join("manifest"))
        .map_err(|error| format!("hash system manifest: {error}"))?;
    stage_stock_selector_template(&selector, &scratch.join("selector.cpio"))?;
    let payloads: Vec<_> = protocol::MEDIA_FILES
        .iter()
        .map(|(iso_name, name)| (*iso_name, scratch.join(name)))
        .collect();
    extra.extend([
        (
            protocol::SYSTEM_AUTOTEST_PRIVATE.into(),
            0o600,
            ROOT_SSH_REFUSAL_PRIVATE_KEY.as_bytes().to_vec(),
        ),
        (
            protocol::SYSTEM_AUTOTEST_AUTHORIZED.into(),
            0o600,
            ROOT_SSH_REFUSAL_AUTHORIZATION.as_bytes().to_vec(),
        ),
    ]);
    let live = scratch.join("installer.cpio");
    write(
        &live,
        &initramfs(runner.admission, &base, &common, "install-system\n", &extra)?,
    )?;
    let iso = scratch.join("installer.iso");
    media::write_image_with_payloads(&iso, &kernel, &live, &payloads)?;
    let capacity = system_target_capacity(payload_bytes)?;
    let mut volume_ids = std::collections::BTreeSet::new();
    let media = [
        ("optical", FirmwareAttachment::Optical, "/dev/sr0"),
        ("raw", FirmwareAttachment::NativeRawSource, "/dev/vda"),
    ];
    let mut installations = td_engine::allocation::with_capacity_in(runner.admission, media.len())
        .map_err(|_| String::new())?;
    for (name, attachment, source_device) in media {
        let target = TargetDisk::with_capacity(scratch, &format!("{name}.img"), capacity)?;
        let vars = scratch.join(format!("{name}-install-vars.fd"));
        efi::copy_input(&vars_template, &vars)?;
        println!(
            "   [native-install-system] installing {payload_bytes} bytes through {name} media"
        );
        let result = native::boot(
            runner.admission,
            vmm,
            BootSource::Firmware {
                code: &code,
                vars: &vars,
                attachment,
                installation_target: Some(&target),
            },
            plan(&iso, true, protocol::INSTALL_MARKER),
            timeout,
            true,
        )?;
        println!(
            "   [native-install-system] {name} installation elapsed: {:.2}s",
            result.elapsed.as_secs_f64()
        );
        let uuid = record_volume_identity(&result, &target, source_device, &mut volume_ids)?;
        require_installation(&result, &uuid, source_device, &target)?;
        // The installation service wrote this disk, under consent, with
        // the volume identity of the review it held.
        require(
            &result,
            &format!(
                "{} {uuid} /dev/{}",
                protocol::SERVED_MARKER,
                target.install_name(source_device)
            ),
            "installation service",
        )?;
        require_live_reports(
            &result,
            &target,
            source_device,
            &iso,
            true,
            InventoryBefore::Fresh,
            Some(&id),
        )?;
        let first = cold_boots_inner(
            runner.admission,
            native_live::Monitor::Native(vmm),
            &Firmware {
                code: &code,
                vars: &vars_template,
            },
            &target,
            &Installed {
                uuid: &uuid,
                id: &id,
                username: protocol::USERNAME,
                hostname: protocol::HOSTNAME,
                zone: None,
            },
            &ColdBoots {
                scratch,
                name: &name,
                timeout,
                label: "native-install-system",
                screen: None,
                session: false,
            },
            None,
        )?;
        require_new_installation(&installations, &first, &name)?;
        if name == "raw" {
            // Use the installed selector and the same writable volume in the
            // application boot, after observing both stock firmware boots.
            let provisioned = provision_selector_as(
                runner.admission,
                &selector,
                scratch,
                SelectorRole::Installed(&uuid),
            )?;
            let app_timeout = boot_timeout();
            let tokens = format!(
                "{AUTOTEST_CMDLINE_TOKEN} {}",
                autotest_wait_token(app_timeout)
            );
            let mut app_plan = target_plan(&target, GREETER_MARKER);
            app_plan.kill_on_marker = false;
            app_plan.mem = INSTALLED_SYSTEM_MEMORY_MIB;
            app_plan.audio = true;
            println!("   [native-install-system] checking all four jailed applications with the installed timezone");
            let (_peer, link) = feed::native::start(runner, vmm, &mkfs, scratch)?;
            let tokens = feed::append(&tokens, feed::native::ENDPOINT);
            app_plan.extra_append = &tokens;
            let result = native_live::boot(
                runner.admission,
                vmm,
                BootSource::Direct {
                    kernel: &deployment.join("bzImage"),
                    initramfs: &provisioned,
                },
                app_plan,
                app_timeout,
                Some(link),
            )?;
            validate_installed_display(
                &result,
                "/dev/vda2",
                &Installed {
                    uuid: &uuid,
                    id: &id,
                    username: protocol::USERNAME,
                    hostname: protocol::HOSTNAME,
                    zone: Some(protocol::TIMEZONE_ID),
                },
                false,
                "simpledrm",
            )?;
            // The autotest boot's health ran the refusal leg against the
            // root key `seed_system_autotest` put on this volume.
            require_root_refusal(&result, "installed application evidence")?;
            require_installed_applications(&result)?;
            require_same_identity(
                &first,
                &result,
                "firmware installed boot",
                "application evidence boot",
            )?;
        }
        fs::remove_file(&target.path)
            .map_err(|error| format!("remove {}: {error}", target.path.display()))?;
        td_engine::allocation::push_in(runner.admission, &mut installations, (name, first))
            .map_err(|_| String::new())?;
    }
    println!("PASS: stock system installed offline through optical and raw disk firmware onto virtio disks; immutable root, compositor page flips, acknowledged deployment and stable machine identity across reordered cold boots; all four jailed applications start in an additional direct selector boot of the timezone-configured installed disk");
    Ok(())
}

/// The firmware an installed disk is cold-booted with: its code, and the
/// variable template each boot copies afresh.
pub(super) struct Firmware<'a> {
    pub(super) code: &'a Path,
    pub(super) vars: &'a Path,
}

/// Where and how long an installed disk's cold boots run, and the names
/// they report under.
#[derive(Clone, Copy)]
pub(super) struct ColdBoots<'a> {
    pub(super) scratch: &'a Path,
    pub(super) name: &'a str,
    pub(super) timeout: Duration,
    pub(super) label: &'a str,
    /// What each boot's display must come to show once it reports success,
    /// before it is stopped.
    pub(super) screen: Option<ScreenExpect<'a>>,
    /// Whether the account's own login shell must show its home kept: the
    /// first boot writes into it, and the second reads that back from the
    /// same directory.
    pub(super) session: bool,
}

/// What the first boot's shell wrote into the home, and the home's inode.
const SESSION_HOME_FILE: &str = ".td-session-home";
const SESSION_IDENTITY: &str = "TD-SESSION-HOME-1";
const SESSION_HOME: &str = "TD-SESSION-HOME-2";

/// The account's serial login shell says who it is, where its home is and
/// which zone it was given; on the first boot it writes `nonce` into its
/// home, and each boot reports the file and the home's inode, which on the
/// second must be `kept`.
pub(super) fn session_steps(
    installed: &Installed<'_>,
    nonce: &str,
    kept: Option<&str>,
) -> Result<Vec<ShellStep>, String> {
    let zone = installed
        .zone
        .ok_or("a session check needs the installed zone")?;
    let identity = format!(
        "{} /var/home/{} {zone}",
        installed.username, installed.username
    );
    let mut steps = vec![ShellStep {
        command: format!(
            "printf '\\n{SESSION_IDENTITY} %s %s %s\\n' \"$(id -un)\" \"$(cd / && cd && pwd -P)\" \"$(cat /etc/timezone)\""
        ),
        report: SESSION_IDENTITY.into(),
        accepts: Box::new(move |payload| payload == identity),
        slot: None,
    }];
    // From the home itself, which a bare `cd` reaches from / only through
    // the session's HOME (td-sh takes an unset one as `.`); the image has
    // no stat, and `ls -di .` prints the inode and a dot. A broken chain
    // says so at once rather than leave the step to time out.
    let report = format!(
        "printf '\\n{SESSION_HOME} %s %s\\n' \"$(cat {SESSION_HOME_FILE})\" \"$(ls -di .)\" || printf '\\n{SESSION_HOME} failed\\n'"
    );
    let nonce = nonce.to_string();
    match kept {
        None => steps.push(ShellStep {
            command: format!(
                "cd / && cd && test ! -e {SESSION_HOME_FILE} && printf '%s\\n' {nonce} > {SESSION_HOME_FILE} && sync && {report}"
            ),
            report: SESSION_HOME.into(),
            accepts: Box::new(move |payload| session_home(payload, &nonce).is_some()),
            slot: None,
        }),
        Some(kept) => {
            let kept = kept.to_string();
            steps.push(ShellStep {
                command: format!("cd / && cd && {report}"),
                report: SESSION_HOME.into(),
                accepts: Box::new(move |payload| {
                    session_home(payload, &nonce).is_some_and(|inode| inode == kept)
                }),
                slot: None,
            });
        }
    }
    Ok(steps)
}

/// The home's inode, when `payload` reports `nonce` read from it and the
/// inode `ls -di .` printed there.
fn session_home<'p>(payload: &'p str, nonce: &str) -> Option<&'p str> {
    let mut fields = payload.split(' ');
    match (fields.next(), fields.next(), fields.next(), fields.next()) {
        (Some(read), Some(inode), Some("."), None)
            if read == nonce
                && !inode.is_empty()
                && inode.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            Some(inode)
        }
        _ => None,
    }
}

/// The inode the first boot's shell reported for its home.
pub(super) fn reported_home_inode(console: &str, nonce: &str) -> Result<String, String> {
    let prefix = format!("{SESSION_HOME} ");
    let reports: Vec<_> = console
        .lines()
        .map(str::trim_end)
        .filter_map(|line| line.strip_prefix(&prefix))
        .collect();
    match reports.as_slice() {
        [payload] => session_home(payload, nonce)
            .map(str::to_string)
            .ok_or_else(|| format!("the first boot's shell reported {payload:?}")),
        _ => Err(format!(
            "the first boot's shell reported its home {reports:?}"
        )),
    }
}

/// What an installed disk must boot as: its volume, deployment, account
/// and host.
#[derive(Clone, Copy)]
pub(super) struct Installed<'a> {
    pub(super) uuid: &'a str,
    pub(super) id: &'a str,
    pub(super) username: &'a str,
    pub(super) hostname: &'a str,
    /// The zone the session's clock must name, when the oracle chose one.
    pub(super) zone: Option<&'a str>,
}

/// Cold-boots the installed `target` through firmware twice, its media
/// detached: alone, then behind a decoy disk that renames it. Each boot must
/// be the healthy `installed` system, with a fresh machine identity first
/// and the same one after. Returns the first boot.
pub(super) fn cold_boots_inner(
    admission: &Alloc,
    monitor: native_live::Monitor<'_>,
    firmware: &Firmware<'_>,
    target: &TargetDisk,
    installed: &Installed<'_>,
    run: &ColdBoots<'_>,
    previous: Option<&BootResult>,
) -> Result<BootResult, String> {
    let ColdBoots {
        scratch,
        name,
        timeout,
        label,
        screen,
        session,
    } = *run;
    let mut first: Option<BootResult> = None;
    // The volume's identity is new for every run, so no earlier file could
    // already say it.
    let nonce = installed.uuid.replace('-', "");
    let mut kept = previous
        .map(|boot| reported_home_inode(&boot.console, &nonce))
        .transpose()?;
    for count in 1..=2 {
        let decoy = if count == 2 {
            let mut decoy = TargetDisk::create(scratch, &format!("{name}-decoy.img"))?;
            decoy.bus = target.bus;
            Some(decoy)
        } else {
            None
        };
        let vars = scratch.join(format!("{name}-boot-{count}-vars.fd"));
        efi::copy_input(firmware.vars, &vars)?;
        let mut boot_plan = target_plan(target, SYSTEM_BOOT_SUCCESS_MARKER);
        boot_plan.mem = INSTALLED_SYSTEM_MEMORY_MIB;
        // Stock audio supervision needs the emulated sound device.
        boot_plan.audio = true;
        boot_plan.screen = screen;
        let steps = if session {
            Some(session_steps(installed, &nonce, kept.as_deref())?)
        } else {
            None
        };
        boot_plan.shell = steps.as_deref();
        println!("   [{label}] cold system boot {count}, {name} media detached");
        let result = monitor.boot(
            admission,
            BootSource::Firmware {
                code: firmware.code,
                vars: &vars,
                attachment: if count == 2 {
                    FirmwareAttachment::InstalledFixtureReordered
                } else {
                    FirmwareAttachment::InstalledFixture
                },
                installation_target: decoy.as_ref(),
            },
            boot_plan,
            scratch,
            timeout,
        )?;
        println!(
            "   [{label}] {name} cold boot {count} elapsed: {:.2}s",
            result.elapsed.as_secs_f64()
        );
        let device = format!("/dev/{}", partition_name(target.bus.name(count == 2), 2));
        println!(
            "   [{label}] {name} cold boot {count} console tail: {} bytes",
            result.console.len()
        );
        validate_installed_display(
            &result,
            &device,
            installed,
            count == 1 && previous.is_none(),
            match monitor {
                native_live::Monitor::Qemu(_) => "virtio_gpu",
                native_live::Monitor::Native(_) => "simpledrm",
            },
        )?;
        if let Some(previous) = previous {
            require_same_identity(previous, &result, "before reinstall", "after reinstall")?;
        }
        if session && count == 1 {
            kept = Some(reported_home_inode(&result.console, &nonce)?);
        }
        match &first {
            Some(first) => require_same_identity(
                first,
                &result,
                &format!("{name} first boot"),
                &format!("{name} second boot"),
            )?,
            None => first = Some(result),
        }
        if let Some(decoy) = decoy {
            fs::remove_file(&decoy.path)
                .map_err(|error| format!("remove {}: {error}", decoy.path.display()))?;
        }
    }
    first.ok_or_else(|| "installed system has no first-boot evidence".into())
}

fn require_installed_applications(result: &BootResult) -> Result<(), String> {
    if !result.exited_clean || result.marker_killed || !result.evidence.shutdown {
        return Err(format!(
            "installed application boot did not shut down cleanly: {}\n{}",
            result.reason,
            tail(&result.console, 100)
        ));
    }
    for (marker, present) in [
        (TD_MAIL_BOOT_MARKER, result.evidence.td_mail_running),
        (TD_NEWS_BOOT_MARKER, result.evidence.td_news_running),
        (TD_FIREFOX_BOOT_MARKER, result.evidence.td_firefox),
        (TD_WEB_BOOT_MARKER, result.evidence.td_web_running),
    ] {
        if !present {
            return Err(format!(
                "installed timezone application proof lacks {marker}\n{}",
                tail(&result.console, 100)
            ));
        }
    }
    Ok(())
}

fn require_new_installation(
    previous: &[(&str, BootResult)],
    next: &BootResult,
    name: &str,
) -> Result<(), String> {
    for (previous_name, previous) in previous {
        require_distinct_identity(previous, next, previous_name, name)?;
    }
    Ok(())
}

pub(super) fn system_target_capacity(payload_bytes: u64) -> Result<u64, String> {
    let alignment = td_boot_protocol::PARTITION_ALIGN_BYTES;
    // Two GiB of writable state beside the deployment, and the application
    // accounts' Flathub caches the application boot fills.
    payload_bytes
        .checked_add(2 * 1024 * 1024 * 1024)
        .and_then(|bytes| bytes.checked_add(super::APPLICATION_CACHE_BYTES))
        .and_then(|bytes| bytes.checked_add(td_boot_protocol::ESP_BYTES))
        .and_then(|bytes| bytes.checked_add(2 * alignment))
        .and_then(|bytes| bytes.checked_add(alignment - 1))
        .map(|bytes| (bytes / alignment * alignment).max(MINIMUM_TARGET_BYTES))
        .ok_or_else(|| "system installation capacity overflow".into())
}

#[cfg(test)]
fn validate_installed_system(
    result: &BootResult,
    uuid: &str,
    device: &str,
    id: &str,
    fresh: bool,
) -> Result<(), String> {
    validate_installed_as(
        result,
        device,
        &Installed {
            uuid,
            id,
            username: protocol::USERNAME,
            hostname: protocol::HOSTNAME,
            zone: Some(protocol::TIMEZONE_ID),
        },
        fresh,
    )
}

/// The healthy `installed` system, its volume on `device`, with a fresh
/// machine identity when `fresh` and a kept one otherwise.
pub(super) fn validate_installed_as(
    result: &BootResult,
    device: &str,
    installed: &Installed<'_>,
    fresh: bool,
) -> Result<(), String> {
    validate_installed_display(result, device, installed, fresh, "virtio_gpu")
}

fn validate_installed_display(
    result: &BootResult,
    device: &str,
    installed: &Installed<'_>,
    fresh: bool,
    expected_driver: &str,
) -> Result<(), String> {
    let Installed {
        uuid,
        id,
        username,
        hostname,
        zone,
    } = *installed;
    require(
        result,
        SYSTEM_BOOT_SUCCESS_MARKER,
        "installed system health",
    )?;
    if result.evidence.kernel_panic
        || !result.evidence.boot_success
        || result.evidence.bookkeeping_unavailable
        || result.evidence.attempts_exhausted
    {
        return Err(format!("installed system did not acknowledge a healthy deployment: panic={}, success={}, bookkeeping unavailable={}, attempts exhausted={}\n{}", result.evidence.kernel_panic, result.evidence.boot_success, result.evidence.bookkeeping_unavailable, result.evidence.attempts_exhausted, tail(&result.console, 100)));
    }
    validate_primary_selection(result, "installed system")?;
    let expected_identity = format!("{uuid} {device}");
    if result.evidence.selected_current_id.as_deref() != Some(id)
        || !bound_selector_before_selection(&result.console, &expected_identity, id)
    {
        return Err(format!(
            "installed system did not bind {uuid} {device} and deployment {id}: selected={:?}\n{}console tail (last 100 lines):\n{}",
            result.evidence.selected_current_id,
            selector_binding_diagnostic(&result.console, &expected_identity, id),
            tail(&result.console, 100)
        ));
    }
    require_primary_profile(result, username)?;
    let expected_hostname = format!("TD-HOSTNAME-READY {hostname}");
    let hostnames: Vec<_> = result
        .console
        .lines()
        .map(str::trim_end)
        .filter(|line| line.starts_with("TD-HOSTNAME-READY "))
        .collect();
    if !super::reports_markers(&hostnames, &[expected_hostname.as_str()]) {
        return Err(format!(
            "installed system did not activate its saved hostname: {hostnames:?}\n{}",
            tail(&result.console, 100)
        ));
    }
    for (name, present) in [
        ("greeter", result.evidence.greeter),
        ("read-only root", result.evidence.root_read_only),
        ("read-only configuration", result.evidence.etc_read_only),
        (
            "persistent identity configuration",
            result.evidence.etc_mutable,
        ),
        ("login directory", result.evidence.login_directory),
        ("writable state", result.evidence.state_writable),
        ("state ownership", result.evidence.state_owner),
        ("principals", result.evidence.principals_enrolled),
        (
            "private compositor devices",
            result.evidence.compositor_devices_private,
        ),
    ] {
        if !present {
            return Err(format!(
                "installed system lacks {name} evidence\n{}",
                tail(&result.console, 100)
            ));
        }
    }
    if result.evidence.firstboot_new != fresh
        || result.evidence.firstboot_stable == fresh
        || result.evidence.host_key.is_none()
    {
        return Err(format!("installed system identity: expected fresh={fresh}, new={}, stable={}, host key present={}\n{}", result.evidence.firstboot_new, result.evidence.firstboot_stable, result.evidence.host_key.is_some(), tail(&result.console, 100)));
    }
    require_identity_files(result, username, fresh)?;
    if let Some(zone) = zone {
        require_clock_zone(result, zone)?;
    }
    validate_compositor_boot(result, expected_driver)
}

/// The compositor's clock line as td-svc copies the `[wayland]` unit's
/// output to the console, behind the unit's name.
const CLOCK_ZONE_LINE: &str = "wayland: td-compositor: clock zone";

/// Each compositor process says on a line of its own which zone its clock
/// loaded, or that none was set or it could not load; a supervised restart
/// says it again. At least one, and every one this boot printed, must name
/// `zone`.
fn require_clock_zone(result: &BootResult, zone: &str) -> Result<(), String> {
    let named: Vec<_> = result
        .console
        .lines()
        .map(str::trim_end)
        .filter(|line| line.starts_with(CLOCK_ZONE_LINE))
        .map(|line| {
            line.strip_prefix(CLOCK_ZONE_LINE)
                .and_then(|rest| rest.strip_prefix(' '))
                .unwrap_or_default()
        })
        .collect();
    if named.is_empty() || named.iter().any(|name| !super::reports_marker(name, zone)) {
        return Err(format!(
            "installed session's clock named {named:?}, not {zone:?}\n{}",
            tail(&result.console, 100)
        ));
    }
    Ok(())
}

/// td-firstboot's word on the machine-id, the host key and the account's
/// home themselves: a fresh machine created all three, and a kept one found
/// them, the host key the one it reported and the home the account's, each
/// the only report of its kind. Its new-machine marker alone would also
/// follow a created authorized_keys beside a copied host key.
fn require_identity_files(result: &BootResult, username: &str, fresh: bool) -> Result<(), String> {
    let outcome = if fresh { "created" } else { "present" };
    let fingerprint = result
        .evidence
        .host_key
        .as_deref()
        .ok_or("installed system reported no host key")?;
    for (expected, kind) in [
        format!("td-firstboot: machine-id {outcome}"),
        format!("td-firstboot: host key {outcome} {fingerprint}"),
        format!("td-firstboot: primary home {outcome} /var/home/{username}"),
    ]
    .iter()
    .zip([
        "td-firstboot: machine-id",
        "td-firstboot: host key",
        "td-firstboot: primary home",
    ]) {
        let reports: Vec<_> = result
            .console
            .lines()
            .map(str::trim_end)
            .filter(|line| line.starts_with(kind))
            .collect();
        if !super::reports_markers(&reports, &[expected.as_str()]) {
            return Err(format!(
                "installed system reported {reports:?}, not only {expected:?}\n{}",
                tail(&result.console, 100)
            ));
        }
    }
    Ok(())
}

/// Read one post-format identity report before trusting it as an oracle input.
fn reported_volume_identity(console: &str, device: &str) -> Result<String, String> {
    let mut reports = console
        .lines()
        .filter(|line| line.starts_with(protocol::PARTITIONS_MARKER));
    let line = reports.next().ok_or("missing formatted volume identity")?;
    if reports.next().is_some() {
        return Err("duplicate formatted volume identity".into());
    }
    let prefix = format!("{} ", protocol::PARTITIONS_MARKER);
    let (uuid, actual_device) = line
        .strip_prefix(&prefix)
        .and_then(|fields| fields.split_once(' '))
        .ok_or("malformed formatted volume identity")?;
    if !protocol::is_v4_volume_uuid(uuid) || !super::reports_marker(actual_device, device) {
        return Err(format!(
            "invalid formatted volume identity or device: {line}"
        ));
    }
    Ok(uuid.to_owned())
}

/// Independently spot-check the fsid in the private image's primary superblock.
/// Detached td-boot boots perform the complete filesystem/profile admission.
fn require_image_volume_identity(path: &Path, uuid: &str) -> Result<(), String> {
    if image_volume_identity(path)? != uuid {
        return Err("installed image UUID differs from guest report".into());
    }
    Ok(())
}

/// The volume UUID in the primary Btrfs superblock of an installed image's
/// second partition, as the selector reports it.
pub(super) fn image_volume_identity(path: &Path) -> Result<String, String> {
    use std::os::unix::fs::FileExt;
    let offset = td_boot_protocol::PARTITION_ALIGN_BYTES
        .checked_add(td_boot_protocol::ESP_BYTES)
        .and_then(|offset| offset.checked_add(65536))
        .ok_or("fixture superblock offset overflow")?;
    let mut header = [0u8; 80];
    fs::File::open(path)
        .and_then(|file| file.read_exact_at(&mut header, offset))
        .map_err(|error| format!("read volume identity from {}: {error}", path.display()))?;
    if header.get(64..72) != Some(b"_BHRfS_M".as_slice()) {
        return Err("installed image has no primary Btrfs superblock".into());
    }
    let bytes = header.get(32..48).ok_or("short volume identity field")?;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let uuid = [0..8, 8..12, 12..16, 16..20, 20..32]
        .into_iter()
        .map(|range| hex.get(range).ok_or("short volume identity"))
        .collect::<Result<Vec<_>, _>>()?
        .join("-");
    if !protocol::is_v4_volume_uuid(&uuid) {
        return Err(format!(
            "installed image has volume identity {uuid}, not a v4 UUID"
        ));
    }
    Ok(uuid)
}

fn record_volume_identity(
    result: &BootResult,
    target: &TargetDisk,
    source_device: &str,
    previous: &mut std::collections::BTreeSet<String>,
) -> Result<String, String> {
    let device = format!(
        "/dev/{}",
        partition_name(target.install_name(source_device), 2)
    );
    let uuid = reported_volume_identity(&result.console, &device).map_err(|error| {
        format!(
            "installation volume identity: {error}; {}\n{}",
            result.reason,
            tail(&result.console, 160)
        )
    })?;
    require_image_volume_identity(&target.path, &uuid)?;
    if !previous.insert(uuid.clone()) {
        return Err("repeated installation reused a volume UUID from the same ISO".into());
    }
    Ok(uuid)
}

fn require_installation(
    result: &BootResult,
    uuid: &str,
    source_device: &str,
    target: &TargetDisk,
) -> Result<(), String> {
    require(result, protocol::INSTALL_MARKER, "guest installation")?;
    if !result
        .console
        .lines()
        .any(|line| super::reports_marker(line, protocol::DIRECT_MARKER))
    {
        return Err("guest did not report direct publication after staging checks".into());
    }
    let partition_evidence = format!(
        "{} {uuid} /dev/{}",
        protocol::PARTITIONS_MARKER,
        partition_name(target.install_name(source_device), 2)
    );
    if !result
        .console
        .lines()
        .any(|line| super::reports_marker(line, &partition_evidence))
    {
        return Err("guest did not prove refreshed partitions and busy-disk refusal".into());
    }
    let media_evidence = format!("{} {source_device}", protocol::MEDIA_MARKER);
    if !result
        .console
        .lines()
        .any(|line| super::reports_marker(line, &media_evidence))
    {
        return Err("guest did not prove read-only ISO payload access".into());
    }
    Ok(())
}

pub(super) fn installation_timeout(value: Option<&str>, default_secs: u64) -> Duration {
    value
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(default_secs))
}

pub(super) fn target_plan<'a>(target: &'a TargetDisk, marker: &'a str) -> BootPlan<'a> {
    let mut result = plan(&target.path, false, marker);
    result.disk = Some(BootDisk {
        path: &target.path,
        read_only: false,
        sector_size: target.sector_size,
        bus: target.bus,
    });
    result
}

pub(super) fn plan<'a>(path: &'a Path, read_only: bool, marker: &'a str) -> BootPlan<'a> {
    BootPlan {
        disk: Some(BootDisk::new(path, read_only)),
        mem: "2048",
        target_marker: marker,
        kill_on_marker: true,
        extra_append: "",
        user_net: false,
        audio: false,
        physical_input: None,
        capture_firefox_audio: false,
        audio_switch: None,
        tpm_socket: None,
        side_channel: None,
        answers: None,
        cut: false,
        keep_console: None,
        screens: None,
        devices: Devices::ALL,
        screen: None,
        shell: None,
    }
}

fn selector_offsets(console: &str, identity: &str, id: &str) -> (Option<usize>, Option<usize>) {
    let bound = format!("TD-BOOT-VOLUME {identity}");
    let selected = format!("{} {id}", td_boot_protocol::SELECTED_CURRENT_MARKER);
    let mut binding = None;
    let mut selection = None;
    for (index, line) in console.lines().enumerate() {
        let line = line.trim_end();
        if binding.is_none() && super::reports_marker(line, &bound) {
            binding = Some(index);
        }
        if selection.is_none() && super::reports_marker(line, &selected) {
            selection = Some(index);
        }
        if binding.is_some() && selection.is_some() {
            break;
        }
    }
    (binding, selection)
}

fn bound_selector_before_selection(console: &str, identity: &str, id: &str) -> bool {
    let (binding, selection) = selector_offsets(console, identity, id);
    matches!((binding, selection), (Some(binding), Some(selection)) if binding < selection)
}

fn selector_binding_diagnostic(console: &str, identity: &str, id: &str) -> String {
    const MAX_RECORDS: usize = 8;
    const MAX_RECORD_BYTES: usize = 256;
    let (binding, selection) = selector_offsets(console, identity, id);
    let lines = console.lines().count();
    let bytes = console.len();
    let mut report = format!(
        "retained console: {lines} lines, {bytes} bytes; line offsets (zero-based): first binding={binding:?}, first selection={selection:?}\nselector record excerpts (at most {MAX_RECORDS}, {MAX_RECORD_BYTES} UTF-8 bytes each before escaping):\n"
    );
    let records = console
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains("TD-BOOT-VOLUME") || line.contains("TD-BOOT-SELECTED"));
    let mut emitted = false;
    for (count, (index, line)) in records.take(MAX_RECORDS + 1).enumerate() {
        if count == MAX_RECORDS {
            report.push_str("  further matching records omitted\n");
            break;
        }
        let mut end = line.len().min(MAX_RECORD_BYTES);
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        let excerpt = line.get(..end).unwrap_or_default();
        let suffix = if end < line.len() { " [truncated]" } else { "" };
        // Debug formatting escapes control characters from the guest console.
        report.push_str(&format!("  {index}: {excerpt:?}{suffix}\n"));
        emitted = true;
    }
    if !emitted {
        report.push_str("  no matching records in retained console\n");
    }
    report
}

pub(super) fn require(result: &BootResult, marker: &str, phase: &str) -> Result<(), String> {
    if result.evidence.target
        && result
            .console
            .lines()
            .any(|line| super::reports_marker(line, marker))
    {
        Ok(())
    } else {
        Err(format!(
            "{phase} did not reach {marker}: {}; selected current={:?}, previous={}\n{}",
            result.reason,
            result.evidence.selected_current_id,
            result.evidence.selected_previous,
            tail(&result.console, 160)
        ))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn selector_archive_uses_only_its_supplied_storage() {
        use td_engine::allocation::Alloc;
        let common = [("bin/td-init".into(), 0o755, vec![10, 11])];
        let extra = [("etc/share/env".into(), 0o644, vec![12])];
        let files = [("etc/share/key".into(), 0o600, vec![13])];
        let dir = |name| Entry {
            name,
            mode: 0o755,
            kind: Kind::Directory,
        };
        let file = |name, mode, data| Entry {
            name,
            mode,
            kind: Kind::File(data),
        };
        for phase in ["selector\n", "installed\n"] {
            let mut entries = vec![
                dir("bin"),
                dir("etc"),
                dir("etc/share"),
                file("fixture-phase", 0o644, phase.as_bytes()),
            ];
            if phase == "selector\n" {
                entries.push(file("bin/boot-menu", 0o755, &[10, 11]));
            }
            entries.extend([
                file("bin/td-init", 0o755, &[10, 11]),
                file("etc/share/env", 0o644, &[12]),
                file("etc/share/key", 0o600, &[13]),
            ]);
            let mut expected = b"abc\0".to_vec();
            expected.extend(td_engine::cpio::build(&entries).unwrap());
            for attempts in 0..=3 {
                let result = initramfs(
                    &Alloc::new(attempts),
                    b"abc",
                    &common,
                    phase,
                    extra.iter().chain(&files),
                );
                if attempts == 3 {
                    assert_eq!(result.unwrap(), expected);
                } else {
                    assert_eq!(result, Err(String::new()));
                }
            }
        }
    }

    #[test]
    fn installed_hostname_requires_exactly_one_verified_saved_name() {
        let good = healthy_system();
        let expected = format!("TD-HOSTNAME-READY {}\n", protocol::HOSTNAME);
        for replacement in [
            String::new(),
            "TD-HOSTNAME-READY td\n".into(),
            expected.repeat(2),
        ] {
            let mut bad = healthy_system();
            bad.console = bad.console.replace(&expected, &replacement);
            assert!(
                validate_installed_system(&bad, "uuid", "/dev/vda2", "deployment", true).is_err()
            );
        }
        assert!(validate_installed_system(&good, "uuid", "/dev/vda2", "deployment", true).is_ok());
    }

    #[test]
    fn installed_username_requires_exactly_one_verified_saved_name() {
        let expected = format!("TD-PRIMARY-PROFILE-READY {}\n", protocol::USERNAME);
        for replacement in [
            String::new(),
            "TD-PRIMARY-PROFILE-READY tester\n".into(),
            expected.repeat(2),
        ] {
            let mut bad = healthy_system();
            bad.console = bad.console.replace(&expected, &replacement);
            assert!(
                validate_installed_system(&bad, "uuid", "/dev/vda2", "deployment", true).is_err()
            );
        }
        assert!(validate_installed_system(
            &healthy_system(),
            "uuid",
            "/dev/vda2",
            "deployment",
            true
        )
        .is_ok());
    }

    fn healthy_system() -> BootResult {
        let mut evidence = ConsoleEvidence {
            target: true,
            boot_success: true,
            selected_current: true,
            selected_current_id: Some("deployment".into()),
            greeter: true,
            root_read_only: true,
            etc_read_only: true,
            etc_mutable: true,
            login_directory: true,
            state_writable: true,
            state_owner: true,
            principals_enrolled: true,
            compositor_devices_private: true,
            firstboot_new: true,
            host_key: Some("ssh-ed25519 AAAA".into()),
            ..ConsoleEvidence::default()
        };
        evidence.td_compositor_kms = Some(
            "driver=virtio_gpu connector=Virtual-1#31 status=connected crtc=29 encoder=30 \
             mode=1280x800@60 name=1280x800 preferred=true mm=0x0 \
             planes=32/primary/f6/p-/z-,34/cursor/f1/p-/z- fb=7,8 modeset=ok \
             output=1280x800 stride=5120"
                .into(),
        );
        evidence.td_compositor_flip = Some("cookie=0x2 flip=ok".into());
        BootResult {
            evidence, exited_clean: false, marker_killed: true,
            reason: "fixture".into(),
            console: format!("TD-BOOT-VOLUME uuid /dev/vda2\nTD-BOOT-SELECTED-CURRENT deployment\ntd-firstboot: machine-id created\ntd-firstboot: host key created ssh-ed25519 AAAA\nTD-HOSTNAME-READY {}\ntd-firstboot: primary home created /var/home/{}\nTD-PRIMARY-PROFILE-READY {}\nwayland: td-compositor: clock zone {}\n{SYSTEM_BOOT_SUCCESS_MARKER}\n", protocol::HOSTNAME, protocol::USERNAME, protocol::USERNAME, protocol::TIMEZONE_ID),
            elapsed: Duration::ZERO, firefox_audio: FirefoxAudioCapture::NotRequested,
        }
    }

    fn interrupted_result() -> BootResult {
        BootResult {
            evidence: ConsoleEvidence {
                target: true,
                ..ConsoleEvidence::default()
            },
            exited_clean: false,
            marker_killed: true,
            reason: "fixture".into(),
            console: format!(
                "{} uuid /dev/vda2\n{} /dev/sr0\n{} 4 10\n",
                protocol::PARTITIONS_MARKER,
                protocol::MEDIA_MARKER,
                protocol::INTERRUPTED_MARKER
            ),
            elapsed: Duration::ZERO,
            firefox_audio: FirefoxAudioCapture::NotRequested,
        }
    }

    #[test]
    fn volume_identity_report_requires_one_canonical_uuid_and_exact_device() {
        let uuid = "12345678-1234-4234-8234-123456789abc";
        let report = format!("{} {uuid} /dev/vda2\n", protocol::PARTITIONS_MARKER);
        assert_eq!(
            reported_volume_identity(&report, "/dev/vda2").unwrap(),
            uuid
        );
        for bad in [
            String::new(),
            report.repeat(2),
            report.replace(uuid, "uuid"),
            report.replace(uuid, &uuid.to_uppercase()),
            report.replace(" /dev", "  /dev"),
            report.replace("vda2", "vdb2"),
            report.replace("-4234-", "-1234-"),
            report.replace("-8234-", "-7234-"),
            report.replace("REFRESHED ", "REFRESHED:"),
        ] {
            assert!(
                reported_volume_identity(&bad, "/dev/vda2").is_err(),
                "{bad:?}"
            );
        }
    }

    /// An installed system is held to the account and host it was given,
    /// not the fixture's.
    #[test]
    fn installed_system_is_validated_as_its_given_account_and_host() {
        let installed = Installed {
            uuid: "uuid",
            id: "deployment",
            username: "dana",
            hostname: "td-wizard",
            zone: None,
        };
        let mut result = healthy_system();
        assert!(validate_installed_as(&result, "/dev/vda2", &installed, true).is_err());
        for (fixture, given) in [
            (
                format!("TD-HOSTNAME-READY {}\n", protocol::HOSTNAME),
                "TD-HOSTNAME-READY td-wizard\n",
            ),
            (
                format!("TD-PRIMARY-PROFILE-READY {}\n", protocol::USERNAME),
                "TD-PRIMARY-PROFILE-READY dana\n",
            ),
            (
                format!("primary home created /var/home/{}\n", protocol::USERNAME),
                "primary home created /var/home/dana\n",
            ),
        ] {
            assert_eq!(result.console.matches(&fixture).count(), 1);
            result.console = result.console.replace(&fixture, given);
        }
        assert!(validate_installed_as(&result, "/dev/vda2", &installed, true).is_ok());
        assert!(
            validate_installed_system(&result, "uuid", "/dev/vda2", "deployment", true).is_err()
        );
        // A chosen zone must be the one every session's clock named.
        let tokyo = Installed {
            zone: Some("Asia/Tokyo"),
            ..installed
        };
        assert!(validate_installed_as(&result, "/dev/vda2", &tokyo, true).is_err());
        let fixture_zone = format!(
            "wayland: td-compositor: clock zone {}\n",
            protocol::TIMEZONE_ID
        );
        assert_eq!(result.console.matches(&fixture_zone).count(), 1);
        let console = result.console.replace(&fixture_zone, "");
        for (lines, ok) in [
            ("wayland: td-compositor: clock zone Asia/Tokyo\n", true),
            (
                "wayland: td-compositor: clock zone Asia/Tokyo\r\nwayland: td-compositor: clock zone Asia/Tokyo\n",
                true,
            ),
            ("wayland: td-compositor: clock zone Asia/Seoul\n", false),
            ("wayland: td-compositor: clock zone none\n", false),
            (
                "wayland: td-compositor: clock zone Asia/Tokyo\nwayland: td-compositor: clock zone none\n",
                false,
            ),
            ("wayland: td-compositor: clock zone Asia/Tokyo/X\n", false),
            ("wayland: td-compositor: clock zone Asia/Tokyo \n", true),
            ("wayland: td-compositor: clock zone unavailable\n", false),
            (
                "wayland: td-compositor: clock zone Asia/Tokyo\nwayland: td-compositor: clock zone \n",
                false,
            ),
            (
                "wayland: td-compositor: clock zone Asia/Tokyo\nwayland: td-compositor: clock zoneAsia/Tokyo\n",
                false,
            ),
        ] {
            result.console = format!("{console}{lines}");
            assert_eq!(
                validate_installed_as(&result, "/dev/vda2", &tokyo, true).is_ok(),
                ok,
                "{lines:?}"
            );
        }
        result.console = console;
        for other in [
            Installed {
                username: "dano",
                ..installed
            },
            Installed {
                hostname: "td-wizarb",
                ..installed
            },
        ] {
            assert!(validate_installed_as(&result, "/dev/vda2", &other, true).is_err());
        }
    }

    /// The account's shell is typed exactly these lines, and only its own
    /// home's answers pass: who it is, the file its first boot wrote, and
    /// the same home directory on the second.
    #[test]
    fn session_steps_are_answered_only_by_the_accounts_kept_home() {
        let installed = Installed {
            uuid: "uuid",
            id: "deployment",
            username: "dana",
            hostname: "td-wizard",
            zone: Some("Asia/Tokyo"),
        };
        let first = session_steps(&installed, "0123abcd", None).unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].report, "TD-SESSION-HOME-1");
        assert_eq!(
            first[0].command,
            "printf '\\nTD-SESSION-HOME-1 %s %s %s\\n' \"$(id -un)\" \"$(cd / && cd && pwd -P)\" \"$(cat /etc/timezone)\""
        );
        assert!((first[0].accepts)("dana /var/home/dana Asia/Tokyo"));
        for wrong in [
            "dana /home/dana Asia/Tokyo",
            "dana /var/home/dana Asia/Seoul",
            "tester /var/home/dana Asia/Tokyo",
            "dana /var/home/dana",
            "dana /var/home/dana Asia/Tokyo ",
        ] {
            assert!(!(first[0].accepts)(wrong), "{wrong}");
        }
        assert_eq!(first[1].report, "TD-SESSION-HOME-2");
        assert_eq!(
            first[1].command,
            "cd / && cd && test ! -e .td-session-home && printf '%s\\n' 0123abcd > .td-session-home && sync && printf '\\nTD-SESSION-HOME-2 %s %s\\n' \"$(cat .td-session-home)\" \"$(ls -di .)\" || printf '\\nTD-SESSION-HOME-2 failed\\n'"
        );
        assert!((first[1].accepts)("0123abcd 256 ."));
        for wrong in [
            "0123abce 256 .",
            "0123abcd 256",
            "0123abcd x .",
            "0123abcd  .",
            "0123abcd 256 /var/home/dana",
            "0123abcd 256 . .",
            " 256 .",
            "failed",
        ] {
            assert!(!(first[1].accepts)(wrong), "{wrong}");
        }
        // The second boot's expectation is the first's own report.
        let console = "TD-SESSION-HOME-2 0123abcd 256 .\r\n";
        assert_eq!(reported_home_inode(console, "0123abcd").unwrap(), "256");
        for bad in [
            String::new(),
            format!("{console}{console}"),
            "TD-SESSION-HOME-2 other 256 .\n".into(),
        ] {
            assert!(reported_home_inode(&bad, "0123abcd").is_err(), "{bad}");
        }
        let second = session_steps(&installed, "0123abcd", Some("256")).unwrap();
        assert_eq!(second[0].command, first[0].command);
        assert_eq!(
            second[1].command,
            "cd / && cd && printf '\\nTD-SESSION-HOME-2 %s %s\\n' \"$(cat .td-session-home)\" \"$(ls -di .)\" || printf '\\nTD-SESSION-HOME-2 failed\\n'"
        );
        assert!((second[1].accepts)("0123abcd 256 ."));
        assert!(!(second[1].accepts)("0123abcd 257 ."));
        assert!(!(second[1].accepts)("other 256 ."));
        let unzoned = Installed {
            zone: None,
            ..installed
        };
        assert!(session_steps(&unzoned, "0123abcd", None).is_err());
    }

    #[test]
    fn volume_identity_is_read_from_the_private_image_and_cannot_repeat() {
        use std::os::unix::fs::FileExt;
        let dir = create_scratch_dir(&env::temp_dir(), &AtomicU64::new(0)).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        let target = TargetDisk::create(&dir, "identity.img").unwrap();
        // A byte under 0x10 keeps its leading zero.
        let uuid = "02345678-1234-4234-8234-123456789abc";
        let mut result = interrupted_result();
        result.reason = "fixture timed out before formatting".into();
        result.console = "early source refusal\n".into();
        let mut seen = std::collections::BTreeSet::new();
        let error = record_volume_identity(&result, &target, "/dev/sr0", &mut seen).unwrap_err();
        assert!(error.contains("missing formatted volume identity"));
        assert!(error.contains(&result.reason));
        assert!(error.contains("early source refusal"));
        assert!(seen.is_empty());
        result.console = format!("{} {uuid} /dev/vda2\n", protocol::PARTITIONS_MARKER);
        assert!(record_volume_identity(&result, &target, "/dev/sr0", &mut seen).is_err());
        assert!(seen.is_empty());
        let mut header = [0u8; 80];
        header[32..48].copy_from_slice(&[
            0x02, 0x34, 0x56, 0x78, 0x12, 0x34, 0x42, 0x34, 0x82, 0x34, 0x12, 0x34, 0x56, 0x78,
            0x9a, 0xbc,
        ]);
        header[64..72].copy_from_slice(b"_BHRfS_M");
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&target.path)
            .unwrap();
        let offset = td_boot_protocol::PARTITION_ALIGN_BYTES + td_boot_protocol::ESP_BYTES + 65536;
        file.write_all_at(&header, offset).unwrap();
        assert_eq!(
            record_volume_identity(&result, &target, "/dev/sr0", &mut seen).unwrap(),
            uuid
        );
        assert!(record_volume_identity(&result, &target, "/dev/sr0", &mut seen).is_err());
        // Read from the image alone, it is the canonical form, and only a v4
        // UUID is one.
        assert_eq!(image_volume_identity(&target.path).unwrap(), uuid);
        header[38] = 0x12;
        file.write_all_at(&header, offset).unwrap();
        assert!(image_volume_identity(&target.path).is_err());
        header[38] = 0x42;
        header[40] = 0x02;
        file.write_all_at(&header, offset).unwrap();
        assert!(image_volume_identity(&target.path).is_err());
        header[40] = 0x82;
        file.write_all_at(&header, offset).unwrap();
        assert_eq!(image_volume_identity(&target.path).unwrap(), uuid);
        seen.clear();
        header[32] ^= 1;
        file.write_all_at(&header, offset).unwrap();
        assert!(record_volume_identity(&result, &target, "/dev/sr0", &mut seen).is_err());
        assert!(seen.is_empty());
    }

    #[test]
    fn refusal_stop_waits_for_the_complete_diagnostic_across_serial_fragments() {
        let plan = refusal_plan(Path::new("fixture.iso"));
        assert!(plan.kill_on_marker);
        for newline in ["\n", "\r\n"] {
            let diagnostic = format!(
                "{} /bin/td-install failed: exit status: 1{newline}",
                protocol::REFUSED_PREFIX
            );
            let bytes =
                format!("{diagnostic}{}{newline}", protocol::REFUSAL_COMPLETE_MARKER).into_bytes();
            let stop = diagnostic.len() + protocol::REFUSAL_COMPLETE_MARKER.len();
            let mut evidence = ConsoleEvidence::default();
            for received in 0..=bytes.len() {
                latch_console_evidence(
                    &mut evidence,
                    &bytes[..received],
                    plan.target_marker.as_bytes(),
                );
                assert_eq!(
                    evidence.target,
                    received >= stop,
                    "received {received} of {}",
                    bytes.len()
                );
            }
        }
    }

    #[test]
    fn writable_media_size_fits_candidate_geometry_without_truncation() {
        for source in [
            0,
            1024 * 1024 * 1024,
            MINIMUM_TARGET_BYTES,
            MINIMUM_TARGET_BYTES + 1,
        ] {
            let bytes = writable_media_bytes(source).unwrap();
            assert!(bytes >= source);
            assert!(bytes.is_multiple_of(512));
            assert!(candidate_geometry(bytes, 512));
        }
        assert_eq!(
            writable_media_bytes(MINIMUM_TARGET_BYTES + 1).unwrap(),
            MINIMUM_TARGET_BYTES + 512
        );
        assert!(writable_media_bytes(u64::MAX).is_err());
    }

    #[test]
    fn optical_and_usb_firmware_require_read_only_source_images() {
        let scratch = release_delivery::fixture_temp::TempDir::new("writable-media").unwrap();
        let target = TargetDisk::with_capacity(scratch.path(), "target.img", 4096).unwrap();
        let image = TargetDisk::with_capacity(scratch.path(), "source.iso", 4096).unwrap();
        let missing = scratch.path().join("missing");
        for attachment in [FirmwareAttachment::Usb, FirmwareAttachment::Optical] {
            let result = boot_source(
                &Alloc::UNLIMITED,
                "/nonexistent-qemu-must-not-run",
                BootSource::Firmware {
                    code: &missing,
                    vars: &missing,
                    attachment,
                    installation_target: Some(&target),
                },
                plan(&image.path, false, protocol::MEDIA_RELEASED_MARKER),
                scratch.path(),
                Duration::from_secs(1),
            );
            assert_eq!(
                result.err().unwrap(),
                "optical and USB media oracles require read-only disks"
            );
        }
    }

    #[test]
    fn writable_media_protection_requires_both_claim_phases_and_no_installation() {
        let mut result = interrupted_result();
        let console = format!(
            "{} /dev/vda\n{}\n{}\n",
            protocol::MEDIA_MARKER,
            protocol::MEDIA_BUSY_MARKER,
            protocol::MEDIA_RELEASED_MARKER
        );
        result.console = console.clone();
        validate_media_protection(&result).unwrap();
        for missing in [
            protocol::MEDIA_MARKER,
            protocol::MEDIA_BUSY_MARKER,
            protocol::MEDIA_RELEASED_MARKER,
        ] {
            result.console = console.replace(missing, "missing");
            assert!(validate_media_protection(&result).is_err());
        }
        for extra in [
            protocol::PARTITIONS_MARKER,
            protocol::DIRECT_MARKER,
            protocol::INSTALL_MARKER,
            protocol::REFUSED_PREFIX,
            protocol::REFUSAL_COMPLETE_MARKER,
            protocol::MEDIA_BUSY_MARKER,
            protocol::MEDIA_MARKER,
            protocol::MEDIA_RELEASED_MARKER,
        ] {
            result.console = format!("{console}{extra}\n");
            assert!(validate_media_protection(&result).is_err());
        }
        result.console = console.replace("/dev/vda", "/dev/vdb");
        assert!(validate_media_protection(&result).is_err());
        result.console = format!(
            "{} /dev/vda\n{}\n{}\n",
            protocol::MEDIA_MARKER,
            protocol::MEDIA_RELEASED_MARKER,
            protocol::MEDIA_BUSY_MARKER
        );
        assert!(validate_media_protection(&result).is_err());
        result.console = console;
        result.marker_killed = false;
        assert!(validate_media_protection(&result).is_err());
        result.marker_killed = true;
        result.exited_clean = true;
        assert!(validate_media_protection(&result).is_err());
        result.exited_clean = false;
        result.evidence.selected_current = true;
        assert!(validate_media_protection(&result).is_err());
    }

    #[test]
    fn writable_source_admission_requires_a_regular_file() {
        let scratch = release_delivery::fixture_temp::TempDir::new("writable-media").unwrap();
        let target = TargetDisk::with_capacity(scratch.path(), "media.iso", 4096).unwrap();
        validate_writable_fixture_image(&target.path).unwrap();
        assert!(validate_writable_fixture_image(scratch.path()).is_err());
        let link = scratch.path().join("link");
        std::os::unix::fs::symlink(&target.path, &link).unwrap();
        assert!(validate_writable_fixture_image(&link).is_err());
        assert!(validate_writable_fixture_image(&scratch.path().join("missing")).is_err());
    }

    #[test]
    fn writable_media_inventory_cannot_be_satisfied_by_a_read_only_drive() {
        let mut expected = inventory_expectation();
        expected.source_name = "sda";
        expected.source_read_only = false;
        let usb = INVENTORY_FIXTURE.replace("\"sr0\"", "\"sda\"").replace(
            "\"logical_sector_bytes\":2048",
            "\"logical_sector_bytes\":512",
        );
        assert!(validate_inventories(&inventory_console(&usb, None), &expected, false).is_err());
        let writable = usb.replace("\"read_only\":true", "\"read_only\":false");
        validate_inventories(&inventory_console(&writable, None), &expected, false).unwrap();
        let mut result = interrupted_result();
        result.console = candidate_console(true, false, false)
            .replace("\"sr0\"", "\"sda\"")
            .replace(
                "\"logical_sector_bytes\":2048",
                "\"logical_sector_bytes\":512",
            )
            .replace("\"read_only\":true", "\"read_only\":false");
        validate_live_reports(&result, &expected, false, false, None).unwrap();
        expected.source_read_only = true;
        assert!(
            validate_inventories(&inventory_console(&writable, None), &expected, false).is_err()
        );
    }

    #[test]
    fn scratch_refusal_requires_exhaustion_in_the_formatter_before_publication() {
        let mut result = interrupted_result();
        result.console = format!(
            "{}\n{}\n{} /dev/sr0\nERROR: /scratch/td-volume.img: write of 2097152 bytes at 0 failed: No space left on device (os error 28)\ntd-install: /bin/mkfs.btrfs failed on the scratch image (exit status: 1)\n{} /bin/td-install failed: exit status: 1\n{}\n",
            protocol::SCRATCH_LIMIT_MARKER, protocol::SCRATCH_EXHAUSTED_MARKER, protocol::MEDIA_MARKER, protocol::REFUSED_PREFIX, protocol::REFUSAL_COMPLETE_MARKER
        );
        assert!(validate_scratch_refusal(&result, "/dev/sr0").is_ok());
        assert!(validate_scratch_refusal(&result, "/dev/sda").is_err());
        let console = result.console.clone();
        for missing in [
            protocol::SCRATCH_LIMIT_MARKER,
            protocol::SCRATCH_EXHAUSTED_MARKER,
            SCRATCH_DIAGNOSTIC,
            "/bin/mkfs.btrfs failed on the scratch image",
            protocol::REFUSED_PREFIX,
            protocol::REFUSAL_COMPLETE_MARKER,
        ] {
            result.console = console.replace(missing, "missing");
            assert!(validate_scratch_refusal(&result, "/dev/sr0").is_err());
        }
        for extra in [
            protocol::PARTITIONS_MARKER,
            protocol::DIRECT_MARKER,
            protocol::INSTALL_MARKER,
        ] {
            result.console = format!("{console}{extra}\n");
            assert!(validate_scratch_refusal(&result, "/dev/sr0").is_err());
        }
    }

    #[test]
    fn target_refusal_requires_layout_failure_and_no_publication() {
        let validate = |result: &BootResult| {
            validate_target_refusal(result, "/dev/sr0", "destination is too small")
        };
        let mut result = interrupted_result();
        result.console = format!(
            "{} /dev/sr0\ntd-install: destination is too small\n{} /bin/td-install failed: exit status: 1\n",
            protocol::MEDIA_MARKER, protocol::REFUSED_PREFIX
        );
        result.console.push_str(protocol::REFUSAL_COMPLETE_MARKER);
        result.console.push('\n');
        assert!(validate(&result).is_ok());
        for missing in [
            protocol::MEDIA_MARKER,
            protocol::REFUSED_PREFIX,
            "destination is too small",
            protocol::REFUSAL_COMPLETE_MARKER,
        ] {
            let console = result.console.clone();
            result.console = console.replace(missing, "wrong");
            assert!(validate(&result).is_err());
            result.console = console;
        }
        for extra in [
            protocol::PARTITIONS_MARKER,
            protocol::DIRECT_MARKER,
            protocol::INSTALL_MARKER,
        ] {
            let console = result.console.clone();
            result.console.push_str(extra);
            assert!(validate(&result).is_err());
            result.console = console;
        }
        result.evidence.selected_current = true;
        assert!(validate(&result).is_err());
        result.evidence.selected_current = false;
        result.evidence.selected_previous = true;
        assert!(validate(&result).is_err());
    }

    #[test]
    fn interruption_evidence_proves_a_partial_planned_payload() {
        let validate = |result: &BootResult| validate_interruption(result, 10, "uuid", "/dev/sr0");
        assert!(validate(&interrupted_result()).is_ok());
        for bad in ["0 10", "10 10", "11 10", "4 11", "a 10", "4 10 extra", "4"] {
            let mut result = interrupted_result();
            result.console = result.console.replace("4 10", bad);
            assert!(validate(&result).is_err(), "{bad}");
        }
        for extra in [
            protocol::INSTALL_MARKER,
            protocol::DIRECT_MARKER,
            "TD-INSTALL-PUBLICATION-INTERRUPTED 4 10",
        ] {
            let mut result = interrupted_result();
            result.console.push_str(extra);
            assert!(validate(&result).is_err());
        }
        let mut result = interrupted_result();
        result.console = result.console.replace("INTERRUPTED 4", "INTERRUPTED4");
        assert!(validate(&result).is_err());
        let mut result = interrupted_result();
        result.evidence.target = false;
        assert!(validate(&result).is_err());
        result.evidence.target = true;
        result.evidence.selected_current = true;
        assert!(validate(&result).is_err());
        let mut result = interrupted_result();
        result.evidence.selected_previous = true;
        assert!(validate(&result).is_err());
        let mut result = interrupted_result();
        result.marker_killed = false;
        assert!(validate(&result).is_err());
        let mut result = interrupted_result();
        result.exited_clean = true;
        assert!(validate(&result).is_err());
        let mut result = interrupted_result();
        result.console = result.console.replace("uuid", "wrong");
        assert!(validate(&result).is_err());
        let mut result = interrupted_result();
        result.console = result.console.replace("/dev/sr0", "/dev/sda");
        assert!(validate(&result).is_err());
    }

    #[test]
    fn interrupted_boot_refusal_requires_both_missing_selectors() {
        let refused = format!(
            "{} /bin/td-boot failed: exit status: 1",
            protocol::REFUSED_PREFIX
        );
        let mut result = interrupted_result();
        result.console = format!("TD-BOOT-VOLUME uuid /dev/vda2\nTD-INSTALL-VOLUME uuid /dev/vda2\ncurrent selector /volume/td/boot/current: No such file or directory (os error 2)\nprevious selector /volume/td/boot/previous: No such file or directory (os error 2)\n{refused}\n");
        result.console.push_str(protocol::REFUSAL_COMPLETE_MARKER);
        result.console.push('\n');
        assert!(validate_interrupted_boot(&result, &refused, "uuid").is_ok());
        for missing in [
            refused.as_str(),
            "TD-BOOT-VOLUME uuid /dev/vda2",
            protocol::REFUSAL_COMPLETE_MARKER,
        ] {
            let console = result.console.clone();
            result.console = console.replace(missing, "");
            assert!(validate_interrupted_boot(&result, &refused, "uuid").is_err());
            result.console = console;
        }
        for slot in ["current", "previous"] {
            let console = result.console.clone();
            result.console = console.replace(&format!("{slot} selector"), "other failure");
            assert!(validate_interrupted_boot(&result, &refused, "uuid").is_err());
            result.console = console;
        }
        assert!(validate_interrupted_boot(&result, &refused, "wrong").is_err());
        result.evidence.selected_previous = true;
        assert!(validate_interrupted_boot(&result, &refused, "uuid").is_err());
    }

    #[test]
    fn installed_timezone_proof_requires_every_shipped_application() {
        assert!(require_installed_applications(&healthy_system()).is_err());
        let healthy = || {
            let mut result = healthy_system();
            result.evidence.td_web_running = true;
            result.evidence.shutdown = true;
            result.evidence.td_mail_running = true;
            result.evidence.td_news_running = true;
            result.evidence.td_firefox = true;
            result.exited_clean = true;
            result.marker_killed = false;
            result
        };
        require_installed_applications(&healthy()).unwrap();
        let mut unclean = healthy();
        unclean.exited_clean = false;
        assert!(require_installed_applications(&unclean).is_err());
        let mut killed = healthy();
        killed.marker_killed = true;
        assert!(require_installed_applications(&killed).is_err());
        for remove in [
            |e: &mut ConsoleEvidence| e.td_mail_running = false,
            |e: &mut ConsoleEvidence| e.td_web_running = false,
            |e: &mut ConsoleEvidence| e.shutdown = false,
            |e: &mut ConsoleEvidence| e.td_news_running = false,
            |e: &mut ConsoleEvidence| e.td_firefox = false,
        ] {
            let mut missing = healthy();
            remove(&mut missing.evidence);
            assert!(require_installed_applications(&missing).is_err());
        }
    }

    #[test]
    fn installed_system_requires_bound_identity_and_complete_health() {
        let validate = |result: &BootResult| {
            validate_installed_system(result, "uuid", "/dev/vda2", "deployment", true)
        };
        assert!(validate(&healthy_system()).is_ok());
        for mutate in [
            |e: &mut ConsoleEvidence| e.target = false,
            |e: &mut ConsoleEvidence| e.kernel_panic = true,
            |e: &mut ConsoleEvidence| e.boot_success = false,
            |e: &mut ConsoleEvidence| e.bookkeeping_unavailable = true,
            |e: &mut ConsoleEvidence| e.attempts_exhausted = true,
            |e: &mut ConsoleEvidence| e.selected_current = false,
            |e: &mut ConsoleEvidence| e.selected_current_id = Some("wrong".into()),
            |e: &mut ConsoleEvidence| e.greeter = false,
            |e: &mut ConsoleEvidence| e.root_read_only = false,
            |e: &mut ConsoleEvidence| e.etc_read_only = false,
            |e: &mut ConsoleEvidence| e.etc_mutable = false,
            |e: &mut ConsoleEvidence| e.login_directory = false,
            |e: &mut ConsoleEvidence| e.state_writable = false,
            |e: &mut ConsoleEvidence| e.state_owner = false,
            |e: &mut ConsoleEvidence| e.principals_enrolled = false,
            |e: &mut ConsoleEvidence| e.compositor_devices_private = false,
            |e: &mut ConsoleEvidence| e.firstboot_new = false,
            |e: &mut ConsoleEvidence| e.firstboot_stable = true,
            |e: &mut ConsoleEvidence| e.host_key = None,
            |e: &mut ConsoleEvidence| e.td_compositor_kms = None,
            |e: &mut ConsoleEvidence| e.td_compositor_flip = None,
        ] {
            let mut result = healthy_system();
            mutate(&mut result.evidence);
            assert!(validate(&result).is_err());
        }
        for (from, to) in [
            ("uuid", "wrong"),
            ("/dev/vda2", "/dev/vdb2"),
            ("CURRENT deployment", "CURRENT wrong"),
            (
                SYSTEM_BOOT_SUCCESS_MARKER,
                &format!("noise{SYSTEM_BOOT_SUCCESS_MARKER}"),
            ),
        ] {
            let mut result = healthy_system();
            result.console = result.console.replace(from, to);
            assert!(validate(&result).is_err());
        }
    }

    #[test]
    fn new_installation_rejects_collision_with_every_previous_machine() {
        let mut previous = Vec::new();
        for (name, key) in [
            ("optical-virtio", "A"),
            ("usb-virtio", "B"),
            ("optical-ahci", "C"),
        ] {
            let mut result = healthy_system();
            result.evidence.host_key = Some(key.into());
            previous.push((name.into(), result));
        }
        let mut next = healthy_system();
        next.evidence.host_key = Some("D".into());
        require_new_installation(&previous, &next, "usb-ahci").unwrap();
        for (name, result) in &previous {
            next.evidence.host_key = result.evidence.host_key.clone();
            let error = require_new_installation(&previous, &next, "usb-ahci").unwrap_err();
            assert!(error.contains(name), "{error}");
            assert!(error.contains("usb-ahci"), "{error}");
        }
        next.evidence.host_key = None;
        assert!(require_new_installation(&previous, &next, "usb-ahci").is_err());
    }

    #[test]
    fn installed_system_reboot_requires_stable_matching_identity() {
        let first = healthy_system();
        let mut second = healthy_system();
        assert!(
            validate_installed_system(&second, "uuid", "/dev/vda2", "deployment", false).is_err()
        );
        second.evidence.firstboot_new = false;
        second.evidence.firstboot_stable = true;
        // The markers alone are not enough: the files must have been found.
        assert!(
            validate_installed_system(&second, "uuid", "/dev/vda2", "deployment", false).is_err()
        );
        second.console = second.console.replace(" created", " present");
        assert!(
            validate_installed_system(&second, "uuid", "/dev/vda2", "deployment", false).is_ok()
        );
        let kept = second.console.clone();
        let home = format!(
            "td-firstboot: primary home present /var/home/{}\n",
            protocol::USERNAME
        );
        let zone = format!(
            "wayland: td-compositor: clock zone {}\n",
            protocol::TIMEZONE_ID
        );
        for broken in [
            kept.replace("primary home present", "primary home created"),
            kept.replace(&home, ""),
            kept.replace(&home, &format!("{home}{home}")),
            kept.replace(&zone, ""),
            kept.replace(&zone, "wayland: td-compositor: clock zone none\n"),
            kept.replace(&zone, "wayland: td-compositor: clock zone unavailable\n"),
        ] {
            second.console = broken;
            assert!(
                validate_installed_system(&second, "uuid", "/dev/vda2", "deployment", false)
                    .is_err(),
                "{}",
                second.console
            );
        }
        second.console = kept;
        // A fresh machine must have created both the machine-id and the host
        // key, the one it reported, each said once.
        let fresh = |console: &str| {
            let mut result = healthy_system();
            result.console = console.into();
            validate_installed_system(&result, "uuid", "/dev/vda2", "deployment", true)
        };
        let created = healthy_system().console;
        assert!(fresh(&created).is_ok());
        for broken in [
            created.replace("machine-id created", "machine-id present"),
            created.replace("host key created", "host key present"),
            created.replace("created ssh-ed25519 AAAA", "created ssh-ed25519 CCCC"),
            created.replace(
                "td-firstboot: machine-id created\n",
                "td-firstboot: machine-id created\ntd-firstboot: machine-id created\n",
            ),
            created.replace("primary home created", "primary home present"),
            created.replace(
                &format!("primary home created /var/home/{}\n", protocol::USERNAME),
                &format!(
                    "primary home created /var/home/{0}\ntd-firstboot: primary home created /var/home/{0}\n",
                    protocol::USERNAME
                ),
            ),
            created.replace(
                &format!("primary home created /var/home/{}\n", protocol::USERNAME),
                &format!(
                    "primary home created /var/home/{0}\ntd-firstboot: primary home present /var/home/{0}\n",
                    protocol::USERNAME
                ),
            ),
            created.replace(
                &format!("primary home created /var/home/{}\n", protocol::USERNAME),
                &format!(
                    "primary home created /var/home/{}\ntd-firstboot: primary home created /var/home/tester\n",
                    protocol::USERNAME
                ),
            ),
            created.replace(
                "td-firstboot: machine-id created\n",
                "td-firstboot: machine-id created\ntd-firstboot: machine-id present\n",
            ),
            created.replace("created /var/home/", "created /home/"),
            created.replace(
                &format!("primary home created /var/home/{}\n", protocol::USERNAME),
                "",
            ),
        ] {
            assert!(fresh(&broken).is_err(), "{broken}");
        }
        assert!(require_same_identity(&first, &second, "first", "second").is_ok());
        assert!(require_distinct_identity(&first, &second, "optical", "USB").is_err());
        second.evidence.host_key = Some("ssh-ed25519 BBBB".into());
        assert!(require_same_identity(&first, &second, "first", "second").is_err());
        assert!(require_distinct_identity(&first, &second, "optical", "USB").is_ok());
    }

    #[test]
    fn system_disk_capacity_is_aligned_bounded_and_checked() {
        let gib = 1024 * 1024 * 1024;
        let cache = super::super::APPLICATION_CACHE_BYTES;
        let align = td_boot_protocol::PARTITION_ALIGN_BYTES;
        let unaligned = 2 * gib + cache + td_boot_protocol::ESP_BYTES + 2 * align;
        assert_eq!(
            system_target_capacity(0).unwrap(),
            unaligned.div_ceil(align) * align
        );
        let size = system_target_capacity(7 * gib + 1).unwrap();
        assert_eq!(size % td_boot_protocol::PARTITION_ALIGN_BYTES, 0);
        assert!(size > 9 * gib + cache + td_boot_protocol::ESP_BYTES);
        assert!(system_target_capacity(u64::MAX).is_err());
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let scratch = Scratch {
            dir: create_scratch_dir(&env::temp_dir(), &SEQ).unwrap(),
        };
        let target = TargetDisk::with_capacity(&scratch.dir, "sized.img", 4096).unwrap();
        assert_eq!(fs::metadata(&target.path).unwrap().len(), 4096);
        assert!(TargetDisk::with_capacity(&scratch.dir, "sized.img", 1).is_err());
        assert_eq!(fs::metadata(&target.path).unwrap().len(), 4096);
    }

    #[test]
    fn system_install_cli_refuses_operator_destinations() {
        for args in [
            vec!["linux-x86-64".into()],
            vec!["/dev/sda".into()],
            vec!["system-x86-64".into(), "/dev/sda".into()],
        ] {
            assert_eq!(
                crate::check_runner::native_boot_cli(
                    &Alloc::UNLIMITED,
                    "qemu-install-system",
                    &args
                )
                .unwrap_err(),
                "usage: qemu-install-system [system-x86-64]"
            );
        }
    }

    #[test]
    fn a_later_bound_mount_cannot_stand_in_for_the_selector() {
        let binding = "TD-BOOT-VOLUME uuid /dev/vda2\n";
        let selection = "TD-BOOT-SELECTED-CURRENT deployment\n";
        assert!(bound_selector_before_selection(
            &format!("{binding}{selection}"),
            "uuid /dev/vda2",
            "deployment"
        ));
        assert!(!bound_selector_before_selection(
            &format!("{selection}{binding}"),
            "uuid /dev/vda2",
            "deployment"
        ));
        assert!(!bound_selector_before_selection(
            binding,
            "uuid /dev/vda2",
            "deployment"
        ));
        assert!(!bound_selector_before_selection(
            &format!("{binding}{selection}"),
            "other /dev/vda2",
            "deployment"
        ));
    }

    #[test]
    fn binding_failures_retain_early_selector_records_beyond_the_console_tail() {
        let mut result = healthy_system();
        let early = "TD-BOOT-VOLUME uuid [kernel interleave] /dev/vda2";
        result.console = format!(
            "{early}\nTD-BOOT-SELECTED-CURRENT deployment\n{}{SYSTEM_BOOT_SUCCESS_MARKER}\n",
            "later kernel output\n".repeat(200)
        );
        assert!(!tail(&result.console, 100).contains(early));
        let error = validate_installed_system(&result, "uuid", "/dev/vda2", "deployment", true)
            .unwrap_err();
        assert!(error.contains(early));
        assert!(error.contains("retained console:"));
        assert!(error.contains("console tail (last "));
        assert!(error.contains("first binding=None, first selection=Some(1)"));
        result.console.push_str("TD-INSTALL-VOLUME uuid /dev/vda2\nTD-INSTALL-VOLUME uuid /dev/vda2\nTD-INSTALL-STALE-MOUNT-RECOVERED\nTD-INSTALL-PERSISTED-1 deployment\n");
        let error = validate_fixture_boot(
            &result,
            "TD-INSTALL-PERSISTED-1 deployment",
            "uuid",
            "/dev/vda2",
            "deployment",
        )
        .unwrap_err();
        assert!(error.contains(early));
        assert!(error.contains("retained console:"));
        assert!(error.contains("console tail (last "));
        assert!(error.contains("first binding=None, first selection=Some(1)"));
        let reversed = "TD-BOOT-SELECTED-CURRENT deployment\nTD-BOOT-VOLUME uuid /dev/vda2\n";
        assert!(!bound_selector_before_selection(
            reversed,
            "uuid /dev/vda2",
            "deployment"
        ));
        assert!(
            selector_binding_diagnostic(reversed, "uuid /dev/vda2", "deployment")
                .contains("first binding=Some(1), first selection=Some(0)")
        );
        assert!(
            selector_binding_diagnostic("kernel only\n", "uuid /dev/vda2", "deployment")
                .contains("no matching records in retained console")
        );
    }

    #[test]
    fn selector_record_excerpts_bound_unicode_and_escape_guest_control_bytes() {
        let line = format!("noises\u{1b}[31m TD-BOOT-VOLUME {}", "é".repeat(200));
        let console = format!(
            "{}TD-BOOT-SELECTED-CURRENT ninth\n",
            format!("{line}\n").repeat(8)
        );
        let report = selector_binding_diagnostic(&console, "uuid /dev/vda2", "deployment");
        assert!(report.contains("\\u{1b}"));
        assert!(!report.contains('\u{1b}'));
        assert_eq!(report.matches(" [truncated]").count(), 8);
        assert_eq!(report.matches("é\" [truncated]").count(), 8);
        let eight = selector_binding_diagnostic(
            &format!("{line}\n").repeat(8),
            "uuid /dev/vda2",
            "deployment",
        );
        assert_eq!(eight.matches("é\" [truncated]").count(), 8);
        assert!(!eight.contains("further matching records omitted"));
        for malformed in [
            "TD-BOOT-SELECTED CURRENT",
            "TD-BOOT-SELECTED: CURRENT",
            "TD-BOOT-SELECTED",
        ] {
            let report = selector_binding_diagnostic(malformed, "uuid /dev/vda2", "deployment");
            assert!(report.contains(&format!("0: {malformed:?}")));
            assert!(report.contains("first selection=None"));
        }
        let controls = format!("TD-BOOT-VOLUME {}\n", "\u{1b}".repeat(256)).repeat(8);
        let escaped = selector_binding_diagnostic(&controls, "uuid /dev/vda2", "deployment");
        assert!(escaped.len() > 4096 && escaped.len() < 16 * 1024);
        assert!(!escaped.contains('\u{1b}'));
        assert!(report.contains("further matching records omitted"));
        assert!(!report.contains("ninth"));
        assert!(report.len() < 4096);
        assert!(!bound_selector_before_selection(
            &console,
            "uuid /dev/vda2",
            "deployment"
        ));
    }

    #[test]
    fn a_named_marker_is_required_even_after_the_boot_target_was_reached() {
        let mut result = BootResult {
            evidence: ConsoleEvidence {
                target: true,
                ..ConsoleEvidence::default()
            },
            exited_clean: false,
            marker_killed: true,
            reason: "fixture".into(),
            console: "TD-INSTALL-PERSISTED-1 deployment\n".into(),
            elapsed: Duration::ZERO,
            firefox_audio: FirefoxAudioCapture::NotRequested,
        };
        assert!(require(&result, "TD-INSTALL-STALE-MOUNT-RECOVERED", "recovery").is_err());
        assert!(require(&result, "TD-INSTALL-PERSISTED-1 deployment", "installed").is_ok());
        result.console =
            "noiseTD-INSTALL-STALE-MOUNT-RECOVERED\nTD-INSTALL-STALE-MOUNT-RECOVERED-extra\n"
                .into();
        assert!(require(&result, "TD-INSTALL-STALE-MOUNT-RECOVERED", "recovery").is_err());
        result.console = "TD-INSTALL-STALE-MOUNT-RECOVERED extra\n".into();
        assert!(require(&result, "TD-INSTALL-STALE-MOUNT-RECOVERED", "recovery").is_err());
        result.console = "TD-INSTALL-STALE-MOUNT-RECOVERED\r\n".into();
        assert!(require(&result, "TD-INSTALL-STALE-MOUNT-RECOVERED", "recovery").is_ok());
    }

    #[test]
    fn installation_deadline_defaults_and_accepts_positive_overrides() {
        for default in [180, 900] {
            for value in [None, Some(""), Some("0"), Some("invalid"), Some("-1")] {
                assert_eq!(
                    installation_timeout(value, default),
                    Duration::from_secs(default)
                );
            }
            assert_eq!(
                installation_timeout(Some("60"), default),
                Duration::from_secs(60)
            );
            assert_eq!(
                installation_timeout(Some("7200"), default),
                Duration::from_secs(7200)
            );
        }
    }

    #[test]
    fn diagnostic_recipe_is_outside_the_system_closure() {
        let system = crate::check_runner::recipe_closure(&["system-x86-64"]).unwrap();
        assert!(!system
            .iter()
            .any(|node| node.stem == "td-install-qemu-test"));
        let recipe = td_recipe::catalog::lookup("td-install-qemu-test").unwrap();
        assert!(recipe.checks.is_none());
    }

    #[test]
    fn target_creation_is_exclusive_and_drive_paths_escape_commas() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let scratch = Scratch {
            dir: create_scratch_dir(&env::temp_dir(), &SEQ).unwrap(),
        };
        let mut target = TargetDisk::create(&scratch.dir, "a,b.img").unwrap();
        fs::write(&target.path, b"preserve").unwrap();
        assert!(TargetDisk::create(&scratch.dir, "a,b.img").is_err());
        assert_eq!(fs::read(&target.path).unwrap(), b"preserve");
        let arg = target_drive_arg(&target);
        let text = arg.to_str().unwrap();
        assert!(text.starts_with("if=none,format=raw,id=install-target,file="));
        assert!(text.ends_with("/a,,b.img"));
        target.read_only = true;
        let arg = target_drive_arg(&target);
        let text = arg.to_str().unwrap();
        assert!(text.starts_with("if=none,format=raw,id=install-target,readonly=on,file="));
        assert!(text.ends_with("/a,,b.img"));
    }

    #[test]
    fn refusal_fingerprints_cover_canaries_sparse_gaps_and_length() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let scratch = Scratch {
            dir: create_scratch_dir(&env::temp_dir(), &SEQ).unwrap(),
        };
        let target = TargetDisk::create(&scratch.dir, "preservation.img").unwrap();
        let mut file = OpenOptions::new().write(true).open(&target.path).unwrap();
        file.set_len(1024 * 1024).unwrap();
        target.seed_preservation_canaries().unwrap();
        let before = target.fingerprint().unwrap();
        for offset in [0, 32768, 512 * 1024, 768 * 1024, 1024 * 1024 - 1] {
            file.seek(SeekFrom::Start(offset)).unwrap();
            file.write_all(b"!").unwrap();
            assert_ne!(target.fingerprint().unwrap(), before, "offset {offset}");
            file.set_len(0).unwrap();
            file.set_len(1024 * 1024).unwrap();
            target.seed_preservation_canaries().unwrap();
            assert_eq!(target.fingerprint().unwrap(), before);
        }
        file.set_len(1024 * 1024 + 1).unwrap();
        assert_ne!(target.fingerprint().unwrap(), before);
    }

    #[test]
    fn additional_target_requires_source_media_before_any_firmware_io() {
        let scratch =
            release_delivery::fixture_temp::TempDir::new("td-install-target-source").unwrap();
        let target = TargetDisk::create(scratch.path(), "target.img").unwrap();
        let absent = Path::new("/td-install-fixture-absent");
        let result = boot_source(
            &Alloc::UNLIMITED,
            "/td-install-fixture-no-qemu",
            BootSource::Firmware {
                code: absent,
                vars: absent,
                attachment: FirmwareAttachment::InstalledFixture,
                installation_target: Some(&target),
            },
            plan(absent, true, protocol::INSTALL_MARKER),
            scratch.path(),
            Duration::from_secs(1),
        );
        assert_eq!(
            result.err().unwrap(),
            "an installation target requires optical or USB source media"
        );
    }
    const PREVIEW_512: &str = r#"{"version":1,"scope":"layout-preview","logical_sector_bytes":512,"capacity_bytes":6442450944,"partitions":[{"number":1,"purpose":"efi-system","start_lba":2048,"end_lba":1050623,"offset_bytes":1048576,"capacity_bytes":536870912},{"number":2,"purpose":"system-volume","start_lba":1050624,"end_lba":12582878,"offset_bytes":537919488,"capacity_bytes":5904514560}]}"#;
    const PREVIEW_4KN: &str = r#"{"version":1,"scope":"layout-preview","logical_sector_bytes":4096,"capacity_bytes":6442450944,"partitions":[{"number":1,"purpose":"efi-system","start_lba":256,"end_lba":131327,"offset_bytes":1048576,"capacity_bytes":536870912},{"number":2,"purpose":"system-volume","start_lba":131328,"end_lba":1572858,"offset_bytes":537919488,"capacity_bytes":5904510976}]}"#;

    fn preview_console(json: &str) -> String {
        format!("{} {} {json}\n", protocol::PREVIEW_MARKER, json.len())
    }

    #[test]
    fn preview_oracle_checks_geometry_and_every_partition_field() {
        for (sector, json) in [(512, PREVIEW_512), (4096, PREVIEW_4KN)] {
            validate_preview(&preview_console(json), MINIMUM_TARGET_BYTES, sector, true).unwrap();
        }
        for (old, new, field) in [
            ("\"version\":1", "\"version\":2", "version"),
            ("layout-preview", "install-plan", "scope"),
            ("4096", "512", "logical_sector_bytes"),
            ("6442450944", "6442451456", "capacity_bytes"),
            ("\"number\":2", "\"number\":3", "number"),
            ("system-volume", "efi-system", "purpose"),
            ("\"start_lba\":256", "\"start_lba\":257", "start_lba"),
            ("\"end_lba\":1572858", "\"end_lba\":1572857", "end_lba"),
            ("537919488", "537919489", "offset_bytes"),
            ("5904510976", "5904506880", "capacity_bytes"),
        ] {
            let changed = PREVIEW_4KN.replace(old, new);
            assert_ne!(changed, PREVIEW_4KN);
            let error =
                validate_preview(&preview_console(&changed), MINIMUM_TARGET_BYTES, 4096, true)
                    .unwrap_err();
            assert!(
                error.contains(field) && error.contains("expected") && error.contains("observed"),
                "{error}"
            );
        }
        for invalid in [
            PREVIEW_4KN.replace("\"version\":1", "\"version\":1,\"version\":1"),
            PREVIEW_4KN.replace("5904510976", "5904510976.0"),
            PREVIEW_4KN.replace("5904510976", "-1"),
            PREVIEW_4KN.replace("\"partitions\":[", "\"partitions\":[{},"),
        ] {
            assert!(
                validate_preview(&preview_console(&invalid), MINIMUM_TARGET_BYTES, 4096, true)
                    .is_err()
            );
        }
    }

    #[test]
    fn preview_frames_are_bounded_unique_and_absent_on_writer_refusals() {
        let valid = preview_console(PREVIEW_512);
        assert!(validate_preview("", MINIMUM_TARGET_BYTES, 512, false).is_ok());
        assert!(validate_preview(&valid, MINIMUM_TARGET_BYTES, 512, false).is_err());
        assert!(validate_preview("", MINIMUM_TARGET_BYTES, 512, true).is_err());
        assert!(
            validate_preview(&format!("{valid}{valid}"), MINIMUM_TARGET_BYTES, 512, true).is_err()
        );
        for malformed in [
            protocol::PREVIEW_MARKER.to_owned(),
            format!("{}broken", protocol::PREVIEW_MARKER),
        ] {
            assert!(
                validate_preview(&malformed, MINIMUM_TARGET_BYTES, 512, true)
                    .unwrap_err()
                    .contains("malformed")
            );
            assert!(validate_preview(
                &format!("{valid}{malformed}\n"),
                MINIMUM_TARGET_BYTES,
                512,
                true
            )
            .unwrap_err()
            .contains("duplicate"));
        }
        let joined = valid.replace("}]}\n", "}]}[kernel console]\n");
        validate_preview(&joined, MINIMUM_TARGET_BYTES, 512, true).unwrap();
        for bad in [
            format!("{} 1024 {{}}\n", protocol::PREVIEW_MARKER),
            format!("{} 20 {{}}\n", protocol::PREVIEW_MARKER),
            format!("{} nope {{}}\n", protocol::PREVIEW_MARKER),
            preview_console(&format!("{}0{}", "[".repeat(9), "]".repeat(9))),
            preview_console(&" ".repeat(protocol::MAX_PREVIEW_BYTES)),
        ] {
            assert!(validate_preview(&bad, MINIMUM_TARGET_BYTES, 512, true).is_err());
        }
        assert!(validate_preview(&valid, MINIMUM_TARGET_BYTES, 0, true).is_err());
        assert!(validate_preview(&valid, MINIMUM_TARGET_BYTES + 1, 512, true).is_err());
    }

    const INVENTORY_FIXTURE: &str = r#"{"version":1,"scope":"inventory-only","devices":[{"name":"vda","device_number":"252:0","capacity_bytes":6442450944,"read_only":false,"parent":null,"partition_number":null,"disk":{"sequence":11,"logical_sector_bytes":4096,"serial":"td-install-test","removable":false,"model":null,"wwid":null},"holders":[],"slaves":[]},{"name":"sr0","device_number":"11:0","capacity_bytes":1048576,"read_only":true,"parent":null,"partition_number":null,"disk":{"sequence":12,"logical_sector_bytes":2048,"removable":true,"model":null,"wwid":null,"serial":null},"holders":[],"slaves":[]},{"name":"vda1","device_number":"252:1","read_only":false,"capacity_bytes":536870912,"parent":"vda","partition_number":1,"disk":null,"holders":[],"slaves":[]},{"name":"vda2","device_number":"252:2","read_only":false,"capacity_bytes":5904510976,"parent":"vda","partition_number":2,"disk":null,"holders":[],"slaves":[]}]}"#;

    fn inventory_expectation() -> InventoryExpected<'static> {
        InventoryExpected {
            target_bytes: 6 * 1024 * 1024 * 1024,
            source_bytes: 1024 * 1024,
            source_read_only: true,
            sector_bytes: 4096,
            read_only: false,
            source_name: "sr0",
            target_name: "vda",
            before: InventoryBefore::Reinstall,
        }
    }

    fn inventory_console(before: &str, after: Option<&str>) -> String {
        let mut console = format!(
            "{} {} {before}\n",
            protocol::INVENTORY_BEFORE_MARKER,
            before.len()
        );
        if let Some(after) = after {
            console.push_str(&format!(
                "{} {} {after}\n",
                protocol::INVENTORY_AFTER_MARKER,
                after.len()
            ));
        }
        console
    }

    #[test]
    fn candidate_capacity_uses_the_layout_minimum_in_both_geometries() {
        let without_tail = td_boot_protocol::PARTITION_ALIGN_BYTES
            + td_boot_protocol::ESP_BYTES
            + td_boot_protocol::MIN_VOLUME_BYTES;
        for sector in [512, 4096] {
            assert!(!candidate_geometry(0, sector));
            assert!(!candidate_geometry(without_tail, sector));
            assert!(candidate_geometry(without_tail + 1024 * 1024, sector));
            assert!(without_tail + 1024 * 1024 < MINIMUM_TARGET_BYTES);
            assert!(!candidate_geometry(MINIMUM_TARGET_BYTES + 1, sector));
        }
        assert!(!candidate_geometry(MINIMUM_TARGET_BYTES, 0));
        assert!(!candidate_geometry(MINIMUM_TARGET_BYTES, 1024));
    }

    #[test]
    fn binary_candidate_record_requires_exactly_one_guest_verdict_when_attempted() {
        let marker = format!("{}\n", protocol::CANDIDATE_RECORD_MARKER);
        assert!(validate_candidate_record(&marker, true).is_ok());
        assert!(validate_candidate_record("", false).is_ok());
        assert!(validate_candidate_record("", true).is_err());
        assert!(validate_candidate_record(&marker, false).is_err());
        assert!(validate_candidate_record(&format!("{marker}{marker}"), true).is_err());
    }

    fn candidate_console(available: bool, partitioned: bool, plan_expected: bool) -> String {
        let mut console = inventory_console(INVENTORY_FIXTURE, None);
        if plan_expected {
            console.push_str(&format!("{}\n", protocol::CANDIDATE_RECORD_MARKER));
            let report =
                "{\"version\":1,\"scope\":\"plan-observation-only\",\"destination\":\"vda\"}";
            console.push_str(&format!(
                "{} {} {report}\n",
                protocol::PLAN_OBSERVATION_MARKER,
                report.len()
            ));
            console.push_str(&format!("{}\n", protocol::PLAN_STALE_MARKER));
            let report = format!("{{\"version\":1,\"scope\":\"held-source-plan-observation-only\",\"destination\":\"vda\",\"deployment\":\"{}\"}}", "02".repeat(32));
            console.push_str(&format!(
                "{} {} {report}\n",
                protocol::SOURCE_PLAN_OBSERVATION_MARKER,
                report.len()
            ));
            console.push_str(&format!("{}\n", protocol::SOURCE_PLAN_STALE_MARKER));
            console.push_str(&format!("{}\n", protocol::SOURCE_PLAN_CLAIM_MARKER));
            if partitioned {
                console.push_str(&format!("{}\n", protocol::PLAN_BUSY_MARKER));
                console.push_str(&format!("{}\n", protocol::SOURCE_PLAN_BUSY_MARKER));
            }
        }
        let device = INVENTORY_FIXTURE
            .split_once("\"devices\":[")
            .unwrap()
            .1
            .split_once(",{\"name\":\"sr0\"")
            .unwrap()
            .0;
        for (marker, include, target) in [
            (protocol::CANDIDATES_BEFORE_MARKER, true, available),
            (protocol::CANDIDATES_HELD_MARKER, partitioned, false),
            (protocol::CANDIDATES_MOUNTED_MARKER, partitioned, false),
        ] {
            if include {
                let devices = if target { device } else { "" };
                let json = format!(
                    "{{\"version\":1,\"scope\":\"candidate-only\",\"devices\":[{devices}]}}"
                );
                console.push_str(&format!("{marker} {} {json}\n", json.len()));
            }
        }
        console
    }

    #[test]
    fn plan_observation_oracle_requires_exact_target_and_stale_refusal() {
        let expected = inventory_expectation();
        let valid = candidate_console(true, false, true);
        validate_plan_observation(&valid, &expected, false, true, Some(&"02".repeat(32))).unwrap();
        for changed in [
            valid.replace("plan-observation-only", "candidate-only"),
            valid.replace(
                "\"scope\":\"plan-observation-only\",\"destination\":\"vda\"",
                "\"scope\":\"plan-observation-only\",\"destination\":\"sda\"",
            ),
            valid.replace(&format!("{}\n", protocol::PLAN_STALE_MARKER), ""),
            format!("{valid}{}\n", protocol::PLAN_STALE_MARKER),
            valid.replace(
                "held-source-plan-observation-only",
                "held-source-plan-observation-onlx",
            ),
            valid.replace(
                "\"scope\":\"held-source-plan-observation-only\",\"destination\":\"vda\"",
                "\"scope\":\"held-source-plan-observation-only\",\"destination\":\"sda\"",
            ),
            valid.replace(&"02".repeat(32), &"z2".repeat(32)),
            valid.replace(&"02".repeat(32), &"03".repeat(32)),
            valid.replace(
                "\"version\":1,\"scope\":\"held-source-plan-observation-only\"",
                "\"version\":2,\"scope\":\"held-source-plan-observation-only\"",
            ),
            valid.replace(&format!("{}\n", protocol::SOURCE_PLAN_STALE_MARKER), ""),
            format!("{valid}{}\n", protocol::SOURCE_PLAN_STALE_MARKER),
            valid.replace(&format!("{}\n", protocol::SOURCE_PLAN_CLAIM_MARKER), ""),
            format!("{valid}{}\n", protocol::SOURCE_PLAN_CLAIM_MARKER),
        ] {
            assert!(validate_plan_observation(
                &changed,
                &expected,
                false,
                true,
                Some(&"02".repeat(32))
            )
            .is_err());
        }
        let mut unavailable = inventory_expectation();
        unavailable.read_only = true;
        validate_plan_observation(
            &candidate_console(false, false, false),
            &unavailable,
            false,
            false,
            None,
        )
        .unwrap();
        assert!(validate_plan_observation(&valid, &unavailable, false, false, None).is_err());
        for unexpected in [
            format!("{} {} {{}}\n", protocol::SOURCE_PLAN_OBSERVATION_MARKER, 2),
            format!("{}\n", protocol::SOURCE_PLAN_STALE_MARKER),
            format!("{}\n", protocol::SOURCE_PLAN_CLAIM_MARKER),
            format!("{}\n", protocol::SOURCE_PLAN_BUSY_MARKER),
        ] {
            let console = format!("{}{}", candidate_console(false, false, false), unexpected);
            assert!(validate_plan_observation(&console, &unavailable, false, false, None).is_err());
        }
        let partitioned = candidate_console(true, true, true);
        validate_plan_observation(&partitioned, &expected, true, true, Some(&"02".repeat(32)))
            .unwrap();
        assert!(validate_plan_observation(
            &partitioned,
            &expected,
            false,
            true,
            Some(&"02".repeat(32))
        )
        .is_err());
        assert!(validate_plan_observation(
            &partitioned.replace(&format!("{}\n", protocol::SOURCE_PLAN_BUSY_MARKER), ""),
            &expected,
            true,
            true,
            Some(&"02".repeat(32))
        )
        .is_err());
        assert!(validate_plan_observation(
            &format!("{partitioned}{}\n", protocol::SOURCE_PLAN_BUSY_MARKER),
            &expected,
            true,
            true,
            Some(&"02".repeat(32))
        )
        .is_err());
        let disk_only = valid
            .lines()
            .filter(|line| {
                !line.starts_with(protocol::SOURCE_PLAN_OBSERVATION_MARKER)
                    && *line != protocol::SOURCE_PLAN_STALE_MARKER
                    && *line != protocol::SOURCE_PLAN_CLAIM_MARKER
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        validate_plan_observation(&disk_only, &expected, false, true, None).unwrap();
        assert!(validate_plan_observation(&valid, &expected, false, true, None).is_err());
        assert!(validate_plan_observation(
            &format!("{disk_only}{}\n", protocol::SOURCE_PLAN_BUSY_MARKER),
            &expected,
            false,
            true,
            None
        )
        .is_err());
        assert!(validate_plan_observation(
            &format!("{valid}{}\n", protocol::SOURCE_PLAN_BUSY_MARKER),
            &expected,
            false,
            true,
            Some(&"02".repeat(32))
        )
        .is_err());
    }

    #[test]
    fn candidate_oracle_requires_free_target_and_both_busy_refusals() {
        let mut expected = inventory_expectation();
        let valid = candidate_console(true, true, true);
        validate_candidates(&valid, &expected, true).unwrap();
        let free = valid
            .lines()
            .find(|line| line.starts_with(protocol::CANDIDATES_BEFORE_MARKER))
            .unwrap();
        for marker in [
            protocol::CANDIDATES_HELD_MARKER,
            protocol::CANDIDATES_MOUNTED_MARKER,
        ] {
            let busy = valid.lines().find(|line| line.starts_with(marker)).unwrap();
            let admitted = free.replacen(protocol::CANDIDATES_BEFORE_MARKER, marker, 1);
            assert!(validate_candidates(&valid.replace(busy, &admitted), &expected, true).is_err());
        }

        assert!(
            validate_candidates(&candidate_console(false, true, false), &expected, true).is_err()
        );
        assert!(
            validate_candidates(&candidate_console(true, false, true), &expected, true).is_err()
        );
        assert!(validate_candidates(&valid, &expected, false).is_err());
        for (old, new) in [
            ("candidate-only", "inventory-only"),
            ("CANDIDATES-HELD", "CANDIDATES-MOUNTED"),
        ] {
            assert!(validate_candidates(&valid.replace(old, new), &expected, true).is_err());
        }
        let (inventory, candidates) = valid
            .split_once(protocol::CANDIDATES_BEFORE_MARKER)
            .unwrap();
        for (old, new) in [
            ("252:0", "252:9"),
            ("6442450944", "6442450945"),
            ("\"sequence\":11", "\"sequence\":12"),
            ("\"vda\"", "\"sda\""),
        ] {
            let changed = format!(
                "{inventory}{}{}",
                protocol::CANDIDATES_BEFORE_MARKER,
                candidates.replace(old, new)
            );
            assert!(validate_candidates(&changed, &expected, true).is_err());
        }
        expected.read_only = true;
        validate_candidates(&candidate_console(false, false, false), &expected, false).unwrap();
        assert!(
            validate_candidates(&candidate_console(true, false, true), &expected, false).is_err()
        );
        expected.read_only = false;
        expected.target_bytes = 128 * 1024 * 1024;
        validate_candidates(&candidate_console(false, false, false), &expected, false).unwrap();
        assert!(
            validate_candidates(&candidate_console(true, false, true), &expected, false).is_err()
        );
    }

    #[test]
    fn storage_report_chain_requires_the_binary_guest_verdict() {
        let expected = inventory_expectation();
        let source_id = "02".repeat(32);
        let valid = candidate_console(true, false, true);
        assert!(validate_storage_reports(&valid, &expected, false, true, Some(&source_id)).is_ok());
        let marker = format!("{}\n", protocol::CANDIDATE_RECORD_MARKER);
        assert!(validate_storage_reports(
            &valid.replace(&marker, ""),
            &expected,
            false,
            true,
            Some(&source_id)
        )
        .is_err());
        assert!(validate_storage_reports(
            &format!("{valid}{marker}"),
            &expected,
            false,
            true,
            Some(&source_id)
        )
        .is_err());
    }

    #[test]
    fn inventory_oracle_checks_host_geometry_capacity_identity_and_partitions() {
        let expected = inventory_expectation();
        let valid = inventory_console(INVENTORY_FIXTURE, Some(INVENTORY_FIXTURE));
        assert!(validate_inventories(&valid, &expected, true).is_ok());
        for (old, new) in [
            ("6442450944", "6442450943"),
            ("1048576", "1048575"),
            (
                "\"logical_sector_bytes\":4096",
                "\"logical_sector_bytes\":512",
            ),
            ("\"read_only\":false", "\"read_only\":true"),
            ("td-install-test", "some-other-disk"),
            ("\"parent\":\"vda\"", "\"parent\":\"vdb\""),
            ("\"partition_number\":2", "\"partition_number\":1"),
            ("\"name\":\"vda1\"", "\"name\":\"missing\""),
            ("536870912", "536870911"),
            ("5904510976", "1"),
            ("5904510976", "6442450943"),
            ("inventory-only", "eligible-targets"),
            ("\"name\":\"vda\"", "\"name\":\"vda\",\"name\":\"vdb\""),
        ] {
            let changed = INVENTORY_FIXTURE.replace(old, new);
            assert_ne!(changed, INVENTORY_FIXTURE);
            assert!(
                validate_inventories(
                    &inventory_console(&changed, Some(&changed)),
                    &expected,
                    true
                )
                .is_err(),
                "accepted {old} -> {new}"
            );
        }
        let extra = INVENTORY_FIXTURE.replace(
            "\"devices\":[",
            "\"devices\":[{\"name\":\"vda3\",\"device_number\":\"252:3\",\"parent\":\"vda\"},",
        );
        assert!(
            validate_inventories(&inventory_console(&extra, Some(&extra)), &expected, true)
                .is_err()
        );
        let changed = INVENTORY_FIXTURE.replace("\"sequence\":11", "\"sequence\":13");
        assert!(validate_inventories(
            &inventory_console(INVENTORY_FIXTURE, Some(&changed)),
            &expected,
            true
        )
        .is_err());
    }

    #[test]
    fn inventory_oracle_requires_unique_reports_and_rejects_post_format_refusals() {
        let expected = inventory_expectation();
        let before = inventory_console(INVENTORY_FIXTURE, None);
        assert!(validate_inventories(&before, &expected, false).is_ok());
        let trailing_kernel = before.replace('\n', "clocksource: Switched to clocksource tsc\n");
        assert!(validate_inventories(&trailing_kernel, &expected, false).is_ok());
        let interleaved = before.replace("\"capacity_bytes\"", "kernel message\"capacity_bytes\"");
        assert!(validate_inventories(&interleaved, &expected, false).is_err());
        for length in [
            "0".to_owned(),
            "invalid".to_owned(),
            protocol::MAX_INVENTORY_BYTES.to_string(),
            (INVENTORY_FIXTURE.len() - 1).to_string(),
            (INVENTORY_FIXTURE.len() + 1).to_string(),
        ] {
            let malformed = format!(
                "{} {length} {INVENTORY_FIXTURE}\n",
                protocol::INVENTORY_BEFORE_MARKER
            );
            assert!(validate_inventories(&malformed, &expected, false).is_err());
        }
        assert!(validate_inventories(&before, &expected, true).is_err());
        assert!(validate_inventories(&format!("{before}{before}"), &expected, false).is_err());
        assert!(validate_inventories(
            &inventory_console(INVENTORY_FIXTURE, Some(INVENTORY_FIXTURE)),
            &expected,
            false
        )
        .is_err());
        let mut expected = expected;
        expected.read_only = true;
        let readonly = INVENTORY_FIXTURE.replace("\"read_only\":false", "\"read_only\":true");
        assert!(
            validate_inventories(&inventory_console(&readonly, None), &expected, false).is_ok()
        );
    }

    #[test]
    fn inventory_observes_fresh_targets_usb_metadata_and_unique_identities() {
        let mut expected = inventory_expectation();
        let prefix = INVENTORY_FIXTURE
            .split_once(",{\"name\":\"vda1\"")
            .expect("fixture partition boundary")
            .0;
        let fresh = format!("{prefix}]}}");
        expected.before = InventoryBefore::Fresh;
        assert!(validate_inventories(
            &inventory_console(&fresh, Some(INVENTORY_FIXTURE)),
            &expected,
            true
        )
        .is_ok());
        assert!(validate_inventories(&inventory_console(&fresh, None), &expected, false).is_ok());
        let stale = validate_inventories(
            &inventory_console(INVENTORY_FIXTURE, None),
            &expected,
            false,
        )
        .unwrap_err();
        assert!(stale.contains("fresh vda has 2 partitions"), "{stale}");
        expected.before = InventoryBefore::Reinstall;
        let usb = INVENTORY_FIXTURE.replace("\"sr0\"", "\"sda\"").replace(
            "\"logical_sector_bytes\":2048",
            "\"logical_sector_bytes\":512",
        );
        expected.source_name = "sda";
        validate_inventories(&inventory_console(&usb, Some(&usb)), &expected, true).unwrap();
        let mut rejected = Command::new("qemu");
        let error = DiskBus::Ahci
            .attach(
                &mut rejected,
                "fixture",
                protocol::TARGET_SERIAL,
                None,
                SectorSize::Bytes4096,
            )
            .unwrap_err();
        assert!(error.contains("512-byte"), "{error}");
        assert_eq!(rejected.get_args().count(), 0);
        expected.source_name = "sr0";
        for (old, new, reason) in [
            (
                "\"sequence\":11",
                "\"sequence\":0",
                "invalid whole-disk identities",
            ),
            ("11:0", "252:0", "device_number duplicates"),
            ("252:1", "252:0", "device_number duplicates"),
            (
                "\"logical_sector_bytes\":4096",
                "\"logical_sector_bytes\":512",
                "vda.disk.logical_sector_bytes: expected 4096, observed 512",
            ),
            (
                "6442450944",
                "6442450943",
                "vda.capacity_bytes: expected 6442450944, observed 6442450943",
            ),
        ] {
            let bad = INVENTORY_FIXTURE.replace(old, new);
            let error = validate_inventories(&inventory_console(&bad, Some(&bad)), &expected, true)
                .unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
        let readonly_partition = INVENTORY_FIXTURE.replace(
            "\"device_number\":\"252:2\",\"read_only\":false",
            "\"device_number\":\"252:2\",\"read_only\":true",
        );
        let error = validate_inventories(
            &inventory_console(INVENTORY_FIXTURE, Some(&readonly_partition)),
            &expected,
            true,
        )
        .unwrap_err();
        assert!(error.contains("vda2.read_only"), "{error}");
    }

    #[test]
    fn ahci_attachments_and_inventory_keep_the_planned_bus_and_names() {
        let mut command = Command::new("qemu");
        DiskBus::Ahci
            .attach(
                &mut command,
                "fixture",
                protocol::TARGET_SERIAL,
                Some(1),
                SectorSize::Bytes512,
            )
            .unwrap();
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(
            args,
            [
                "-device",
                "ich9-ahci,id=fixture-ahci",
                "-device",
                "ide-hd,bus=fixture-ahci.0,drive=fixture,serial=td-install-test,bootindex=1"
            ]
        );
        assert_eq!(DiskBus::Ahci.name(false), "sda");
        assert_eq!(DiskBus::Ahci.name(true), "sdb");
        assert!(matches!(
            BootDisk::new(Path::new("image"), false).bus,
            DiskBus::Virtio
        ));
        let mut expected = inventory_expectation();
        expected.target_name = "sda";
        expected.sector_bytes = 512;
        let sata = INVENTORY_FIXTURE
            .replace("vda", "sda")
            .replace("252:", "8:")
            .replace(
                "\"logical_sector_bytes\":4096",
                "\"logical_sector_bytes\":512",
            )
            .replace("5904510976", "5904514560");
        validate_inventories(&inventory_console(&sata, Some(&sata)), &expected, true).unwrap();
        expected.source_name = "sdb";
        let usb = sata.replace("sr0", "sdb").replace("11:0", "8:16").replace(
            "\"logical_sector_bytes\":2048",
            "\"logical_sector_bytes\":512",
        );
        validate_inventories(&inventory_console(&usb, Some(&usb)), &expected, true).unwrap();
        let mut rejected = Command::new("qemu");
        let error = DiskBus::Ahci
            .attach(
                &mut rejected,
                "fixture",
                protocol::TARGET_SERIAL,
                None,
                SectorSize::Bytes4096,
            )
            .unwrap_err();
        assert!(error.contains("512-byte"), "{error}");
        assert_eq!(rejected.get_args().count(), 0);
    }

    #[test]
    fn ahci_installation_evidence_and_cold_plan_retain_the_bus() {
        let target = TargetDisk {
            path: PathBuf::from("owned-fixture.img"),
            read_only: false,
            sector_size: SectorSize::Bytes512,
            bus: DiskBus::Ahci,
        };
        let plan = target_plan(&target, "cold-marker");
        let disk = plan.disk.as_ref().unwrap();
        assert!(matches!(disk.bus, DiskBus::Ahci));
        assert_eq!(disk.sector_size.bytes(), 512);
        assert_eq!(disk.path, target.path.as_path());
        assert!(!disk.read_only);
        assert_eq!(plan.target_marker, "cold-marker");
        let mut result = healthy_system();
        result.console = format!(
            "{}\n{}\n{} uuid /dev/sda2\n{} /dev/sdb\n",
            protocol::INSTALL_MARKER,
            protocol::DIRECT_MARKER,
            protocol::PARTITIONS_MARKER,
            protocol::MEDIA_MARKER
        );
        require_installation(&result, "uuid", "/dev/sdb", &target).unwrap();
        result.console = result.console.replace("/dev/sda2", "/dev/vda2");
        assert!(require_installation(&result, "uuid", "/dev/sdb", &target).is_err());
    }

    #[test]
    fn each_runner_boots_each_target_bus_from_its_media() {
        let names = |native, bus| -> Vec<(&str, &str)> {
            installer_media(native, bus)
                .into_iter()
                .flatten()
                .map(|(name, attachment, device)| {
                    let expected = match name {
                        "sata" => matches!(attachment, FirmwareAttachment::SataOptical),
                        "optical" => matches!(attachment, FirmwareAttachment::Optical),
                        "raw" => matches!(attachment, FirmwareAttachment::NativeRawSource),
                        "usb" => matches!(attachment, FirmwareAttachment::Usb),
                        _ => false,
                    };
                    assert!(expected, "{name}");
                    (name, device)
                })
                .collect()
        };
        assert!(names(false, DiskBus::Virtio).is_empty());
        assert_eq!(
            names(false, DiskBus::Ahci),
            [("optical", "/dev/sr0"), ("usb", "/dev/sdb")]
        );
        assert_eq!(
            names(false, DiskBus::Nvme),
            [("optical", "/dev/sr0"), ("usb", "/dev/sda")]
        );
        assert_eq!(
            names(true, DiskBus::Virtio),
            [("optical", "/dev/sr0"), ("raw", "/dev/vda")]
        );
        assert_eq!(
            names(true, DiskBus::Ahci),
            [
                ("sata", "/dev/sr0"),
                ("raw", "/dev/vda"),
                ("usb", "/dev/sdb")
            ]
        );
        assert_eq!(
            names(true, DiskBus::Nvme),
            [
                ("sata", "/dev/sr0"),
                ("raw", "/dev/vda"),
                ("usb", "/dev/sda")
            ]
        );
    }

    #[test]
    fn nvme_attachments_preserve_sector_sizes_and_namespace_partition_names() {
        for sector in [SectorSize::Bytes512, SectorSize::Bytes4096] {
            let mut command = Command::new("qemu");
            DiskBus::Nvme
                .attach(
                    &mut command,
                    "target",
                    protocol::TARGET_SERIAL,
                    Some(1),
                    sector,
                )
                .unwrap();
            let args: Vec<_> = command
                .get_args()
                .map(|arg| arg.to_str().unwrap())
                .collect();
            assert_eq!(
                args,
                [
                    "-device",
                    &format!(
                        "nvme,drive=target,serial={},bootindex=1{}",
                        protocol::TARGET_SERIAL,
                        sector.device_suffix()
                    )
                ]
            );
        }
        let mut oversized = Command::new("qemu");
        assert!(DiskBus::Nvme
            .attach(
                &mut oversized,
                "target",
                &"x".repeat(21),
                None,
                SectorSize::Bytes512
            )
            .is_err());
        assert_eq!(oversized.get_args().count(), 0);
        assert_eq!(partition_name(DiskBus::Nvme.name(false), 2), "nvme0n1p2");
        assert_eq!(partition_name(DiskBus::Nvme.name(true), 2), "nvme1n1p2");
        assert_eq!(partition_name(DiskBus::Virtio.name(true), 2), "vdb2");
        assert_eq!(partition_name(DiskBus::Ahci.name(true), 2), "sdb2");
        let mut target = TargetDisk {
            path: PathBuf::new(),
            read_only: false,
            sector_size: SectorSize::Bytes512,
            bus: DiskBus::Virtio,
        };
        assert_eq!(target.install_name("/dev/vda"), "vdb");
        target.bus = DiskBus::Nvme;
        assert_eq!(target.install_name("/dev/vda"), "nvme0n1");
        assert_eq!(target.install_name("/dev/sr0"), "nvme0n1");
        let mut expected = inventory_expectation();
        expected.target_name = "nvme0n1";
        let nvme = INVENTORY_FIXTURE
            .replace("vda1", "nvme0n1p1")
            .replace("vda2", "nvme0n1p2")
            .replace("\"vda\"", "\"nvme0n1\"");
        validate_inventories(&inventory_console(&nvme, Some(&nvme)), &expected, true).unwrap();
        let invalid = nvme.replace("nvme0n1p2", "nvme0n12");
        assert!(validate_inventories(
            &inventory_console(&invalid, Some(&invalid)),
            &expected,
            true
        )
        .is_err());
        let target = TargetDisk {
            path: PathBuf::from("owned-fixture.img"),
            read_only: false,
            bus: DiskBus::Nvme,
            sector_size: SectorSize::Bytes4096,
        };
        let planned = target_plan(&target, "marker");
        let disk = planned.disk.as_ref().unwrap();
        assert!(matches!(disk.bus, DiskBus::Nvme));
        assert!(matches!(disk.sector_size, SectorSize::Bytes4096));
        let mut result = healthy_system();
        result.console = format!(
            "{} /dev/sr0\n{} uuid /dev/nvme0n1p2\n{}\n{}\n",
            protocol::MEDIA_MARKER,
            protocol::PARTITIONS_MARKER,
            protocol::DIRECT_MARKER,
            protocol::INSTALL_MARKER
        );
        require_installation(&result, "uuid", "/dev/sr0", &target).unwrap();
    }

    fn inventory_document(text: &str) -> Result<td_engine::json::Json, String> {
        diagnostic_document(text, protocol::MAX_INVENTORY_BYTES)
    }

    #[test]
    fn inventory_json_has_a_byte_and_nesting_bound_before_recursive_parse() {
        assert!(inventory_document(&format!(
            "{}{}",
            "{}",
            " ".repeat(protocol::MAX_INVENTORY_BYTES - 3)
        ))
        .is_ok());
        assert!(inventory_document(&format!(
            "{}{}",
            "{}",
            " ".repeat(protocol::MAX_INVENTORY_BYTES - 2)
        ))
        .is_err());
        assert!(inventory_document(&" ".repeat(protocol::MAX_INVENTORY_BYTES + 1)).is_err());
        assert!(inventory_document(&format!("{}0{}", "[".repeat(9), "]".repeat(9))).is_err());
        assert!(inventory_document(r#"{"text":"[[[[[[[[[\"{\\]"}"#).is_ok());
        assert!(inventory_document("{} trailing").is_err());
        assert!(inventory_document("}").is_err());
    }
}
