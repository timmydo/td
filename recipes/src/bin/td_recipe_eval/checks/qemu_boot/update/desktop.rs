//! The installed viewer and helper share an enrolled guest's ordinary session.
//! The monitor observes physical scanout independently of both desktop streams.

use super::super as boot;
use super::{Guest, Options, Result};
use crate::check_runner::RecipeCheckRunner;
use std::fs::{self, File, Permissions};
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use td_engine::allocation;

const RECORD: &str = "td-secret/tests/login_record_vectors.txt";
const WAIT: Duration = Duration::from_secs(40);

fn error(admission: &allocation::Alloc, e: impl std::fmt::Display) -> String {
    allocation::format_in(admission, format_args!("{e}")).unwrap_or_default()
}

fn no_storage<T>(_: T) -> String {
    String::new()
}

fn child(admission: &allocation::Alloc, parent: &Path, name: &str) -> Result<PathBuf> {
    let parent = parent.as_os_str().as_bytes();
    let separator = !parent.is_empty() && !parent.ends_with(b"/") && !name.is_empty();
    let size = parent
        .len()
        .checked_add(usize::from(separator))
        .and_then(|size| size.checked_add(name.len()))
        .ok_or_else(String::new)?;
    let mut bytes = allocation::with_capacity_in(admission, size).map_err(no_storage)?;
    allocation::extend_from_slice_in(admission, &mut bytes, parent).map_err(no_storage)?;
    if separator {
        allocation::push_in(admission, &mut bytes, b'/').map_err(no_storage)?;
    }
    allocation::extend_from_slice_in(admission, &mut bytes, name.as_bytes()).map_err(no_storage)?;
    Ok(std::ffi::OsString::from_vec(bytes).into())
}

fn read_file(admission: &allocation::Alloc, path: &Path, limit: usize) -> Result<Vec<u8>> {
    let mut input = File::open(path).map_err(|e| error(admission, e))?;
    let length = input.metadata().map_err(|e| error(admission, e))?.len();
    if length > limit as u64 {
        return Err(error(admission, "desktop oracle input exceeds bound"));
    }
    let mut bytes = allocation::with_capacity_in(admission, length as usize).map_err(no_storage)?;
    let mut chunk = [0u8; 8192];
    loop {
        let n = input.read(&mut chunk).map_err(|e| error(admission, e))?;
        if n == 0 {
            return Ok(bytes);
        }
        if n > limit.saturating_sub(bytes.len()) {
            return Err(error(admission, "desktop oracle input exceeds bound"));
        }
        allocation::extend_from_slice_in(
            admission,
            &mut bytes,
            chunk
                .get(..n)
                .ok_or_else(|| error(admission, "invalid read count"))?,
        )
        .map_err(no_storage)?;
    }
}

fn text_file(admission: &allocation::Alloc, path: &Path, limit: usize) -> Result<String> {
    String::from_utf8(read_file(admission, path, limit)?).map_err(|e| error(admission, e))
}

// Reserve the longest relative name before creating anything on the seed.
struct StagePath {
    bytes: Vec<u8>,
    base: usize,
}
impl StagePath {
    fn new<'a>(
        admission: &allocation::Alloc,
        root: &Path,
        names: impl Iterator<Item = &'a str>,
    ) -> Result<Self> {
        let root = root.as_os_str().as_bytes();
        let slash = !root.is_empty() && !root.ends_with(b"/");
        let capacity = root
            .len()
            .checked_add(usize::from(slash))
            .and_then(|n| n.checked_add(names.map(str::len).max().unwrap_or(0)))
            .ok_or_else(String::new)?;
        let mut bytes = allocation::with_capacity_in(admission, capacity).map_err(no_storage)?;
        allocation::extend_from_slice_in(admission, &mut bytes, root).map_err(no_storage)?;
        if slash {
            allocation::push_in(admission, &mut bytes, b'/').map_err(no_storage)?;
        }
        Ok(Self {
            base: bytes.len(),
            bytes,
        })
    }
    fn at(&mut self, admission: &allocation::Alloc, name: &str) -> Result<&Path> {
        self.bytes.truncate(self.base);
        allocation::extend_from_slice_in(admission, &mut self.bytes, name.as_bytes())
            .map_err(no_storage)?;
        Ok(Path::new(std::ffi::OsStr::from_bytes(&self.bytes)))
    }
}

