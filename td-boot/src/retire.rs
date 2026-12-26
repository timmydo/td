//! Removes the deployments no boot can choose and nothing runs from
//! (td-install/DESIGN.md "Retiring old deployments").
use super::*;

/// Where the kernel names the file under each loop device.
const LOOP_BACKING: &str = "loop/backing_file";
/// sysfs shows at most a page.
const MAX_BACKING: u64 = 4096;
const MAX_BLOCK_NODES: usize = 4096;
/// What a published deployment holds, and nothing else: the payloads, then
/// the manifest that identifies them.
const CONTENTS: &[&str] = &[
    "bzImage",
    "initramfs.cpio",
    "root.erofs",
    protocol::MANIFEST_NAME,
];

/// Beside them in a deployment published while td signed them.
const LEGACY_SIGNATURE: &str = "manifest.sig";

/// The deployment this system booted, from its kernel command line, and
/// every one a loop device is on.
pub(super) fn in_use() -> io::Result<Vec<String>> {
    let cmdline = read_bounded_real_file(
        Path::new("/proc/cmdline"),
        "kernel command line",
        MAX_CMDLINE_BYTES as u64,
    )?;
    let mut ids = vec![running(&cmdline)?];
    looped(Path::new("/sys/block"), &mut ids)?;
    Ok(ids)
}

fn running(cmdline: &[u8]) -> io::Result<String> {
    let mut found = None;
    for word in cmdline.split(u8::is_ascii_whitespace) {
        if let Some(id) = word.strip_prefix(b"td.deployment=") {
            if found.replace(id).is_some() {
                return Err(invalid("duplicate td.deployment handoff"));
            }
        }
    }
    let id = found.ok_or_else(|| invalid("missing td.deployment handoff"))?;
    if !valid_digest(id) {
        return Err(invalid("invalid td.deployment handoff"));
    }
    String::from_utf8(id.to_vec()).map_err(|_| invalid("non-ASCII td.deployment handoff"))
}

