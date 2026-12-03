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

fn error(e: impl std::fmt::Display) -> String {
    allocation::format(format_args!("{e}")).unwrap_or_default()
}

fn no_storage<T>(_: T) -> String {
    String::new()
}

fn child(parent: &Path, name: &str) -> Result<PathBuf> {
    let mut bytes = allocation::copy(parent.as_os_str().as_bytes()).map_err(no_storage)?;
    if !bytes.ends_with(b"/") && !name.is_empty() {
        allocation::push(&mut bytes, b'/').map_err(no_storage)?;
    }
    allocation::extend_from_slice(&mut bytes, name.as_bytes()).map_err(no_storage)?;
    Ok(std::ffi::OsString::from_vec(bytes).into())
}

fn read_bytes(mut input: impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = input.read(&mut chunk).map_err(error)?;
        if n == 0 {
            return Ok(bytes);
        }
        if n > limit.saturating_sub(bytes.len()) {
            return Err(error("desktop oracle input exceeds bound"));
        }
        allocation::extend_from_slice(&mut bytes, chunk.get(..n).ok_or("invalid read count")?)
            .map_err(no_storage)?;
    }
}

fn text_file(path: &Path, limit: usize) -> Result<String> {
    String::from_utf8(read_bytes(File::open(path).map_err(error)?, limit)?).map_err(error)
}

pub(in super::super) fn stage(keys: &Path, seed: &Path) -> Result<()> {
    let state = child(seed, "@var/lib/td")?;
    for path in ["@var/lib", "@var/lib/td", "@var/home"] {
        let path = child(seed, path)?;
        fs::create_dir_all(&path)
            .and_then(|()| fs::set_permissions(path, Permissions::from_mode(0o755)))
            .map_err(error)?;
    }
    for name in ["login", "ssh"] {
        let dir = child(&state, name)?;
        fs::create_dir_all(&dir)
            .and_then(|()| fs::set_permissions(&dir, Permissions::from_mode(0o700)))
            .map_err(error)?;
    }
    let vectors = text_file(&child(keys, "public-vectors")?, 64 * 1024)?;
    let encoded = vectors
        .lines()
        .find_map(|l| l.strip_prefix("record "))
        .ok_or("missing enrollment fixture")?;
    let scripts = child(seed, "@var/home/tester/.ssh")?;
    fs::create_dir_all(&scripts).map_err(error)?;
    fs::copy(child(keys, "key.pub")?, child(&scripts, "authorized_keys")?).map_err(error)?;
    let mut record = super::private_file(&child(&state, "login/1000")?)?;
    for byte in encoded.as_bytes().chunks(2) {
        if byte.len() != 2 {
            return Err("incomplete enrollment fixture".into());
        }
        let b = u8::from_str_radix(std::str::from_utf8(byte).map_err(error)?, 16).map_err(error)?;
        record.write_all(&[b]).map_err(error)?;
    }
    for (name, dest) in [
        ("host", "ssh_host_ed25519_key"),
        ("host.pub", "ssh_host_ed25519_key.pub"),
    ] {
        fs::copy(child(keys, name)?, child(&child(&state, "ssh")?, dest)?).map_err(error)?;
    }
    Ok(())
}

