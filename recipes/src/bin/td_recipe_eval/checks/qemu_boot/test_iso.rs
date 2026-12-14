//! Interactive firmware boot of an operator-supplied ISO with a private disk.
use super::*;
use crate::checks::run::{private_dir, target_dir, Tools};
use std::os::unix::fs::{FileTypeExt, MetadataExt};

const DISK_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const USAGE: &str = "usage: test-iso ISO [--usb]";

pub(crate) struct Image {
    file: File,
    usb: bool,
}

pub(crate) fn parse(args: &[String]) -> Result<Image, String> {
    let (iso, usb) = match args {
        [iso] => (iso, false),
        [iso, flag] if flag == "--usb" => (iso, true),
        _ => return Err(USAGE.into()),
    };
    let file = open_iso(Path::new(iso))?;
    if !display_exists(
        env::var_os("WAYLAND_DISPLAY").as_deref().map(Path::new),
        env::var_os("XDG_RUNTIME_DIR").as_deref().map(Path::new),
    ) {
        return Err("test-iso requires a Wayland display socket for both boots".into());
    }
    Ok(Image { file, usb })
}

// A single inherited connection cannot serve two separate clients.
fn display_exists(name: Option<&Path>, runtime: Option<&Path>) -> bool {
    let name = name.unwrap_or_else(|| Path::new("wayland-0"));
    let is_socket = |path: &Path| fs::metadata(path).is_ok_and(|m| m.file_type().is_socket());
    if name.is_absolute() {
        return is_socket(name);
    }
    let Some(base) = runtime.filter(|p| p.is_absolute()) else {
        return false;
    };
    let mut bytes = [0; MAX_UNIX_SOCKET_PATH_BYTES];
    let mut out = bytes.as_mut_slice();
    if out.write_all(base.as_os_str().as_bytes()).is_err()
        || (!base.as_os_str().as_bytes().ends_with(b"/") && out.write_all(b"/").is_err())
        || out.write_all(name.as_os_str().as_bytes()).is_err()
    {
        return false;
    }
    let len = MAX_UNIX_SOCKET_PATH_BYTES - out.len();
    is_socket(Path::new(std::ffi::OsStr::from_bytes(
        bytes.get(..len).unwrap_or_default(),
    )))
}

pub(crate) fn run(runner: &RecipeCheckRunner, lock: File, image: Image) -> Result<(), String> {
    let admission = runner.admission;
    let base = match env::var_os("TMPDIR").filter(|v| !v.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => target_dir(runner)?,
    };
    let scratch = private_dir(runner, &base, "td-test-iso")?;
    let root = scratch.path();
    let (code, template) = native_server::firmware(runner, root)?;
    drop(lock);
    let media = fixture_path(admission, root, "media.iso")?;
    stage(image.file, &media).map_err(|e| native_console::error(admission, "copy held ISO", e))?;
    let disk = fixture_path(admission, root, "destination.raw")?;
    private_file(&disk)
        .and_then(|f| f.set_len(DISK_BYTES))
        .map_err(|e| native_console::error(admission, "create sparse disk", e))?;
    let tools = Tools::build(runner)?;
    let boot = |phase, vars_name, log_name, source| {
        let vars = fixture_path(admission, root, vars_name)?;
        efi::copy_input(&template, &vars)?;
        let serial = fixture_path(admission, root, log_name)?;
        eprintln!("test-iso: {phase} serial log: {}", serial.display());
        let out = private_file(&serial)
            .map_err(|e| native_console::error(admission, "create serial log", e))?;
        let mut command = tools.launch("window");
        command.env_remove("WAYLAND_SOCKET");
        firmware(&mut command, &code, &vars, &disk, source);
        let status = command
            .stdin(Stdio::null())
            .stdout(out)
            .status()
            .map_err(|e| native_console::error(admission, "start td-vmm session", e))?;
        if !status.success() {
            return Err(failure(phase, status, &serial));
        }
        Ok(())
    };
    eprintln!("test-iso: booting with a private 16 GiB sparse destination");
    eprintln!("test-iso: the guest can reach host loopback and the host's network");
    eprintln!("test-iso: reboot or shut down after installation. Closing the window cuts power.");
    boot(
        "installer",
        "install-vars.fd",
        "install-serial.log",
        Some((image.usb, media.as_path())),
    )?;
    eprint!("test-iso: type boot to start the destination, or press Enter to stop: ");
    std::io::stderr()
        .flush()
        .map_err(|error| format!("write boot prompt: {error}"))?;
    let mut answer = String::new();
    let read = std::io::stdin()
        .read_line(&mut answer)
        .map_err(|error| format!("read boot choice: {error}"))?;
    if read == 0 || answer.trim() != "boot" {
        eprintln!("test-iso: installed-disk boot skipped");
        return Ok(());
    }

    eprintln!(
        "test-iso: booting the destination with fresh firmware variables and no installation media"
    );
    boot(
        "installed disk",
        "installed-vars.fd",
        "installed-serial.log",
        None,
    )
}

