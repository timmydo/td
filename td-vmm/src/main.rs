#![deny(unsafe_code)]
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("td-vmm requires x86-64 Linux");

mod acpi;
mod ahci;
mod block;
mod boot;
mod disk_health;
mod endpoint;
mod firmware;
mod keyboard;
mod kvm;
mod modern;
mod network;
mod nvme;
mod optical;
mod pcie;
mod pointer;
mod rtc;
mod screen;
mod serial;
mod sound;
mod tis;
mod tpm;
mod usb_storage;
mod user_net;
mod user_tcp;
mod vbe;
mod virtio;
mod vm_port;
mod xhci;

use std::{
    env, fs::File, io, os::fd::AsFd, os::unix::ffi::OsStrExt, os::unix::fs::PermissionsExt,
    os::unix::net::UnixDatagram, path::Path, process::ExitCode,
};

const INPUT_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

fn input_endpoint(endpoint: &endpoint::Endpoint<'_>) -> io::Result<UnixDatagram> {
    let path = endpoint.bind_path()?;
    let socket = UnixDatagram::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    socket.set_read_timeout(Some(INPUT_WAIT))?;
    Ok(socket)
}

/// Receive one input datagram with a spare byte to reject truncated records.
/// Empty output lets the worker check for shutdown after a read timeout.
fn receive_input<'a>(socket: &UnixDatagram, buffer: &'a mut [u8]) -> io::Result<&'a [u8]> {
    match socket.recv(buffer) {
        Ok(n) if n < buffer.len() => buffer
            .get(..n)
            .ok_or_else(|| invalid("input datagram length")),
        Ok(_) => Ok(&[]),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            Ok(&[])
        }
        Err(e) => Err(e),
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// A process owning the instance directory may explicitly cut power. A blocked
/// vCPU still has to be stoppable after its supervisor exits.
/// The manager uses a connected, transient Linux abstract return address
/// for queries. Never resolve a sender-supplied filesystem path.
fn listen_control(
    endpoint: &endpoint::Endpoint<'_>,
    power: &'static firmware::Power,
) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let path = endpoint.bind_path()?;
    let socket = UnixDatagram::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    // An abandoned reply queue must not block force-stop.
    socket.set_write_timeout(Some(std::time::Duration::from_millis(10)))?;
    std::thread::Builder::new().spawn(move || loop {
        match control_request(&socket, power) {
            Ok(true) => std::process::exit(0),
            Ok(false) => (),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
            Err(_) => break,
        }
    })?;
    Ok(())
}

fn control_request(socket: &UnixDatagram, power: &firmware::Power) -> io::Result<bool> {
    use std::os::linux::net::SocketAddrExt;
    // A spare byte distinguishes truncated datagrams.
    let mut buf = [0; 7];
    let (n, peer) = socket.recv_from(&mut buf)?;
    let request = buf.get(..n).unwrap_or_default();
    match request {
        b"stop" => return Ok(true),
        b"wake" => power.wake(),
        b"button" => power.press_button(),
        b"status" | b"resume"
            if peer
                .as_abstract_name()
                .and_then(|name| name.strip_prefix(b"td-vmm-"))
                .is_some_and(|nonce| nonce.len() == 16) =>
        {
            if let Some(reply) = power.status(request == b"resume") {
                let _ = socket.send_to_addr(reply, &peer);
            }
        }
        _ => (),
    }
    Ok(false)
}

/// The largest direct `--acpi` guest. CPUID leaf 4 counts at most 64
/// cores in a package.
pub(crate) const MAX_CPUS: u8 = 64;
const MAX_MEMORY_MIB: usize = 65536;

fn guest_bytes(mib: &str) -> Option<usize> {
    let mib = mib.parse::<usize>().ok()?;
    Some(mib)
        .filter(|n| (256..=MAX_MEMORY_MIB).contains(n))
        .map(|n| n << 20)
}

fn cpu_count(text: &str) -> Option<u8> {
    text.parse().ok().filter(|n| (1..=MAX_CPUS).contains(n))
}

const DATA_DISK: &str = "--data-disk-rw";

/// A caller sizing a guest asks the monitor it will run.
fn limits(out: &mut impl io::Write) -> io::Result<()> {
    writeln!(out, "cpus {MAX_CPUS} memory-mib {MAX_MEMORY_MIB}")?;
    out.flush()
}