fn wait<T>(
    what: &str,
    deadline: Instant,
    mut poll: impl FnMut() -> Result<Option<T>>,
) -> Result<T> {
    let end = deadline.min(Instant::now() + WAIT);
    loop {
        if Instant::now() >= end {
            return Err(error(format_args!("timed out waiting for {what}")));
        }
        if let Some(value) = poll()? {
            return Ok(value);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn binary(runner: &RecipeCheckRunner, name: &str) -> Result<PathBuf> {
    runner.prepare_recipe_target(name)?;
    let output = runner.build_plan(name)?;
    let bin = child(&runner.ladder_out_from(&output, name)?, "bin")?;
    child(&bin, name)
}

fn lock(guest: &mut Guest, work: &Path) -> Result<()> {
    guest
        .screen_until(
            &child(work, "physical.ppm")?,
            WAIT,
            "enrolled physical lock",
            boot::secret::desktop_locked,
        )
        .map(|_| ())
}

// mkfs maps the host seed owner to guest root. Set the primary home and
// key owners on the private fixture disk before booting the stock selector.
fn provision_home(vmm: &Path, options: &mut Options, deadline: Instant) -> Result<()> {
    use td_engine::cpio::{self, Entry, Kind};
    let initial = child(&options.work, "fixture-initramfs.cpio")?;
    let length = fs::copy(&options.selector, &initial).map_err(error)?;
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
    boot::append_initramfs(&initial, usize::try_from(length).map_err(error)?, &appendix)?;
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
    wait("offline provisioning VM shutdown", deadline, || {
        guest.child.try_wait().map_err(error)
    })?;
    Ok(())
}

pub(crate) fn run(
    runner: &RecipeCheckRunner,
    vmm: &Path,
    installed_viewer: Option<&Path>,
) -> Result<()> {
    let (kernel, template, deployment) = boot::build_system(runner)?;
    let (mkfs, btrfs) = boot::build_btrfs_tools(runner)?;
    let compositor = binary(runner, "td-compositor")?;
    let built_viewer;
    let viewer = match installed_viewer {
        Some(path) => path,
        None => {
            built_viewer = binary(runner, "td-desktop")?;
            &built_viewer
        }
    };
    let host_editor = binary(runner, "td-editor")?;
    let owned =
        boot::release_delivery::fixture_temp::TempDir::new("td-desktop-oracle").map_err(error)?;
    let work = owned.path();
    fs::copy(
        child(runner.repo_root(), RECORD)?,
        child(work, "public-vectors")?,
    )
    .map_err(error)?;
    let keygen = child(
        &boot::native_server::output(runner, "td-ssh")?,
        "bin/td-ssh-keygen",
    )?;
    for name in ["key", "host"] {
        boot::native_server::keypair(&keygen, &child(work, name)?)?;
    }
    let identity = boot::RunVolume::generate_root_owned(PathBuf::from(
        runner.builder_command().get_program(),
    ))?;
    let selector = boot::provision_selector(&template, work, &identity)?;
    let disk = child(work, "volume.btrfs")?;
    boot::create_persistent_volume_layout(
        &deployment,
        &mkfs,
        &btrfs,
        &disk,
        boot::VolumeLayout::Desktop(child(work, "")?),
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
        format: allocation::string("raw").map_err(no_storage)?,
        work: child(work, "")?,
        timeout: Duration::from_secs(600),
        rollback: false,
        accel: "kvm",
    };
    let (peer_kernel, peer_initrd) = viewer_peer(runner, work, &compositor, viewer, &host_editor)?;
    let deadline = Instant::now() + options.timeout;
    provision_home(vmm, &mut options, deadline)?;
    let (server, client) = UnixDatagram::pair().map_err(error)?;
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
                return Err(error(line));
            }
            if line.starts_with("TD-VIEWER-FAIL") {
                return Err(error("viewer peer failed"));
            }
            match line.strip_prefix("TD-VIEWER-PHYSICAL ") {
                Some(action) if action == expected => Ok(Some(())),
                Some(action) => Err(error(format_args!(
                    "expected physical {expected}, received {action}"
                ))),
                None => Ok(None),
            }
        })?;
        match expected {
            "lock" => lock(&mut guest, work)?,
            "x" => guest.key(&["x"])?,
            "attention" => guest.key(&["ctrl", "alt", "esc"])?,
            "esc" => guest.key(&["esc"])?,
            _ => return Err(error("unknown physical action")),
        }
        peer.send("OK")?;
    }
    peer.until(options.timeout, |line| match line {
        "TD-VIEWER-PASS" => Ok(Some(())),
        message if message.starts_with("td-desktop-peer:") => Err(error(message)),
        "TD-VIEWER-FAIL" => Err(error("viewer peer failed")),
        _ => Ok(None),
    })?;
    let status = wait("viewer peer shutdown", deadline, || {
        peer.child.try_wait().map_err(error)
    })?;
    if !status.success() {
        return Err(error(format_args!("viewer peer exit {status}")));
    }
    guest.stop()?;
    println!("TD-REMOTE-DESKTOP-LOCKED-NAVIGATION-PASS");
    Ok(())
}

fn viewer_peer(
    runner: &RecipeCheckRunner,
    work: &Path,
    compositor: &Path,
    viewer: &Path,
    editor: &Path,
) -> Result<(PathBuf, PathBuf)> {
    use td_engine::cpio::{Entry, Kind};
    let (kernel, initrd) = boot::build_kernel(runner)?;
    let load = |path: &Path| read_bytes(File::open(path).map_err(error)?, 128 << 20);
    let libc = child(
        &boot::native_server::output(runner, "glibc-x86-64")?,
        crate::checks::rust_toolchain::GLIBC_STAGE,
    )?;
    let ssh = child(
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
            load(&binary(runner, "td-desktop-peer")?)?,
        ),
        ("bin/td-netd", 0o755, load(&binary(runner, "td-netd")?)?),
        (
            "run/ld-linux-x86-64.so.2",
            0o755,
            load(&child(&libc, "lib/ld-linux-x86-64.so.2")?)?,
        ),
        (
            "run/libc.so.6",
            0o755,
            load(&child(&libc, "lib/libc.so.6")?)?,
        ),
        ("run/openssh", 0o755, load(&ssh)?),
        ("work/key", 0o600, load(&child(work, "key")?)?),
        ("work/host.pub", 0o644, load(&child(work, "host.pub")?)?),
    ];
    let mut entries = Vec::new();
    for (name, mode) in [
        ("work", 0o700),
        ("root", 0o700),
        ("etc", 0o755),
        ("run", 0o755),
        ("sys", 0o755),
        ("proc", 0o755),
        ("tmp", 0o1777),
    ] {
        allocation::push(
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
            &boot::native_server::output(runner, "gcc-runtime")?,
            "lib/libgcc_s.so.1",
        )?)?;
        math = load(&child(&libc, "lib/libm.so.6")?)?;
        for (name, mode, bytes) in [
            ("run/libm.so.6", 0o644, math.as_slice()),
            ("run/libgcc_s.so.1", 0o644, runtime.as_slice()),
            ("bin/td-desktop", 0o755, &b"#!/bin/sh\nexec /run/ld-linux-x86-64.so.2 --library-path /run /run/viewer \"$@\"\n"[..]),
        ] {
            allocation::push(&mut entries, Entry { name, mode, kind: Kind::File(bytes) }).map_err(no_storage)?;
        }
    }
    for &(name, mode, ref bytes) in &files {
        allocation::push(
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
        allocation::push(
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
    let path = child(work, "client.cpio")?;
    let mut base = File::open(initrd).map_err(error)?;
    let length = std::io::copy(&mut base, &mut super::private_file(&path)?).map_err(error)?;
    boot::append_initramfs(&path, usize::try_from(length).map_err(error)?, &archive)?;
    Ok((kernel, path))
}
