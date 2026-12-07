//! Serve the warmed, signed application refs on a private guest-to-guest link.
use super::super::{
    build_kernel,
    native_console::{error, fd_path, FD_PATH_BYTES},
    native_server::{child, Guest},
    *,
};
use std::os::{
    fd::OwnedFd,
    unix::net::{UnixDatagram, UnixStream},
};
use td_engine::cpio::{Entry, Kind};

pub(in super::super) const ENDPOINT: &str = "http://10.0.2.2:8080";

const INIT: &[u8] = br#"#!/bin/sh
set -e
export PATH=/bin
/bin/td-init mount -t devtmpfs dev /dev
/bin/td-init mount -t proc proc /proc
/bin/td-init mount -t sysfs sys /sys
/bin/td-netd up eth0
/bin/td-init mount -t btrfs /dev/vda /feed
exec /bin/td-net feed serve /feed 10.0.2.2:8080
"#;

fn regular(path: &Path) -> Result<File, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(0o400000 | 0o4000)
        .open(path)
        .map_err(|e| error("open warmed application object", e))?;
    if !file
        .metadata()
        .map_err(|e| error("stat application object", e))?
        .is_file()
    {
        return Err(error("application feed", "expected a regular file"));
    }
    Ok(file)
}

// The configured store is the root. Every directory below it is opened
// relative to an already pinned descriptor, without following final links.
fn pinned_dir(root: &File, relative: &Path) -> Result<File, String> {
    let mut dir = root
        .try_clone()
        .map_err(|e| error("clone feed directory", e))?;
    let mut path = [0; FD_PATH_BYTES];
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(error("feed path", "invalid directory component"));
        };
        let name = name.to_str().ok_or("invalid feed directory")?;
        dir = OpenOptions::new()
            .read(true)
            .custom_flags(0o200000 | 0o400000)
            .open(child(fd_path(&dir, &mut path)?, name)?)
            .map_err(|e| error("pin feed directory", e))?;
    }
    Ok(dir)
}

fn publication_lock(directory: &Path) -> Result<File, String> {
    let lock = regular(&child(directory, ".td-feed-download.lock")?)?;
    lock.lock_shared()
        .map_err(|e| error("pin feed publication", e))?;
    Ok(lock)
}

fn copy(src: &Path, dst: &Path, limit: u64) -> Result<u64, String> {
    let src = regular(src)?;
    if src
        .metadata()
        .map_err(|e| error("stat feed file", e))?
        .len()
        > limit
    {
        return Err(error("feed file", "exceeds object or graph limit"));
    }
    let mut dst = File::create_new(dst).map_err(|e| error("create private feed object", e))?;
    let copied = std::io::copy(&mut src.take(limit + 1), &mut dst)
        .map_err(|e| error("stage private feed object", e))?;
    if copied > limit {
        return Err(error("feed file", "grew past snapshot limit"));
    }
    Ok(copied)
}

fn directory(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|e| error("stage application feed directory", e))
}