fn run(mut args: impl Iterator<Item = std::ffi::OsString>) -> io::Result<()> {
    let usage = || {
        invalid(
            "usage: td-vmm (KERNEL INITRAMFS 'kernel command line' | --ovmf CODE VARS) [--disk-ro RAW | --disk-rw RAW [--write-log NEW] | --cdrom-ro ISO [--cdrom-bus ahci] | --usb-ro RAW | --install-source-ro RAW] [--seed-ro RAW | --install-target RAW | --install-target-ro RAW] [--install-sector-size 512|4096] [--install-bus virtio|nvme|ahci] [--data-disk-rw RAW] [--sata-disk-rw RAW (up to twice)] [--disk-health sound|failing|silent|stuck] [--usb-stick RAW SOCKET] [--net isolated|user|public|pair-server|pair-server-time|pair-client|feed-guest|feed-server] [--dns ADDRESS] [--forward-ssh SOCKET] [--cloud azure|ec2|gce] [--endpoint-dir DIR DEVICE INODE] [--control SOCKET [--pause-on-full]] [--sound silent|NEW-WAV (up to twice)] [--sound-hotplug SOCKET] [--screen SOCKET] [--keyboard SOCKET] [--pointer SOCKET] [--vm-port SOCKET] [--serial-input SOCKET] [--acpi] [--tpm STATE] [--side-serial FILE] [--cut-at LINE] [--rtc-base YYYY-MM-DDTHH:MM:SSZ] [--memory-mib 256..65536] [--cpus 1..64] | --limits",
        )
    };
    let first = args.next().ok_or_else(usage)?;
    if first == "--limits" {
        // Naming the option asks whether this monitor has it.
        if args.next().is_some_and(|arg| arg != DATA_DISK) || args.next().is_some() {
            return Err(usage());
        }
        return limits(&mut io::stdout().lock());
    }
    let second = args.next().ok_or_else(usage)?;
    let third = args.next().ok_or_else(usage)?;
    let mut medium = None;
    let mut companion = None;
    let mut data_disk = None;
    let mut sata_disks = [None, None];
    let mut health = None;
    let mut install_sector_size = None;
    let mut bus_choice = None;
    let mut sata_cdrom = false;
    let mut nic = None;
    let mut user_net = None;
    let mut dns = None;
    let mut cloud = None;
    let mut endpoint_dir = None;
    let mut control = None;
    let mut pause_on_full = false;
    let mut write_log = None;
    let mut screen = None;
    let mut sound = [None, None];
    let mut hotplug = None;
    let mut usb_stick = None;
    let mut pointer = None;
    let mut vm_port = None;
    let mut forward_ssh = None;
    let mut keyboard = None;
    let mut serial_input = None;
    let mut cpus = None;
    let mut memory_bytes = None;
    let mut tpm_state = None;
    let mut side_serial = None;
    let mut cut = None;
    let mut rtc_base = None;
    let mut acpi = false;
    while let Some(flag) = args.next() {
        if flag == "--pause-on-full" && !pause_on_full {
            pause_on_full = true;
            continue;
        }
        if flag == "--acpi" && !acpi {
            acpi = true;
            continue;
        }
        let path = args.next().ok_or_else(usage)?;
        if (flag == "--disk-rw" || flag == "--disk-ro") && medium.is_none() {
            medium = Some(virtio::Medium::Disk(block::Block::open(
                path.as_ref(),
                flag == "--disk-rw",
            )?));
        } else if flag == DATA_DISK && data_disk.is_none() {
            data_disk = Some(block::Block::open(path.as_ref(), true)?);
        } else if flag == "--sata-disk-rw" {
            let slot = sata_disks
                .iter_mut()
                .find(|s| s.is_none())
                .ok_or_else(usage)?;
            *slot = Some(block::Block::open(path.as_ref(), true)?);
        } else if flag == "--disk-health" && health.is_none() {
            let word = path.to_str().and_then(disk_health::Health::parse);
            health = Some(word.ok_or_else(usage)?);
        } else if flag == "--write-log" && write_log.is_none() {
            write_log = Some(path);
        } else if flag == "--install-source-ro" && first == "--ovmf" && medium.is_none() {
            medium = Some(virtio::Medium::InstallSource(block::Block::open(
                path.as_ref(),
                false,
            )?));
        } else if flag == "--cdrom-ro" && first == "--ovmf" && medium.is_none() {
            medium = Some(virtio::Medium::Optical(optical::Drive::open(
                path.as_ref(),
            )?));
        } else if flag == "--cdrom-bus" && !sata_cdrom {
            sata_cdrom = match path.to_str() {
                Some("ahci") => true,
                _ => return Err(usage()),
            };
        } else if flag == "--usb-ro" && medium.is_none() {
            medium = Some(virtio::Medium::Usb(block::Block::open(
                path.as_ref(),
                false,
            )?));
        } else if flag == "--usb-stick" && usb_stick.is_none() {
            let socket = args.next().ok_or_else(usage)?;
            usb_stick = Some((block::Block::open(path.as_ref(), true)?, socket));
        } else if let Some(public) = path
            .to_str()
            .filter(|_| flag == "--net" && nic.is_none() && user_net.is_none())
            .and_then(user_net::mode)
        {
            user_net = Some(public);
        } else if flag == "--dns" && dns.is_none() {
            let address = path.to_str().and_then(user_net::resolver_flag);
            dns = Some(address.ok_or_else(usage)?);
        } else if flag == "--net" && nic.is_none() && user_net.is_none() {
            nic = Some(match path.to_str() {
                Some("isolated") => network::Nic::isolated(),
                Some(role @ ("pair-server" | "pair-server-time" | "pair-client")) => {
                    let fd = io::stdin().as_fd().try_clone_to_owned()?;
                    let nic = network::Nic::paired(UnixDatagram::from(fd), role == "pair-client")?;
                    if role == "pair-server-time" {
                        nic.with_time()
                    } else {
                        nic
                    }
                }
                Some(role @ ("feed-guest" | "feed-server")) => {
                    let fd = io::stdin().as_fd().try_clone_to_owned()?;
                    network::Nic::feed_pair(UnixDatagram::from(fd), role == "feed-server")?
                }
                _ => return Err(usage()),
            });
        } else if flag == "--cloud" && cloud.is_none() {
            cloud = Some(match path.to_str() {
                Some("azure") => boot::Cloud::Azure,
                Some("ec2") => boot::Cloud::Ec2,
                Some("gce") => boot::Cloud::Gce,
                _ => return Err(usage()),
            });
        } else if flag == "--seed-ro" && companion.is_none() {
            companion = Some(virtio::Companion::Seed(path));
        } else if (flag == "--install-target" || flag == "--install-target-ro")
            && companion.is_none()
        {
            companion = Some(virtio::Companion::InstallTarget(
                block::Block::install_target(path.as_ref(), flag == "--install-target")?,
            ));
        } else if flag == "--install-sector-size" && install_sector_size.is_none() {
            install_sector_size = Some(match path.to_str() {
                Some("512") => 512,
                Some("4096") => 4096,
                _ => return Err(usage()),
            });
        } else if flag == "--install-bus" && bus_choice.is_none() {
            bus_choice = Some(match path.to_str() {
                Some("virtio") => None,
                Some("nvme") => Some(virtio::Interface::Nvme),
                Some("ahci") => Some(virtio::Interface::Ahci),
                _ => return Err(usage()),
            });
        } else if flag == "--serial-input" && serial_input.is_none() {
            serial_input = Some(path);
        } else if flag == "--keyboard" && keyboard.is_none() {
            keyboard = Some(path);
        } else if flag == "--pointer" && pointer.is_none() {
            pointer = Some(path);
        } else if flag == "--forward-ssh" && forward_ssh.is_none() {
            forward_ssh = Some(path);
        } else if flag == "--vm-port" && vm_port.is_none() {
            vm_port = Some(path);
        } else if flag == "--sound-hotplug" && hotplug.is_none() {
            hotplug = Some(path);
        } else if flag == "--sound" {
            let slot = sound.iter_mut().find(|s| s.is_none()).ok_or_else(usage)?;
            *slot = Some(path);
        } else if flag == "--screen" && screen.is_none() {
            screen = Some(path);
        } else if flag == "--endpoint-dir" && endpoint_dir.is_none() {
            let mut number = || {
                args.next()
                    .and_then(|value| value.to_str()?.parse::<u64>().ok())
                    .ok_or_else(usage)
            };
            endpoint_dir = Some(endpoint::Directory::open(
                Path::new(&path),
                number()?,
                number()?,
            )?);
        } else if flag == "--control" && control.is_none() {
            control = Some(path);
        } else if flag == "--tpm" && tpm_state.is_none() {
            tpm_state = Some(path);
        } else if flag == "--side-serial" && side_serial.is_none() {
            side_serial = Some(side_file(Path::new(&path))?);
        } else if flag == "--cut-at" && cut.is_none() {
            cut = Some(serial::Cut::new(path.as_bytes()).ok_or_else(usage)?);
        } else if flag == "--rtc-base" && rtc_base.is_none() {
            rtc_base = Some(path.to_str().and_then(rtc_time).ok_or_else(usage)?);
        } else if flag == "--cpus" && cpus.is_none() {
            cpus = Some(path.to_str().and_then(cpu_count).ok_or_else(usage)?);
        } else if flag == "--memory-mib" && memory_bytes.is_none() {
            memory_bytes = Some(path.to_str().and_then(guest_bytes).ok_or_else(usage)?);
        } else {
            return Err(usage());
        }
    }
    if let Some(bytes) = install_sector_size {
        let Some(virtio::Companion::InstallTarget(target)) = &mut companion else {
            return Err(invalid(
                "--install-sector-size requires an installer target",
            ));
        };
        target.set_sector_size(bytes)?;
        if let Some(virtio::Medium::Disk(other)) = &mut medium {
            other.set_sector_size(bytes)?;
        }
    }
    if let Some(public) = user_net {
        // No resolver still gives the guest everything but 10.0.2.3. A
        // public guest takes only an explicit, globally reachable one:
        // resolv.conf almost always names a loopback or LAN resolver.
        let resolver = if public {
            if dns.is_some_and(|d| !user_net::global(d.ip().octets())) {
                return Err(invalid(
                    "--net public needs a globally reachable --dns resolver",
                ));
            }
            if dns.is_none() {
                eprintln!("td-vmm: --net public without --dns: the guest has no resolver");
            }
            dns
        } else {
            dns.or_else(user_net::system_resolver)
        };
        nic = Some(network::Nic::user(user_net::Egress { resolver, public })?);
    } else if dns.is_some() {
        return Err(invalid("--dns requires --net user or public"));
    } else if forward_ssh.is_some() {
        return Err(invalid("--forward-ssh requires --net user or public"));
    }
    if cloud.is_some() {
        nic.as_mut().ok_or_else(usage)?.cloud_route()?;
    }
    let ovmf = first == "--ovmf";
    // Firmware boots always have ACPI; a TPM needs it to be found.
    if (ovmf && acpi) || (tpm_state.is_some() && !ovmf && !acpi) {
        return Err(usage());
    }
    let has_medium =
        medium.is_some() || matches!(companion, Some(virtio::Companion::InstallTarget(_)));
    if ovmf && (cloud.is_some() || !has_medium) {
        return Err(invalid(
            "OVMF requires a boot medium and does not accept --cloud",
        ));
    }
    let cpus = cpus.unwrap_or(1);
    if cpus > 1 && (!acpi || cut.is_some()) {
        return Err(invalid(
            "multiple CPUs require a direct --acpi boot without --cut-at",
        ));
    }
    let bytes = memory_bytes.unwrap_or(256 << 20);
    if sata_cdrom {
        let Some(virtio::Medium::Optical(drive)) = medium.take() else {
            return Err(invalid("--cdrom-bus requires --cdrom-ro"));
        };
        medium = Some(virtio::Medium::SataOptical(drive));
    }
    let interface = bus_choice.flatten();
    if pause_on_full {
        match &mut medium {
            Some(virtio::Medium::Disk(disk))
                if control.is_some() && disk.writable() && interface.is_none() =>
            {
                disk.pause_on_full(&firmware::POWER);
            }
            _ => {
                return Err(invalid(
                    "--pause-on-full needs --control and a virtio --disk-rw",
                ))
            }
        }
    }
    if matches!(interface, Some(virtio::Interface::Ahci)) && install_sector_size == Some(4096) {
        return Err(invalid("AHCI installer disks have 512-byte sectors"));
    }
    if let Some(path) = write_log {
        match &mut medium {
            Some(virtio::Medium::Disk(disk)) if disk.writable() && interface.is_none() => {
                disk.log_writes(path.as_ref())?;
            }
            _ => return Err(invalid("--write-log needs a virtio --disk-rw")),
        }
    }
    let mut bus = virtio::Bus::with_storage(
        medium,
        companion,
        nic,
        interface,
        bytes.min(boot::LOW_LIMIT),
    )?;
    if let Some(disk) = data_disk {
        if ovmf {
            return Err(invalid("--data-disk-rw requires a direct boot"));
        }
        bus.data_disk(disk)?;
    }
    for disk in sata_disks.into_iter().flatten() {
        bus.sata_disk(disk, bytes.min(boot::LOW_LIMIT))?;
    }
    if let Some(health) = health {
        bus.disk_health(health)?;
    }
    let usb_port = match usb_stick {
        Some((disk, socket)) => {
            bus.usb_stick(disk, bytes.min(boot::LOW_LIMIT))?;
            Some(socket)
        }
        None => None,
    };
    if vm_port.is_some() {
        bus.vm_port = Some(modern::Function::with_backend(
            vm_port::Port::default(),
            bytes.min(boot::LOW_LIMIT),
            0xe000_3000,
        ));
    }
    if pointer.is_some() {
        bus.pointer = Some(modern::Function::with_backend(
            pointer::Tablet::default(),
            bytes.min(boot::LOW_LIMIT),
            0xe0002000,
        ));
    }
    if hotplug.is_some() {
        // The hotplug port signals on line 10, which no routing table names.
        if !sound.iter().all(Option::is_some) || ovmf || acpi {
            return Err(usage());
        }
        bus.port_slot = Some(pcie::Port::new());
    }
    for (slot, (dest, path)) in bus.sound.iter_mut().zip(sound).enumerate() {
        let Some(path) = path else { continue };
        *dest = Some(sound::Device::new(
            (path != "silent").then(|| Path::new(&path)),
            bytes.min(boot::LOW_LIMIT),
            0xe000_0000 + (slot as u32) * 4096,
        )?);
    }
    if ovmf {
        bus.enable_firmware_chipset();
    }
    let mut memory = kvm::Ram::new(if bytes > boot::LOW_LIMIT {
        boot::HIGH_BASE + (bytes - boot::LOW_LIMIT)
    } else {
        bytes
    })?;
    let boot = if ovmf {
        let budget = td_alloc::Budget::with_reservation_limit(4 << 20, usize::MAX)
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
        kvm::Boot::Ovmf(firmware::load(
            Path::new(&second),
            Path::new(&third),
            &budget,
        )?)
    } else {
        kvm::Boot::Linux(boot::load(
            memory.bytes(),
            File::open(first)?,
            File::open(second)?,
            third.as_bytes(),
            screen.is_some(),
        )?)
    };
    if let Some(cloud) = cloud {
        boot::cloud_identity(memory.bytes(), cloud)?;
    }
    // A direct boot's tables go into RAM now, before KVM registers it. They
    // must equal what firmware::Platform::new builds for fw_cfg, so both
    // take the low-RAM end, whether a TPM is attached, and whether a
    // control socket exists to wake a guest suspended to RAM and press its
    // power button.
    if acpi {
        acpi::Tables::new(
            bytes.min(boot::LOW_LIMIT),
            tpm_state.is_some(),
            control.is_some(),
            cpus,
        )
        .and_then(|tables| tables.place(memory.bytes()))
        .ok_or_else(|| invalid("ACPI tables do not fit the direct-boot window"))?;
    }
    let tpm = tpm_state
        .map(|path| tpm::Device::open(Path::new(&path)))
        .transpose()?;
    let endpoint = |name: &Option<std::ffi::OsString>| {
        name.as_deref()
            .map(|name| endpoint::Endpoint::new(name, endpoint_dir.as_ref()))
            .transpose()
    };
    kvm::execute(
        memory,
        boot,
        bus,
        endpoint::Endpoints {
            control: endpoint(&control)?,
            screen: endpoint(&screen)?,
            keyboard: endpoint(&keyboard)?,
            serial_input: endpoint(&serial_input)?,
            hotplug: endpoint(&hotplug)?,
            usb_port: endpoint(&usb_port)?,
            pointer: endpoint(&pointer)?,
            vm_port: endpoint(&vm_port)?,
            forward_ssh: endpoint(&forward_ssh)?,
        },
        tpm,
        acpi.then_some(cpus),
        kvm::Legacy {
            serial: serial::Port::new(side_serial, cut),
            clock: rtc::Clock::new(rtc_base),
        },
    )
}