/// Adds each deployment a loop device's file lies in. The kernel gives the
/// path from whatever mount it was opened through, so only its last three
/// names say anything: `deployments/ID/PAYLOAD`.
fn looped(sys_block: &Path, ids: &mut Vec<String>) -> io::Result<()> {
    for (index, entry) in fs::read_dir(sys_block)?.enumerate() {
        if index >= MAX_BLOCK_NODES {
            return Err(invalid("too many block devices to tell which are in use"));
        }
        let entry = entry?;
        if !entry.file_name().as_bytes().starts_with(b"loop") {
            continue;
        }
        let path = entry.path().join(LOOP_BACKING);
        let file = match File::open(&path) {
            Ok(file) => file,
            // No file is under this one.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mut backing = Vec::new();
        io::Read::read_to_end(
            &mut io::Read::take(file, MAX_BACKING.saturating_add(1)),
            &mut backing,
        )?;
        if backing.len() as u64 > MAX_BACKING {
            return Err(invalid(format!("oversized {}", path.display())));
        }
        let mut names = backing.rsplit(|byte| *byte == b'/').skip(1);
        if let (Some(id), Some(b"deployments")) = (names.next(), names.next()) {
            if valid_digest(id) {
                ids.push(String::from_utf8_lossy(id).into_owned());
            }
        }
    }
    Ok(())
}

/// Removes every deployment but those `current` and `previous` name, the
/// ones `in_use` and the one being `installed`, reporting each on `out`.
/// The caller holds the volume's transaction locks. Never fails: what is
/// left is reported, and the next installation looks again.
pub(super) fn retire(
    root: &Path,
    installed: &str,
    in_use: &dyn Fn() -> io::Result<Vec<String>>,
    out: &mut dyn Write,
) {
    if let Err(error) = retire_with(root, installed, in_use, out, &mut || Ok(())) {
        let _ = diagnostic(
            out,
            format_args!("td-boot: old deployments left in place: {error}"),
        );
    }
}

/// `before` runs ahead of each change, which its error prevents: one that
/// fails from some change on is a power cut there.
pub(super) fn retire_with(
    root: &Path,
    installed: &str,
    in_use: &dyn Fn() -> io::Result<Vec<String>>,
    out: &mut dyn Write,
    before: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<()> {
    // Everything to keep is known before anything goes.
    let mut keep = in_use()?;
    keep.push(read_selector(root, "current")?);
    keep.push(read_selector(root, "previous")?);
    keep.push(installed.to_owned());
    let attempts = attempts_directory(root, false)?;
    let deployments = root.join(protocol::DEPLOYMENTS_DIR);
    require_real_directory(&deployments, "deployments directory")?;
    let volume = fs::symlink_metadata(&deployments)?.dev();
    let mut old = Vec::new();
    for entry in fs::read_dir(&deployments)? {
        let name = entry?.file_name();
        if let Some(id) = name.to_str().filter(|name| valid_digest(name.as_bytes())) {
            if !keep.iter().any(|kept| kept == id) {
                old.push(id.to_owned());
            }
        }
    }
    for id in old {
        let bytes = match identify(root, &deployments, &id, volume) {
            Ok(bytes) => bytes,
            Err(error) => {
                let _ = diagnostic(
                    out,
                    format_args!("td-boot: left {id} in place, not a deployment td wrote: {error}"),
                );
                continue;
            }
        };
        // One that will not go keeps none of the others.
        let _ = match remove(&deployments, attempts.as_deref(), &id, before) {
            Ok(()) => diagnostic(
                out,
                format_args!(
                    "td-boot: removed old deployment {id} ({} MiB)",
                    bytes.div_ceil(1024 * 1024)
                ),
            ),
            Err(error) => diagnostic(
                out,
                format_args!("td-boot: old deployment {id} not removed: {error}"),
            ),
        };
    }
    sync_directory(&deployments)
}

fn remove(
    deployments: &Path,
    attempts: Option<&Path>,
    id: &str,
    before: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<()> {
    // Its attempt count first, so none outlives its deployment.
    if let Some(attempts) = attempts {
        before()?;
        match fs::remove_file(attempts.join(id)) {
            Ok(()) => sync_directory(attempts)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    before()?;
    // From here its name is one the next installation reclaims, and
    // an installation of the same deployment publishes it anew.
    let leftover = unused_install_name(deployments, id)?;
    fs::rename(deployments.join(id), &leftover)?;
    sync_directory(deployments)?;
    for name in CONTENTS.iter().chain([&LEGACY_SIGNATURE]) {
        before()?;
        match fs::remove_file(leftover.join(name)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    before()?;
    fs::remove_dir(&leftover)
}

/// The size of the deployment `id`, once its directory is shown to be one
/// td published: on this volume, root's, holding exactly the four files of
/// a deployment and the manifest whose hash is its name.
fn identify(root: &Path, deployments: &Path, id: &str, volume: u64) -> io::Result<u64> {
    let directory = deployments.join(id);
    let metadata = fs::symlink_metadata(&directory)?;
    if !metadata.file_type().is_dir() || !root_owned(&metadata) || metadata.dev() != volume {
        return Err(invalid("not root's directory on this volume"));
    }
    manifest_bytes(root, id)?;
    let mut bytes = 0u64;
    let mut files = 0usize;
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        let name = entry.file_name();
        let payload = CONTENTS.iter().any(|known| name == *known);
        if !metadata.file_type().is_file() || !(payload || name == LEGACY_SIGNATURE) {
            return Err(invalid(format!("it holds {}", entry.path().display())));
        }
        files = files.saturating_add(usize::from(payload));
        bytes = bytes.saturating_add(metadata.len());
    }
    if files != CONTENTS.len() {
        return Err(invalid("a payload is missing"));
    }
    Ok(bytes)
}

/// A free name in the installer's own namespace, which
/// `reap_install_temporaries` clears. A directory is not made for it: a
/// full disk may refuse one.
fn unused_install_name(deployments: &Path, id: &str) -> io::Result<PathBuf> {
    for attempt in 0..1024u32 {
        let path = deployments.join(format!(".install-{id}-{}-{attempt}", std::process::id()));
        match fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(path),
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("no free name to retire deployment {id} under"),
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_running_deployment_is_the_one_exact_handoff() {
        let id = "a".repeat(64);
        let line = format!("console=ttyS0 td.deployment={id} panic=-1\n");
        assert_eq!(running(line.as_bytes()).unwrap(), id);
        for bad in [
            "panic=-1\n".to_owned(),
            "td.deployment=short\n".to_owned(),
            format!("td.deployment={id} td.deployment={id}\n"),
        ] {
            assert!(running(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_loop_device_keeps_the_deployment_under_it() {
        let block = test_temp::TempDir::new("td-boot-loops").unwrap();
        let (used, deleted) = ("a".repeat(64), "b".repeat(64));
        for (name, backing) in [
            (
                "loop0",
                format!("/run/td-volume/td/deployments/{used}/root.erofs\n"),
            ),
            (
                "loop1",
                format!("/td/deployments/{deleted}/root.erofs (deleted)\n"),
            ),
            ("loop2", "/var/home/person/disk.img\n".into()),
            (
                "sda",
                format!("/td/deployments/{}/root.erofs\n", "c".repeat(64)),
            ),
        ] {
            let directory = block.path().join(name).join("loop");
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("backing_file"), backing).unwrap();
        }
        fs::create_dir(block.path().join("loop3")).unwrap();
        let mut ids = Vec::new();
        looped(block.path(), &mut ids).unwrap();
        ids.sort();
        assert_eq!(ids, [used, deleted]);

        // One that cannot be read leaves what is in use unknown.
        fs::create_dir_all(block.path().join("loop4/loop/backing_file")).unwrap();
        assert!(looped(block.path(), &mut Vec::new()).is_err());
        assert!(looped(&block.path().join("absent"), &mut Vec::new()).is_err());
    }
}