pub(in super::super) fn stage(
    admission: &allocation::Alloc,
    keys: &Path,
    seed: &Path,
) -> Result<()> {
    const DIRS: &[(&str, u32)] = &[
        ("@var/lib", 0o755),
        ("@var/lib/td", 0o755),
        ("@var/home", 0o755),
        ("@var/lib/td/login", 0o700),
        ("@var/lib/td/ssh", 0o700),
    ];
    const COPIES: &[(&str, &str)] = &[
        ("key.pub", "@var/home/tester/.ssh/authorized_keys"),
        ("host", "@var/lib/td/ssh/ssh_host_ed25519_key"),
        ("host.pub", "@var/lib/td/ssh/ssh_host_ed25519_key.pub"),
    ];
    const RECORD_PATH: &str = "@var/lib/td/login/1000";
    const SSH_DIR: &str = "@var/home/tester/.ssh";
    const VECTORS: &str = "public-vectors";
    let mut dest = StagePath::new(
        admission,
        seed,
        DIRS.iter()
            .map(|(d, _)| *d)
            .chain(COPIES.iter().map(|(_, d)| *d))
            .chain([RECORD_PATH, SSH_DIR]),
    )?;
    let mut source = StagePath::new(
        admission,
        keys,
        COPIES.iter().map(|(s, _)| *s).chain([VECTORS]),
    )?;
    let vectors = text_file(admission, source.at(admission, VECTORS)?, 64 * 1024)?;
    let encoded = vectors
        .lines()
        .find_map(|line| line.strip_prefix("record "))
        .ok_or_else(|| error(admission, "missing enrollment fixture"))?;
    if !encoded.len().is_multiple_of(2) || !encoded.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(error(admission, "incomplete enrollment fixture"));
    }
    for &(dir, mode) in DIRS {
        let path = dest.at(admission, dir)?;
        fs::create_dir_all(path)
            .and_then(|()| fs::set_permissions(path, Permissions::from_mode(mode)))
            .map_err(|e| error(admission, e))?;
    }
    fs::create_dir_all(dest.at(admission, SSH_DIR)?).map_err(|e| error(admission, e))?;
    for &(from, to) in COPIES {
        fs::copy(source.at(admission, from)?, dest.at(admission, to)?)
            .map_err(|e| error(admission, e))?;
    }
    let record_path = dest.at(admission, RECORD_PATH)?;
    let mut record = super::create_private(record_path).map_err(|e| {
        error(
            admission,
            format_args!("create {}: {e}", record_path.display()),
        )
    })?;
    for pair in encoded.as_bytes().as_chunks::<2>().0 {
        let byte = u8::from_str_radix(
            std::str::from_utf8(pair).map_err(|e| error(admission, e))?,
            16,
        )
        .map_err(|e| error(admission, e))?;
        record.write_all(&[byte]).map_err(|e| error(admission, e))?;
    }
    Ok(())
}