/// `--rtc-base`'s UTC time, exactly `YYYY-MM-DDTHH:MM:SSZ`, as Unix
/// seconds; anything else, or a time that does not exist, is refused.
fn rtc_time(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let separators = [
        (4, b'-'),
        (7, b'-'),
        (10, b'T'),
        (13, b':'),
        (16, b':'),
        (19, b'Z'),
    ];
    if bytes.len() != 20
        || separators
            .iter()
            .any(|&(at, byte)| bytes.get(at) != Some(&byte))
    {
        return None;
    }
    let number = |from: usize, to: usize| -> Option<u32> {
        bytes.get(from..to)?.iter().try_fold(0u32, |sum, &digit| {
            digit
                .is_ascii_digit()
                .then(|| sum * 10 + u32::from(digit - b'0'))
        })
    };
    let date = td_civil::Civil::new(
        i32::try_from(number(0, 4)?).ok()?,
        u8::try_from(number(5, 7)?).ok()?,
        u8::try_from(number(8, 10)?).ok()?,
        u8::try_from(number(11, 13)?).ok()?,
        u8::try_from(number(14, 16)?).ok()?,
        u8::try_from(number(17, 19)?).ok()?,
    );
    date.is_valid()
        .then(|| td_civil::civil_to_unix_utc(&date))
        .flatten()
}