fn private_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

// The monitor opens ordinary images with O_NOFOLLOW. Copy from the
// admitted description so replacing the original name cannot retarget it.
fn stage(file: File, path: &Path) -> std::io::Result<()> {
    let len = file.metadata()?.len();
    let mut out = private_file(path)?;
    if len == 0 || std::io::copy(&mut file.take(len), &mut out)? != len {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    out.sync_all()
}

fn failure(phase: &str, status: ExitStatus, serial_path: &Path) -> String {
    const TAIL_BYTES: u64 = 8192;
    let mut detail = format!("td-vmm {phase} exited {status}");
    let tail = (|| -> Result<Vec<u8>, std::io::Error> {
        let mut log = File::open(serial_path)?;
        let len = log.metadata()?.len();
        log.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES)))?;
        let mut bytes = Vec::new();
        log.take(TAIL_BYTES).read_to_end(&mut bytes)?;
        Ok(bytes)
    })();
    match tail {
        Ok(bytes) if !bytes.is_empty() => {
            detail.push_str("; serial log tail:\n");
            detail.push_str(&String::from_utf8_lossy(&bytes));
        }
        Ok(_) => detail.push_str("; serial log is empty"),
        Err(error) => detail.push_str(&format!("; cannot read serial log: {error}")),
    }
    detail
}

fn open_iso(iso: &Path) -> Result<File, String> {
    let metadata =
        fs::symlink_metadata(iso).map_err(|error| format!("inspect {}: {error}", iso.display()))?;
    if !metadata.file_type().is_file() || metadata.len() == 0 {
        return Err(format!(
            "{} must be a nonempty regular ISO file",
            iso.display()
        ));
    }
    // O_NOFOLLOW | O_NONBLOCK also closes the FIFO replacement race.
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(0o400000 | 0o4000)
        .open(iso)
        .map_err(|error| format!("open {}: {error}", iso.display()))?;
    let held = opened
        .metadata()
        .map_err(|error| format!("stat opened {}: {error}", iso.display()))?;
    if !held.is_file()
        || held.len() == 0
        || held.dev() != metadata.dev()
        || held.ino() != metadata.ino()
    {
        return Err(format!(
            "{} changed while opening its regular ISO file",
            iso.display()
        ));
    }
    Ok(opened)
}

fn firmware(
    command: &mut Command,
    code: &Path,
    vars: &Path,
    disk: &Path,
    media: Option<(bool, &Path)>,
) {
    command.arg("--ovmf").arg(code).arg(vars).args([
        "--memory-mib",
        "4096",
        "--net",
        "user",
        "--sound",
        "silent",
    ]);
    if let Some((usb, path)) = media {
        command
            .arg(if usb { "--usb-ro" } else { "--cdrom-ro" })
            .arg(path);
    }
    command.arg("--install-target").arg(disk);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_runtime_directory_alone_does_not_supply_a_display() {
        let runtime = TempDir::new_in(Path::new("/tmp"), "td-display").unwrap();
        let base = Some(runtime.path());
        assert!(!display_exists(None, base));
        let display = runtime.join("wayland-0");
        let _listener = std::os::unix::net::UnixListener::bind(&display).unwrap();
        assert!(display_exists(None, base));
        assert!(display_exists(Some(&display), None));
        assert!(!display_exists(Some(Path::new("missing")), base));
    }

    #[test]
    fn staging_holds_the_admitted_nonempty_regular_file() {
        let scratch = TempDir::new("td-test-image").unwrap();
        let empty = scratch.join("empty.iso");
        let image = scratch.join("image.iso");
        let link = scratch.join("link.iso");
        fs::write(&empty, []).unwrap();
        fs::write(&image, b"iso").unwrap();
        symlink(&image, &link).unwrap();
        assert!(open_iso(&scratch).is_err());
        assert!(open_iso(&empty).is_err());
        assert!(open_iso(&link).is_err());
        let file = open_iso(&image).unwrap();
        fs::rename(empty, &image).unwrap();
        let copy = scratch.join("copy");
        stage(file, &copy).unwrap();
        assert_eq!(fs::read(copy).unwrap(), b"iso");
    }

    #[test]
    fn firmware_boot_detaches_media_and_keeps_the_same_destination() {
        for source in [Some(false), Some(true), None] {
            let mut command = Command::new("td-vmm");
            firmware(
                &mut command,
                Path::new("code"),
                Path::new("vars"),
                Path::new("disk"),
                source.map(|usb| (usb, Path::new("a,b.iso"))),
            );
            let mut expected = vec![
                "--ovmf",
                "code",
                "vars",
                "--memory-mib",
                "4096",
                "--net",
                "user",
                "--sound",
                "silent",
            ];
            match source {
                Some(false) => expected.extend(["--cdrom-ro", "a,b.iso"]),
                Some(true) => expected.extend(["--usb-ro", "a,b.iso"]),
                None => (),
            }
            expected.extend(["--install-target", "disk"]);
            assert!(command.get_args().eq(expected));
        }
    }
}