fn hex_name(name: &str, length: usize) -> bool {
    name.len() == length
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn object_tree(source: &File, dest: &Path) -> Result<u64, String> {
    use td_engine::ostree::*;
    let mut bytes = 0u64;
    let mut entries = 0usize;
    directory(dest)?;
    let mut directory_path = [0; FD_PATH_BYTES];
    for dir in fs::read_dir(fd_path(source, &mut directory_path)?)
        .map_err(|e| error("open object directories", e))?
    {
        let dir = dir.map_err(|e| error("read object directory", e))?;
        if !dir
            .file_type()
            .map_err(|e| error("stat object directory", e))?
            .is_dir()
        {
            return Err(error(
                "application feed",
                "unexpected object directory entry",
            ));
        }
        let name = dir.file_name();
        let name = name
            .to_str()
            .filter(|s| hex_name(s, 2))
            .ok_or("invalid object directory")?;
        let group = child(dest, name)?;
        directory(&group)?;
        let src_group = pinned_dir(source, Path::new(name))?;
        let src_path = fd_path(&src_group, &mut directory_path)?;
        let _objects = publication_lock(src_path)?;
        for obj in fs::read_dir(src_path).map_err(|e| error("open object group", e))? {
            let obj = obj.map_err(|e| error("read object group", e))?;
            let name = obj.file_name();
            // td-feed takes private snapshots beside the objects it serves.
            if name.as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let name = name.to_str().ok_or("invalid object name")?;
            let (hash, kind) = name
                .strip_suffix(".sha256")
                .unwrap_or(name)
                .split_once('.')
                .ok_or("invalid warmed object name")?;
            if !hex_name(hash, 62)
                || (kind != "commitmeta" && td_engine::ostree::ObjectKind::parse(kind).is_err())
            {
                return Err(error(
                    "application feed",
                    "unexpected entry in warmed object group",
                ));
            }
            entries += 1;
            if entries > 2 * (MAX_GRAPH_OBJECTS + 1) {
                return Err(error("application feed", "too many graph files"));
            }
            let limit = if name.ends_with(".sha256") {
                65
            } else if kind == "commitmeta" {
                MAX_COMMITMETA_BYTES as u64
            } else {
                ObjectKind::parse(kind)?.max_transfer()?
            };
            let graph_limit = MAX_GRAPH_TRANSFER_BYTES
                + 65 * (MAX_GRAPH_OBJECTS as u64 + 1)
                + MAX_COMMITMETA_BYTES as u64;
            let copied = copy(
                &obj.path(),
                &child(&group, name)?,
                limit.min(graph_limit - bytes),
            )?;
            bytes = bytes
                .checked_add(copied)
                .ok_or("application feed size overflow")?;
        }
    }
    Ok(bytes)
}

fn disk(mkfs: &Path, root: &Path) -> Result<PathBuf, String> {
    let store = File::open(super::feed_store()).map_err(|e| error("open feed store", e))?;
    let tree = child(root, "feed-files")?;
    let mut bytes = 0u64;
    for source in td_engine::flathub_app::FLATHUB_SOURCES {
        for name in [source.application, source.runtime.exact_ref] {
            let path = td_engine::allocation::format(format_args!("flathub/refs/heads/{name}"))
                .map_err(|_| String::new())?;
            let dest = child(&tree, &path)?;
            if dest.exists() {
                continue;
            }
            directory(dest.parent().ok_or("invalid feed ref")?)?;
            let rel = Path::new(&path);
            let parent = pinned_dir(&store, rel.parent().ok_or("invalid ref parent")?)?;
            let mut directory_path = [0; FD_PATH_BYTES];
            let src = fd_path(&parent, &mut directory_path)?;
            let leaf = rel
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("invalid ref leaf")?;
            let _published_ref = publication_lock(src)?;
            let mut input = [0; 66];
            let mut data = regular(&child(src, leaf)?)?.take(66);
            let mut cursor = std::io::Cursor::new(&mut input[..]);
            let size = std::io::copy(&mut data, &mut cursor)
                .map_err(|e| error("read application ref", e))? as usize;
            let raw = input.get(..size).ok_or("invalid feed ref length")?;
            let id = std::str::from_utf8(raw.strip_suffix(b"\n").unwrap_or(raw))
                .map_err(|e| error("parse application ref", e))?;
            if !td_engine::flathub_app::valid_hex64(id) {
                return Err(error("application feed", "invalid commit"));
            }
            let mut object_buffer = [0; "ostree//objects".len() + 64];
            let object_dir = td_engine::allocation::format_into(
                &mut object_buffer,
                format_args!("ostree/{id}/objects"),
            )
            .map_err(|_| String::new())?;
            let objects = child(&tree, object_dir)?;
            if !objects.exists() {
                bytes = bytes
                    .checked_add(object_tree(
                        &pinned_dir(&store, Path::new(object_dir))?,
                        &objects,
                    )?)
                    .ok_or("application feed size overflow")?;
            }
            let side = td_engine::allocation::format(format_args!("{path}.sha256"))
                .map_err(|_| String::new())?;
            let leaf_side = Path::new(&side)
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("invalid ref digest")?;
            copy(&child(src, leaf_side)?, &child(&tree, &side)?, 65)?;
            fs::write(dest, raw).map_err(|e| error("stage application ref", e))?;
        }
    }
    let image = child(root, "feed.btrfs")?;
    File::create_new(&image).map_err(|e| error("create application feed disk", e))?;
    // Space for Btrfs metadata and the server's verified response snapshots.
    let capacity = bytes
        .checked_mul(2)
        .and_then(|n| n.checked_add(512 << 20))
        .ok_or("application feed capacity overflow")?;
    let mut size = [0; 20];
    let size = td_engine::allocation::format_into(&mut size, format_args!("{capacity}"))
        .map_err(|_| String::new())?;
    let status = Command::new(mkfs)
        .arg("--rootdir")
        .arg(&tree)
        .args(["--label", "td-feed", "--byte-count", size])
        .arg(&image)
        .status()
        .map_err(|e| error("format private feed disk", e))?;
    if !status.success() {
        return Err(error("format private feed disk", status));
    }
    fs::remove_dir_all(tree).map_err(|e| error("remove staged feed contents", e))?;
    Ok(image)
}

// Reap the VM before joining the reader so its last console writer is closed.
pub(in super::super) struct Peer {
    guest: Option<Guest>,
    console: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Peer {
    fn drop(&mut self) {
        drop(self.guest.take());
        if let Some(console) = self.console.take() {
            let _ = std::thread::JoinHandle::join(console);
        }
    }
}

pub(in super::super) fn start(
    runner: &RecipeCheckRunner,
    vmm: &Path,
    mkfs: &Path,
    root: &Path,
) -> Result<(Peer, UnixDatagram), String> {
    let image = disk(mkfs, root)?;
    let (kernel, base) = build_kernel(runner)?;
    let binary = |name| {
        runner.prepare_recipe_target(name)?;
        let built = runner.build_plan(name)?;
        fs::read(child(
            &child(&runner.ladder_out_from(&built, name)?, "bin")?,
            name,
        )?)
        .map_err(|e| error("read peer tool", e))
    };
    let net = binary("td-net")?;
    let netd = binary("td-netd")?;
    let file = |name, contents| Entry {
        name,
        mode: 0o755,
        kind: Kind::File(contents),
    };
    let dir = |name| Entry {
        name,
        mode: 0o755,
        kind: Kind::Directory,
    };
    let archive = td_engine::cpio::build(&[
        dir("etc"),
        dir("run"),
        dir("proc"),
        dir("sys"),
        dir("feed"),
        file("feed-init", INIT),
        file("bin/td-net", &net),
        file("bin/td-netd", &netd),
    ])?;
    let initrd = child(root, "feed.cpio")?;
    let length = copy(&base, &initrd, 512 << 20)?;
    append_initramfs(
        &initrd,
        usize::try_from(length).map_err(|e| error("peer initramfs size", e))?,
        &archive,
    )?;
    let (system, peer) = UnixDatagram::pair().map_err(|e| error("create private feed link", e))?;
    let (mut observer, output) =
        UnixStream::pair().map_err(|e| error("create feed peer console", e))?;
    let guest = Guest(
        Command::new(vmm)
            .arg(kernel)
            .arg(initrd)
            .arg("console=ttyS0 rdinit=/feed-init panic=-1")
            .args(["--memory-mib", "512", "--net", "feed-server", "--disk-rw"])
            .arg(image)
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .stdout(Stdio::from(OwnedFd::from(output)))
            .spawn()
            .map_err(|e| error("start native application feed", e))?,
    );
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut log = Vec::new();
    while log.len() < 256 * 1024 {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if left.is_zero() {
            break;
        }
        observer
            .set_read_timeout(Some(left))
            .map_err(|e| error("set feed startup timeout", e))?;
        let mut buf = [0; 4096];
        let n = match observer.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break
            }
            Err(e) => return Err(error("read feed boot log", e)),
        };
        if n == 0 {
            break;
        }
        td_engine::allocation::extend_from_slice(
            &mut log,
            buf.get(..n).ok_or("invalid peer read")?,
        )
        .map_err(|_| String::new())?;
        if contains(&log, b"td-feed: serving /feed on http://10.0.2.2:8080/") {
            observer
                .set_read_timeout(None)
                .map_err(|e| error("clear feed startup timeout", e))?;
            // Keep the peer console open and drained while it serves objects.
            let console = std::thread::Builder::new()
                .spawn(move || {
                    let _ = std::io::copy(&mut observer, &mut std::io::sink());
                })
                .map_err(|e| error("drain feed peer", e))?;
            return Ok((
                Peer {
                    guest: Some(guest),
                    console: Some(console),
                },
                system,
            ));
        }
    }
    Err(error(
        "feed peer failed to start",
        tail(&String::from_utf8_lossy(&log), 32),
    ))
}