/// COM2's output: an empty regular file the caller created, appended to,
/// never reached through a symlink, never blocked on as a FIFO, never
/// this process's terminal, and locked so no second monitor appends.
fn side_file(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    // O_APPEND as a flag: the allocation guard reads `.append(` as growth.
    const APPEND_NO_CONTROLLING_TERMINAL: i32 = 0o2000 | 0o400;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(tpm::NO_FOLLOW_OR_BLOCK | APPEND_NO_CONTROLLING_TERMINAL)
        .open(path)?;
    let info = file.metadata()?;
    if !info.is_file() || info.len() != 0 {
        return Err(invalid("--side-serial needs an empty regular file"));
    }
    file.try_lock()
        .map_err(|_| invalid("another monitor holds this side file"))?;
    Ok(file)
}

fn main() -> ExitCode {
    match run(env::args_os().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("td-vmm: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn control_replies_only_to_ephemeral_clients_and_never_accepts_prefixes() -> io::Result<()> {
        use std::io::Read;
        use std::os::{linux::net::SocketAddrExt, unix::net::SocketAddr};
        let root = td_fs::TempDir::new("td-ctl")?;
        let path = root.join("ctl");
        let socket = UnixDatagram::bind(&path)?;
        let power = firmware::Power::new();
        let plain = UnixDatagram::bind(root.join("plain"))?;
        plain.set_nonblocking(true)?;
        for command in [b"status".as_slice(), b"resume", b"wake!", b"stop!"] {
            plain.send_to(command, &path)?;
            assert!(!control_request(&socket, &power)?);
        }
        assert_eq!(
            plain.recv(&mut [0; 16]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let mut name = *b"td-vmm-0123456789abcdef";
        File::open("/dev/urandom")?.read_exact(name.get_mut(7..).unwrap())?;
        power.suspend()?;
        let mut wrong = name;
        *wrong.first_mut().unwrap() = b'x';
        let long = [name.as_slice(), b"!"].concat();
        for bad in [wrong.as_slice(), name.get(..22).unwrap(), &long] {
            let client = UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(bad)?)?;
            client.send_to(b"resume", &path)?;
            assert!(!control_request(&socket, &power)?);
            assert_eq!(power.status(false), Some(b"suspended".as_slice()));
        }
        let client = UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(name)?)?;
        client.connect(&path)?;
        client.set_nonblocking(true)?;
        for command in [b"status!", b"resume!"] {
            client.send(command)?;
            assert!(!control_request(&socket, &power)?);
        }
        let mut reply = [0; 10];
        assert_eq!(
            client.recv(&mut reply).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        // The manager can see the suspend marker before the vCPU waits.
        for (command, state) in [
            (b"status", b"suspended".as_slice()),
            (b"resume", b"resuming"),
            (b"status", b"resuming"),
        ] {
            client.send(command)?;
            assert!(!control_request(&socket, &power)?);
            let n = client.recv(&mut reply)?;
            assert_eq!(reply.get(..n), Some(state));
        }
        power.wait_for_wake()?;
        power.resumed()?;
        client.send(b"status")?;
        assert!(!control_request(&socket, &power)?);
        let n = client.recv(&mut reply)?;
        assert_eq!(reply.get(..n), Some(b"running".as_slice()));
        // A press needs no return address; a longer request is no press.
        plain.send_to(b"button!", &path)?;
        assert!(!control_request(&socket, &power)?);
        assert!(!power.take_button()?);
        UnixDatagram::unbound()?.send_to(b"button", &path)?;
        assert!(!control_request(&socket, &power)?);
        assert!(power.wait_for_button()?);
        assert!(power.take_button()?);
        power.stop_button();
        assert!(!power.wait_for_button()?);
        UnixDatagram::unbound()?.send_to(b"stop", &path)?;
        assert!(control_request(&socket, &power)?);
        Ok(())
    }

    #[test]
    fn multicore_control_passes_argument_checks_but_precise_cuts_do_not() {
        let probe = |options: &[&str]| {
            // The empty kernel path stops the accepted case before KVM.
            run(["", "", "", "--cpus", "2", "--control", "ctl"]
                .into_iter()
                .chain(options.iter().copied())
                .map(Into::into))
            .unwrap_err()
            .kind()
        };
        assert_eq!(probe(&["--acpi"]), io::ErrorKind::NotFound);
        assert_eq!(probe(&[]), io::ErrorKind::InvalidData);
        assert_eq!(
            probe(&["--acpi", "--cut-at", "halt"]),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn the_router_modes_take_a_resolver_and_exclude_other_nics() {
        assert_eq!(user_net::mode("user"), Some(false));
        assert_eq!(user_net::mode("public"), Some(true));
        for other in ["isolated", "pair-server", "feed-guest", "Public", ""] {
            assert_eq!(user_net::mode(other), None, "{other}");
        }
        let probe = |options: &[&str]| {
            // The empty kernel path stops the accepted case before KVM.
            run(["", "", ""]
                .into_iter()
                .chain(options.iter().copied())
                .map(Into::into))
            .unwrap_err()
            .kind()
        };
        for accepted in [
            &["--net", "public"][..],
            &["--net", "public", "--dns", "1.1.1.1"],
            &["--dns", "1.1.1.1:53", "--net", "user"],
        ] {
            assert_eq!(probe(accepted), io::ErrorKind::NotFound, "{accepted:?}");
        }
        for refused in [
            &["--dns", "1.1.1.1"][..],
            &["--net", "public", "--net", "user"],
            &["--net", "user", "--net", "isolated"],
            &["--net", "public", "--dns", "127.0.0.53"],
            &["--dns", "192.168.1.1", "--net", "public"],
            &["--net", "isolated", "--net", "public"],
            &["--forward-ssh", "ssh"],
            &["--net", "isolated", "--forward-ssh", "ssh"],
            &[
                "--net",
                "public",
                "--forward-ssh",
                "a",
                "--forward-ssh",
                "b",
            ],
        ] {
            assert_eq!(probe(refused), io::ErrorKind::InvalidData, "{refused:?}");
        }
        for accepted in [
            &["--net", "public", "--forward-ssh", "ssh"][..],
            &["--forward-ssh", "ssh", "--net", "user"],
        ] {
            assert_eq!(probe(accepted), io::ErrorKind::NotFound, "{accepted:?}");
        }
    }

    #[test]
    fn write_log_needs_a_writable_virtio_primary() -> io::Result<()> {
        let root = td_fs::TempDir::new("td-vmm-trace-args")?;
        let image = root.join("disk");
        let trace = root.join("trace");
        File::create(&image)?.set_len(512)?;
        let probe = |args: &[&str]| {
            run(["", "", "", "--write-log", "trace"]
                .into_iter()
                .chain(args.iter().copied())
                .map(|value| match value {
                    "disk" => image.as_os_str().to_owned(),
                    "trace" => trace.as_os_str().to_owned(),
                    _ => value.into(),
                }))
            .unwrap_err()
            .kind()
        };
        for invalid in [
            &[][..],
            &["--disk-ro", "disk"],
            &["--install-target", "disk"],
            &["--disk-rw", "disk", "--install-bus", "nvme"],
            &["--disk-rw", "disk", "--install-bus", "ahci"],
            &["--disk-rw", "disk", "--write-log", "trace"],
        ] {
            assert_eq!(probe(invalid), io::ErrorKind::InvalidData);
            assert!(!trace.exists());
        }
        assert_eq!(probe(&["--disk-rw", "disk"]), io::ErrorKind::NotFound);
        assert!(trace.exists());
        Ok(())
    }

    #[test]
    fn pause_on_full_requires_a_controlled_writable_virtio_disk() -> io::Result<()> {
        let root = td_fs::TempDir::new("td-pause")?;
        let image = root.join("disk");
        File::create(&image)?.set_len(512)?;
        let path = image.as_os_str();
        let probe = |args: &[&str]| {
            run(["", "", "", "--pause-on-full"]
                .into_iter()
                .chain(args.iter().copied())
                .map(|value| {
                    if value == "disk" {
                        path.to_owned()
                    } else {
                        value.into()
                    }
                }))
            .unwrap_err()
            .kind()
        };
        for invalid in [
            &["--control", "ctl"][..],
            &["--disk-rw", "disk"],
            &["--control", "ctl", "--disk-ro", "disk"],
            &[
                "--control",
                "ctl",
                "--disk-rw",
                "disk",
                "--install-bus",
                "nvme",
            ],
        ] {
            assert_eq!(probe(invalid), io::ErrorKind::InvalidData);
        }
        assert_eq!(
            probe(&["--disk-rw", "disk", "--control", "ctl"]),
            io::ErrorKind::NotFound
        );
        Ok(())
    }

    #[test]
    fn cpu_counts_fit_the_machine() {
        for count in 1..=64 {
            assert_eq!(cpu_count(&count.to_string()), Some(count));
        }
        for invalid in ["0", "65", "256", "-1", "1.5", ""] {
            assert_eq!(cpu_count(invalid), None);
        }
    }

    #[test]
    fn limits_name_the_accepted_guest_alone() -> io::Result<()> {
        let mut out = Vec::new();
        limits(&mut out)?;
        assert_eq!(out, b"cpus 64 memory-mib 65536\n");
        // Seen as success only where the option exists.
        run(["--limits", DATA_DISK].into_iter().map(Into::into))?;
        for args in [
            &["--limits", "extra"][..],
            &["--limits", DATA_DISK, "extra"],
            &["kernel", "initrd", "cmdline", "--limits"],
        ] {
            let error = run(args.iter().map(Into::into)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
        assert!(run(["--limits"].into_iter().map(Into::into)).is_ok());
        Ok(())
    }

    #[test]
    fn guest_memory_is_bounded_before_conversion_to_bytes() {
        for mib in [256, 3072, 4096, 4097, 8192, 12288, 16384, 32768, 65536] {
            assert_eq!(guest_bytes(&mib.to_string()), Some(mib << 20));
        }
        for invalid in ["255", "65537", "18446744073709551615", "12G"] {
            assert_eq!(guest_bytes(invalid), None);
        }
    }

    #[test]
    fn the_rtc_base_is_a_utc_time_with_z() {
        assert_eq!(rtc_time("2026-10-29T23:11:00Z"), Some(1_793_315_460));
        assert_eq!(rtc_time("2026-10-29T23:11:00"), None);
        assert_eq!(rtc_time("2026-10-29T23:11:00+01:00"), None);
        assert_eq!(rtc_time("yesterdayZ"), None);
        assert_eq!(rtc_time("2026-10-29T23:11:99Z"), None);
        assert_eq!(rtc_time("2026-02-30T00:00:00Z"), None);
        assert_eq!(rtc_time("2026-10-29T23:11Z"), None);
        assert_eq!(rtc_time("2026-10-29 23:11:00Z"), None);
        assert_eq!(rtc_time("1970-01-01T00:00:00Z"), Some(0));
    }

    #[test]
    fn the_side_file_must_be_an_empty_regular_file_never_followed() {
        let scratch = td_fs::TempDir::new("td-vmm-side").unwrap();
        let empty = scratch.path().join("side");
        std::fs::write(&empty, b"").unwrap();
        assert!(side_file(&empty).is_ok());
        let full = scratch.path().join("full");
        std::fs::write(&full, b"stale").unwrap();
        assert!(side_file(&full).is_err());
        let link = scratch.path().join("link");
        std::os::unix::fs::symlink(&empty, &link).unwrap();
        assert!(side_file(&link).is_err());
        assert!(side_file(scratch.path()).is_err());
        assert!(side_file(&scratch.path().join("missing")).is_err());
        // Special files are refused without blocking: a socket's open
        // fails, and a character device is no regular file.
        let socket = scratch.path().join("socket");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(side_file(&socket).is_err());
        assert!(side_file(Path::new("/dev/null")).is_err());
        // A second monitor cannot append to the file one holds.
        let fresh = scratch.path().join("held");
        std::fs::write(&fresh, b"").unwrap();
        let _held = side_file(&fresh).unwrap();
        assert!(side_file(&fresh).is_err());
    }
}