fn wait<T>(
    admission: &allocation::Alloc,
    what: &str,
    deadline: Instant,
    mut poll: impl FnMut() -> Result<Option<T>>,
) -> Result<T> {
    let end = deadline.min(Instant::now() + WAIT);
    loop {
        if Instant::now() >= end {
            return Err(error(
                admission,
                format_args!("timed out waiting for {what}"),
            ));
        }
        if let Some(value) = poll()? {
            return Ok(value);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn binary(
    admission: &allocation::Alloc,
    runner: &RecipeCheckRunner,
    name: &str,
) -> Result<PathBuf> {
    runner.prepare_recipe_target(name)?;
    let output = runner.build_plan(name)?;
    let bin = child(admission, &runner.ladder_out_from(&output, name)?, "bin")?;
    child(admission, &bin, name)
}

fn lock(admission: &allocation::Alloc, guest: &mut Guest, work: &Path) -> Result<()> {
    guest
        .screen_until(
            &child(admission, work, "physical.ppm")?,
            WAIT,
            "enrolled physical lock",
            boot::secret::desktop_locked,
        )
        .map(|_| ())
}

// mkfs maps the host seed owner to guest root. Set the primary home and
// key owners on the private fixture disk before booting the stock selector.
fn provision_home(
    admission: &allocation::Alloc,
    vmm: &Path,
    options: &mut Options,
    deadline: Instant,
) -> Result<()> {
    use td_engine::cpio::{self, Entry, Kind};
    let initial = child(admission, &options.work, "fixture-initramfs.cpio")?;
    let length = fs::copy(&options.selector, &initial).map_err(|e| error(admission, e))?;
    let script = b"#!/bin/sh
set -e
/bin/mount -t devtmpfs devtmpfs /dev
/bin/mount -t btrfs -o subvol=@var /dev/vda /volume
/bin/td-util chmod 0700 /volume/home/tester /volume/home/tester/.ssh
/bin/td-util chmod 0600 /volume/home/tester/.ssh/authorized_keys
/bin/td-util chown 1000:1000 /volume/home/tester /volume/home/tester/.ssh /volume/home/tester/.ssh/authorized_keys
/bin/umount /volume
echo TD-DESKTOP-HOME-READY
/bin/reboot -f
";
    let appendix = cpio::build(&[Entry {
        name: "desktop-provision",
        mode: 0o700,
        kind: Kind::File(script),
    }])?;
    boot::append_archive(
        &initial,
        usize::try_from(length).map_err(|e| error(admission, e))?,
        &appendix,
    )
    .map_err(|e| error(admission, e))?;
    let original = std::mem::replace(&mut options.selector, initial);
    let mut guest = super::native::Desktop::spawn(
        vmm,
        options,
        0,
        deadline,
        // Filesystem info messages can split the serial success marker.
        "rdinit=/desktop-provision panic=1 quiet",
    )?;
    options.selector = original;
    guest.until(WAIT, |line| {
        Ok((line == "TD-DESKTOP-HOME-READY").then_some(()))
    })?;
    wait(
        admission,
        "offline provisioning VM shutdown",
        deadline,
        || guest.child.try_wait().map_err(|e| error(admission, e)),
    )?;
    Ok(())
}

pub(crate) fn run(
    admission: &allocation::Alloc,
    runner: &RecipeCheckRunner,
    vmm: &Path,
    installed_viewer: Option<&Path>,
) -> Result<()> {
    let (kernel, template, deployment) = boot::build_system(runner)?;
    let (mkfs, btrfs) = boot::build_btrfs_tools(runner)?;
    let compositor = binary(admission, runner, "td-compositor")?;
    let built_viewer;
    let viewer = match installed_viewer {
        Some(path) => path,
        None => {
            built_viewer = binary(admission, runner, "td-desktop")?;
            &built_viewer
        }
    };
    let host_editor = binary(admission, runner, "td-editor")?;
    let owned = boot::release_delivery::fixture_temp::TempDir::new("td-desktop-oracle")
        .map_err(|e| error(admission, e))?;
    let work = owned.path();
    fs::copy(
        child(admission, runner.repo_root(), RECORD)?,
        child(admission, work, "public-vectors")?,
    )
    .map_err(|e| error(admission, e))?;
    let keygen = child(
        admission,
        &boot::native_server::output(runner, "td-ssh")?,
        "bin/td-ssh-keygen",
    )?;
    for name in ["key", "host"] {
        boot::native_server::keypair(&keygen, &child(admission, work, name)?)?;
    }
    let identity = boot::RunVolume::generate_root_owned(PathBuf::from(
        runner.builder_command().get_program(),
    ))?;
    let selector = boot::provision_selector(&template, work, &identity)?;
    let disk = child(admission, work, "volume.btrfs")?;
    boot::create_persistent_volume_layout(
        &deployment,
        &mkfs,
        &btrfs,
        &disk,
        boot::VolumeLayout::Desktop {
            keys: work,
            admission,
        },
        false,
        &identity,
        None,
        boot::VolumePurpose::Fixture,
        None,
        None,
        None,
    )?;

    let mut options = Options {
        kernel,
        selector,
        disk,
        format: allocation::string_in(admission, "raw").map_err(no_storage)?,
        work: child(admission, work, "")?,
        timeout: Duration::from_secs(600),
        rollback: false,
        accel: "kvm",
    };
    let (peer_kernel, peer_initrd) =
        viewer_peer(admission, runner, work, &compositor, viewer, &host_editor)?;
    let deadline = Instant::now() + options.timeout;
    provision_home(admission, vmm, &mut options, deadline)?;
    let (server, client) = UnixDatagram::pair().map_err(|e| error(admission, e))?;
    let mut guest = super::native::Desktop::spawn_link(
        vmm,
        &options,
        1,
        deadline,
        "",
        Some((server, "pair-server")),
        Some(&options.disk),
    )?;
    guest.until(options.timeout, |line| {
        Ok(line.contains("console login refused").then_some(()))
    })?;
    options.kernel = peer_kernel;
    options.selector = peer_initrd;
    let mut peer = super::native::Desktop::spawn_link(
        vmm,
        &options,
        2,
        deadline,
        "rdinit=/desktop-peer-init",
        Some((client, "pair-client")),
        None,
    )?;
    let actions: &[&str] = &[
        "lock",
        "lock",
        "x",
        "lock",
        "lock",
        "lock",
        "lock",
        "attention",
        "esc",
        "lock",
        "lock",
    ];
    for &expected in actions {
        peer.until(options.timeout, |line| {
            if line.starts_with("td-desktop-peer:") {
                return Err(error(admission, line));
            }
            if line.starts_with("TD-VIEWER-FAIL") {
                return Err(error(admission, "viewer peer failed"));
            }
            match line.strip_prefix("TD-VIEWER-PHYSICAL ") {
                Some(action) if action == expected => Ok(Some(())),
                Some(action) => Err(error(
                    admission,
                    format_args!("expected physical {expected}, received {action}"),
                )),
                None => Ok(None),
            }
        })?;
        match expected {
            "lock" => lock(admission, &mut guest, work)?,
            "x" => guest.key(&["x"])?,
            "attention" => guest.key(&["ctrl", "alt", "esc"])?,
            "esc" => guest.key(&["esc"])?,
            _ => return Err(error(admission, "unknown physical action")),
        }
        peer.send("OK")?;
    }
    peer.until(options.timeout, |line| match line {
        "TD-VIEWER-PASS" => Ok(Some(())),
        message if message.starts_with("td-desktop-peer:") => Err(error(admission, message)),
        "TD-VIEWER-FAIL" => Err(error(admission, "viewer peer failed")),
        _ => Ok(None),
    })?;
    let status = wait(admission, "viewer peer shutdown", deadline, || {
        peer.child.try_wait().map_err(|e| error(admission, e))
    })?;
    if !status.success() {
        return Err(error(admission, format_args!("viewer peer exit {status}")));
    }
    guest.stop()?;
    println!("TD-REMOTE-DESKTOP-LOCKED-NAVIGATION-PASS");
    Ok(())
}

fn viewer_peer(
    admission: &allocation::Alloc,
    runner: &RecipeCheckRunner,
    work: &Path,
    compositor: &Path,
    viewer: &Path,
    editor: &Path,
) -> Result<(PathBuf, PathBuf)> {
    use td_engine::cpio::{Entry, Kind};
    let (kernel, initrd) = boot::build_kernel(runner)?;
    let load = |path: &Path| read_file(admission, path, 128 << 20);
    let libc = child(
        admission,
        &boot::native_server::output(runner, "glibc-x86-64")?,
        crate::checks::rust_toolchain::GLIBC_STAGE,
    )?;
    let ssh = child(
        admission,
        &boot::native_server::output(runner, "openssh-x86-64")?,
        "bin/ssh",
    )?;
    let viewer_bytes = load(viewer)?;
    let dynamic = td_engine::elf::interp_slot(&viewer_bytes)?.is_some();
    let viewer_entry = if dynamic {
        "run/viewer"
    } else {
        "bin/td-desktop"
    };
    let files = [
        ("bin/td-compositor", 0o755, load(compositor)?),
        (viewer_entry, 0o755, viewer_bytes),
        ("bin/td-editor", 0o755, load(editor)?),
        (
            "bin/td-desktop-peer",
            0o755,
            load(&binary(admission, runner, "td-desktop-peer")?)?,
        ),
        (
            "bin/td-netd",
            0o755,
            load(&binary(admission, runner, "td-netd")?)?,
        ),
        (
            "run/ld-linux-x86-64.so.2",
            0o755,
            load(&child(admission, &libc, "lib/ld-linux-x86-64.so.2")?)?,
        ),
        (
            "run/libc.so.6",
            0o755,
            load(&child(admission, &libc, "lib/libc.so.6")?)?,
        ),
        ("run/openssh", 0o755, load(&ssh)?),
        ("work/key", 0o600, load(&child(admission, work, "key")?)?),
        (
            "work/host.pub",
            0o644,
            load(&child(admission, work, "host.pub")?)?,
        ),
    ];
    let directories = [
        ("work", 0o700),
        ("root", 0o700),
        ("etc", 0o755),
        ("run", 0o755),
        ("sys", 0o755),
        ("proc", 0o755),
        ("tmp", 0o1777),
    ];
    let mut entries = allocation::with_capacity_in(
        admission,
        directories.len() + files.len() + 4 + if dynamic { 3 } else { 0 },
    )
    .map_err(no_storage)?;
    for (name, mode) in directories {
        allocation::push_in(
            admission,
            &mut entries,
            Entry {
                name,
                mode,
                kind: Kind::Directory,
            },
        )
        .map_err(no_storage)?;
    }
    let runtime;
    let math;
    if dynamic {
        runtime = load(&child(
            admission,
            &boot::native_server::output(runner, "gcc-runtime")?,
            "lib/libgcc_s.so.1",
        )?)?;
        math = load(&child(admission, &libc, "lib/libm.so.6")?)?;
        for (name, mode, bytes) in [
            ("run/libm.so.6", 0o644, math.as_slice()),
            ("run/libgcc_s.so.1", 0o644, runtime.as_slice()),
            ("bin/td-desktop", 0o755, &b"#!/bin/sh\nexec /run/ld-linux-x86-64.so.2 --library-path /run /run/viewer \"$@\"\n"[..]),
        ] {
            allocation::push_in(admission, &mut entries, Entry { name, mode, kind: Kind::File(bytes) }).map_err(no_storage)?;
        }
    }
    for &(name, mode, ref bytes) in &files {
        allocation::push_in(
            admission,
            &mut entries,
            Entry {
                name,
                mode,
                kind: Kind::File(bytes),
            },
        )
        .map_err(no_storage)?;
    }
    const INIT: &[u8] = br#"#!/bin/sh
set -e
export PATH=/bin HOME=/root USER=root
/bin/td-init mount -t devtmpfs dev /dev
/bin/td-init mount -t proc proc /proc
/bin/td-init mount -t sysfs sys /sys
/bin/td-netd up eth0
if /bin/td-desktop-peer </dev/ttyS0; then
  echo TD-VIEWER-PASS
else
  echo TD-VIEWER-FAIL
fi
/bin/td-init reboot -f
"#;
    for (name, mode, bytes) in [
        ("desktop-peer-init", 0o755, INIT),
        (
            "bin/ssh",
            0o755,
            &b"#!/bin/sh\nexec /run/ld-linux-x86-64.so.2 --library-path /run /run/openssh \"$@\"\n"
                [..],
        ),
        ("etc/passwd", 0o644, &b"root:x:0:0:root:/root:/bin/sh\n"[..]),
        ("etc/group", 0o644, &b"root:x:0:\n"[..]),
    ] {
        allocation::push_in(
            admission,
            &mut entries,
            Entry {
                name,
                mode,
                kind: Kind::File(bytes),
            },
        )
        .map_err(no_storage)?;
    }
    let archive = td_engine::cpio::build(&entries)?;
    let path = child(admission, work, "client.cpio")?;
    let mut base = File::open(initrd).map_err(|e| error(admission, e))?;
    let length = std::io::copy(
        &mut base,
        &mut super::create_private(&path)
            .map_err(|e| error(admission, format_args!("create {}: {e}", path.display())))?,
    )
    .map_err(|e| error(admission, e))?;
    boot::append_archive(
        &path,
        usize::try_from(length).map_err(|e| error(admission, e))?,
        &archive,
    )
    .map_err(|e| error(admission, e))?;
    Ok((kernel, path))
}

#[cfg(test)]
mod tests {
    use super::*;
    static UNLIMITED: allocation::Alloc = allocation::Alloc::UNLIMITED;

    #[test]
    fn one_allowance_covers_every_path_and_the_enrollment_record_before_staging() -> Result<()> {
        let keys = boot::release_delivery::fixture_temp::TempDir::new("desktop-oracle-keys")
            .map_err(|e| e.to_string())?;
        for (name, bytes) in [
            ("public-vectors", "record 01ff\n"),
            ("key.pub", "viewer"),
            ("host", "host"),
            ("host.pub", "public"),
        ] {
            fs::write(keys.path().join(name), bytes).map_err(|e| e.to_string())?;
        }
        let seed = || {
            boot::release_delivery::fixture_temp::TempDir::new("desktop-oracle-seed")
                .map_err(|e| e.to_string())
        };
        for attempts in 0..3 {
            let dir = seed()?;
            assert_eq!(
                allocation::with_reservation_limit(0, || stage(
                    &allocation::Alloc::new(attempts),
                    keys.path(),
                    dir.path()
                )),
                Err(String::new())
            );
            assert!(!dir.path().join("@var").exists());
        }
        for budget in [allocation::Alloc::new(3), allocation::Alloc::UNLIMITED] {
            let dir = seed()?;
            allocation::with_reservation_limit(0, || stage(&budget, keys.path(), dir.path()))?;
            let root = dir.path();
            for (path, bytes) in [
                ("@var/lib/td/login/1000", &[1, 255][..]),
                ("@var/home/tester/.ssh/authorized_keys", b"viewer"),
                ("@var/lib/td/ssh/ssh_host_ed25519_key", b"host"),
                ("@var/lib/td/ssh/ssh_host_ed25519_key.pub", b"public"),
            ] {
                assert_eq!(fs::read(root.join(path)).map_err(|e| e.to_string())?, bytes);
            }
            for (path, mode) in [
                ("@var/lib", 0o755),
                ("@var/lib/td", 0o755),
                ("@var/home", 0o755),
                ("@var/lib/td/login", 0o700),
                ("@var/lib/td/ssh", 0o700),
                ("@var/lib/td/login/1000", 0o600),
            ] {
                assert_eq!(
                    fs::metadata(root.join(path))
                        .map_err(|e| e.to_string())?
                        .permissions()
                        .mode()
                        & 0o777,
                    mode
                );
            }
            assert!(
                matches!(stage(&UNLIMITED, keys.path(), root), Err(reason) if reason.contains("create "))
            );
        }
        for (input, reason) in [
            ("nothing", "missing enrollment fixture"),
            ("record 0", "incomplete enrollment fixture"),
            ("record zz", "incomplete enrollment fixture"),
        ] {
            let dir = seed()?;
            fs::write(keys.path().join("public-vectors"), input).map_err(|e| e.to_string())?;
            assert_eq!(
                stage(&allocation::Alloc::new(3), keys.path(), dir.path()),
                Err(String::new())
            );
            assert_eq!(
                stage(&UNLIMITED, keys.path(), dir.path()),
                Err(reason.into())
            );
            assert!(!dir.path().join("@var").exists());
        }
        Ok(())
    }

    #[test]
    fn fixture_paths_and_input_bounds() -> Result<()> {
        let a = allocation::Alloc::UNLIMITED;
        for (path, name, bytes) in [
            (&b""[..], "file", &b"file"[..]),
            (b"root/", "dir", b"root/dir"),
            (b"root", "", b"root"),
            (b"\xff", "key", b"\xff/key"),
        ] {
            assert_eq!(
                child(&a, Path::new(std::ffi::OsStr::from_bytes(path)), name)?
                    .as_os_str()
                    .as_bytes(),
                bytes
            );
        }
        let dir = boot::release_delivery::fixture_temp::TempDir::new("desktop-oracle-input")
            .map_err(|e| e.to_string())?;
        let path = dir.path().join("input");
        fs::write(&path, b"").map_err(|e| e.to_string())?;
        assert!(read_file(&allocation::Alloc::new(0), &path, 0)?.is_empty());
        fs::write(&path, b"abcd").map_err(|e| e.to_string())?;
        assert_eq!(
            read_file(&a, &path, 3),
            Err("desktop oracle input exceeds bound".into())
        );
        assert_eq!(read_file(&allocation::Alloc::new(1), &path, 4)?, b"abcd");
        Ok(())
    }
}
