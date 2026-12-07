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
use td_engine::allocation::{self, Alloc};
use td_engine::cpio::{Entry, Kind};

pub(in super::super) const ENDPOINT: &str = "http://10.0.2.2:8080";
const READY: &[u8] = b"td-feed: serving /feed on http://10.0.2.2:8080/";
const STARTUP_BYTES: usize = 256 * 1024;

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

fn regular(admission: &Alloc, path: &Path) -> Result<File, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(0o400000 | 0o4000)
        .open(path)
        .map_err(|e| error(admission, "open warmed application object", e))?;
    if !file
        .metadata()
        .map_err(|e| error(admission, "stat application object", e))?
        .is_file()
    {
        return Err(error(
            admission,
            "application feed",
            "expected a regular file",
        ));
    }
    Ok(file)
}

// The configured store is the root. Every directory below it is opened
// relative to an already pinned descriptor, without following final links.
fn pinned_dir(admission: &Alloc, root: &File, relative: &Path) -> Result<File, String> {
    let mut dir = root
        .try_clone()
        .map_err(|e| error(admission, "clone feed directory", e))?;
    let mut path = [0; FD_PATH_BYTES];
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(error(admission, "feed path", "invalid directory component"));
        };
        let name = name.to_str().ok_or("invalid feed directory")?;
        dir = OpenOptions::new()
            .read(true)
            .custom_flags(0o200000 | 0o400000)
            .open(child(admission, fd_path(&dir, &mut path)?, name)?)
            .map_err(|e| error(admission, "pin feed directory", e))?;
    }
    Ok(dir)
}

fn publication_lock(admission: &Alloc, directory: &Path) -> Result<File, String> {
    let lock = regular(
        admission,
        &child(admission, directory, ".td-feed-download.lock")?,
    )?;
    lock.lock_shared()
        .map_err(|e| error(admission, "pin feed publication", e))?;
    Ok(lock)
}

fn copy(admission: &Alloc, src: &Path, dst: &Path, limit: u64) -> Result<u64, String> {
    let src = regular(admission, src)?;
    if src
        .metadata()
        .map_err(|e| error(admission, "stat feed file", e))?
        .len()
        > limit
    {
        return Err(error(
            admission,
            "feed file",
            "exceeds object or graph limit",
        ));
    }
    let mut dst =
        File::create_new(dst).map_err(|e| error(admission, "create private feed object", e))?;
    let copied = std::io::copy(&mut src.take(limit + 1), &mut dst)
        .map_err(|e| error(admission, "stage private feed object", e))?;
    if copied > limit {
        return Err(error(admission, "feed file", "grew past snapshot limit"));
    }
    Ok(copied)
}

fn directory(admission: &Alloc, path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|e| error(admission, "stage application feed directory", e))
}

fn hex_name(name: &str, length: usize) -> bool {
    name.len() == length
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn object_tree(admission: &Alloc, source: &File, dest: &Path) -> Result<u64, String> {
    use td_engine::ostree::*;
    let mut bytes = 0u64;
    let mut entries = 0usize;
    directory(admission, dest)?;
    let mut directory_path = [0; FD_PATH_BYTES];
    for dir in fs::read_dir(fd_path(source, &mut directory_path)?)
        .map_err(|e| error(admission, "open object directories", e))?
    {
        let dir = dir.map_err(|e| error(admission, "read object directory", e))?;
        if !dir
            .file_type()
            .map_err(|e| error(admission, "stat object directory", e))?
            .is_dir()
        {
            return Err(error(
                admission,
                "application feed",
                "unexpected object directory entry",
            ));
        }
        let name = dir.file_name();
        let name = name
            .to_str()
            .filter(|s| hex_name(s, 2))
            .ok_or("invalid object directory")?;
        let group = child(admission, dest, name)?;
        directory(admission, &group)?;
        let src_group = pinned_dir(admission, source, Path::new(name))?;
        let src_path = fd_path(&src_group, &mut directory_path)?;
        let _objects = publication_lock(admission, src_path)?;
        for obj in fs::read_dir(src_path).map_err(|e| error(admission, "open object group", e))? {
            let obj = obj.map_err(|e| error(admission, "read object group", e))?;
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
                    admission,
                    "application feed",
                    "unexpected entry in warmed object group",
                ));
            }
            entries += 1;
            if entries > 2 * (MAX_GRAPH_OBJECTS + 1) {
                return Err(error(admission, "application feed", "too many graph files"));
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
                admission,
                &obj.path(),
                &child(admission, &group, name)?,
                limit.min(graph_limit - bytes),
            )?;
            bytes = bytes
                .checked_add(copied)
                .ok_or("application feed size overflow")?;
        }
    }
    Ok(bytes)
}

fn disk(admission: &Alloc, mkfs: &Path, root: &Path) -> Result<PathBuf, String> {
    let store =
        File::open(super::feed_store()).map_err(|e| error(admission, "open feed store", e))?;
    let tree = child(admission, root, "feed-files")?;
    let mut bytes = 0u64;
    const HEADS: &str = "flathub/refs/heads/";
    let mut ref_storage = [0; HEADS.len() + td_engine::flathub_app::MAX_REF_BYTES];
    let mut side_storage = [0; td_engine::flathub_app::MAX_REF_BYTES + ".sha256".len()];
    for source in td_engine::flathub_app::FLATHUB_SOURCES {
        for name in [source.application, source.runtime.exact_ref] {
            let path = allocation::format_into(&mut ref_storage, format_args!("{HEADS}{name}"))
                .map_err(|_| String::new())?;
            let dest = child(admission, &tree, path)?;
            if dest.exists() {
                continue;
            }
            let dest_parent = dest.parent().ok_or("invalid feed ref")?;
            directory(admission, dest_parent)?;
            let rel = Path::new(path);
            let parent = pinned_dir(admission, &store, rel.parent().ok_or("invalid ref parent")?)?;
            let mut directory_path = [0; FD_PATH_BYTES];
            let src = fd_path(&parent, &mut directory_path)?;
            let leaf = rel
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("invalid ref leaf")?;
            let _published_ref = publication_lock(admission, src)?;
            let mut input = [0; 66];
            let mut data = regular(admission, &child(admission, src, leaf)?)?.take(66);
            let mut cursor = std::io::Cursor::new(&mut input[..]);
            let size = std::io::copy(&mut data, &mut cursor)
                .map_err(|e| error(admission, "read application ref", e))?
                as usize;
            let raw = input.get(..size).ok_or("invalid feed ref length")?;
            let id = std::str::from_utf8(raw.strip_suffix(b"\n").unwrap_or(raw))
                .map_err(|e| error(admission, "parse application ref", e))?;
            if !td_engine::flathub_app::valid_hex64(id) {
                return Err(error(admission, "application feed", "invalid commit"));
            }
            let mut object_buffer = [0; "ostree//objects".len() + 64];
            let object_dir =
                allocation::format_into(&mut object_buffer, format_args!("ostree/{id}/objects"))
                    .map_err(|_| String::new())?;
            let objects = child(admission, &tree, object_dir)?;
            if !objects.exists() {
                bytes = bytes
                    .checked_add(object_tree(
                        admission,
                        &pinned_dir(admission, &store, Path::new(object_dir))?,
                        &objects,
                    )?)
                    .ok_or("application feed size overflow")?;
            }
            let leaf_side =
                allocation::format_into(&mut side_storage, format_args!("{leaf}.sha256"))
                    .map_err(|_| String::new())?;
            copy(
                admission,
                &child(admission, src, leaf_side)?,
                &child(admission, dest_parent, leaf_side)?,
                65,
            )?;
            fs::write(dest, raw).map_err(|e| error(admission, "stage application ref", e))?;
        }
    }
    let image = child(admission, root, "feed.btrfs")?;
    File::create_new(&image).map_err(|e| error(admission, "create application feed disk", e))?;
    // Space for Btrfs metadata and the server's verified response snapshots.
    let capacity = bytes
        .checked_mul(2)
        .and_then(|n| n.checked_add(512 << 20))
        .ok_or("application feed capacity overflow")?;
    let mut size = [0; 20];
    let size = allocation::format_into(&mut size, format_args!("{capacity}"))
        .map_err(|_| String::new())?;
    let status = Command::new(mkfs)
        .arg("--rootdir")
        .arg(&tree)
        .args(["--label", "td-feed", "--byte-count", size])
        .arg(&image)
        .status()
        .map_err(|e| error(admission, "format private feed disk", e))?;
    if !status.success() {
        return Err(error(admission, "format private feed disk", status));
    }
    fs::remove_dir_all(tree).map_err(|e| error(admission, "remove staged feed contents", e))?;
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
    let mut bytes =
        allocation::filled_vec(runner.admission, STARTUP_BYTES, 0).map_err(|_| String::new())?;
    let image = disk(runner.admission, mkfs, root)?;
    let (kernel, base) = build_kernel(runner)?;
    let binary = |name| {
        runner.prepare_recipe_target(name)?;
        let built = runner.build_plan(name)?;
        fs::read(child(
            runner.admission,
            &child(
                runner.admission,
                &runner.ladder_out_from(&built, name)?,
                "bin",
            )?,
            name,
        )?)
        .map_err(|e| error(runner.admission, "read peer tool", e))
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
    let archive = fixture_archive(
        runner.admission,
        &[
            dir("etc"),
            dir("run"),
            dir("proc"),
            dir("sys"),
            dir("feed"),
            file("feed-init", INIT),
            file("bin/td-net", &net),
            file("bin/td-netd", &netd),
        ],
    )?;
    let initrd = child(runner.admission, root, "feed.cpio")?;
    let length = copy(runner.admission, &base, &initrd, 512 << 20)?;
    append_initramfs(
        runner.admission,
        &initrd,
        usize::try_from(length).map_err(|e| error(runner.admission, "peer initramfs size", e))?,
        &archive,
    )?;
    let (system, peer) =
        UnixDatagram::pair().map_err(|e| error(runner.admission, "create private feed link", e))?;
    let (mut observer, output) =
        UnixStream::pair().map_err(|e| error(runner.admission, "create feed peer console", e))?;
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
            .map_err(|e| error(runner.admission, "start native application feed", e))?,
    );
    let deadline = Instant::now() + Duration::from_secs(90);
    await_feed(runner.admission, &mut observer, &mut bytes, deadline)?;
    // Keep the peer console open and drained while it serves objects.
    let console = std::thread::Builder::new()
        .spawn(move || {
            let _ = std::io::copy(&mut observer, &mut std::io::sink());
        })
        .map_err(|e| error(runner.admission, "drain feed peer", e))?;
    Ok((
        Peer {
            guest: Some(guest),
            console: Some(console),
        },
        system,
    ))
}

fn await_feed(
    admission: &Alloc,
    observer: &mut UnixStream,
    storage: &mut [u8],
    deadline: Instant,
) -> Result<(), String> {
    let failure = |context: &str, cause: std::io::Error| {
        allocation::format_in(admission, format_args!("{context}: {cause}")).unwrap_or_default()
    };
    let mut used: usize = 0;
    while let Some(rest) = storage.get_mut(used..).filter(|rest| !rest.is_empty()) {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if left.is_zero() {
            break;
        }
        observer
            .set_read_timeout(Some(left))
            .map_err(|e| failure("set feed startup timeout", e))?;
        let count = rest.len().min(8192);
        let n = match observer.read(rest.get_mut(..count).ok_or_else(String::new)?) {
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
            Err(e) => return Err(failure("read feed boot log", e)),
        };
        if n == 0 {
            break;
        }
        let previous = used;
        used += n;
        let window = storage
            .get(previous.saturating_sub(READY.len() - 1)..used)
            .ok_or_else(String::new)?;
        if contains(window, READY) {
            observer
                .set_read_timeout(None)
                .map_err(|e| failure("clear feed startup timeout", e))?;
            return Ok(());
        }
    }
    let log = storage.get(..used).ok_or_else(String::new)?;
    let last = log.strip_suffix(b"\n").unwrap_or(log);
    let offset = last
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, b)| **b == b'\n')
        .nth(31)
        .map_or(0, |(index, _)| index + 1);
    const PREFIX: &str = "feed peer failed to start: ";
    let lines = || {
        log.get(offset..)
            .unwrap_or_default()
            .split_inclusive(|b| *b == b'\n')
            .map(|line| {
                if let Some(line) = line.strip_suffix(b"\n") {
                    line.strip_suffix(b"\r").unwrap_or(line)
                } else {
                    line
                }
            })
    };
    let bytes = lines()
        .enumerate()
        .try_fold(PREFIX.len(), |size, (i, line)| {
            let size = size.checked_add(usize::from(i > 0))?;
            line.utf8_chunks().try_fold(size, |n, chunk| {
                n.checked_add(chunk.valid().len())?
                    .checked_add(if chunk.invalid().is_empty() {
                        0
                    } else {
                        "�".len()
                    })
            })
        })
        .ok_or_else(String::new)?;
    let mut report = String::new();
    allocation::reserve_string_in(admission, &mut report, bytes).map_err(|_| String::new())?;
    let mut append =
        |s: &str| allocation::push_str_in(admission, &mut report, s).map_err(|_| String::new());
    append(PREFIX)?;
    for (index, line) in lines().enumerate() {
        if index > 0 {
            append("\n")?;
        }
        for chunk in line.utf8_chunks() {
            append(chunk.valid())?;
            if !chunk.invalid().is_empty() {
                append("�")?;
            }
        }
    }
    Err(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[allow(clippy::unwrap_used)]
    fn readiness_must_fit_entirely_in_the_callers_buffer() {
        let marker = b"td-feed: serving /feed on http://10.0.2.2:8080/";
        for extra in [0, 1] {
            let mut bytes = [0; 8192 + 1];
            let (mut reader, mut writer) = UnixStream::pair().unwrap();
            writer.write_all(&vec![0; 8192 + 1 - marker.len()]).unwrap();
            writer.write_all(marker).unwrap();
            drop(writer);
            let capacity = bytes.len() - extra;
            let end = Instant::now() + Duration::from_secs(1);
            let log = bytes.get_mut(..capacity).unwrap();
            let result = allocation::with_reservation_limit(0, || {
                await_feed(&Alloc::new(0), &mut reader, log, end)
            });
            assert_eq!(result.is_ok(), extra == 0);
            if extra == 0 {
                assert_eq!(reader.read_timeout().unwrap(), None);
            }
            if extra == 1 {
                let mut last = [0];
                reader.read_exact(&mut last).unwrap();
                assert_eq!(&last, b"/");
            }
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn startup_failure_reports_the_last_32_lossy_lines_from_the_supplied_bytes() {
        for attempts in 0..=1 {
            let (mut reader, mut writer) = UnixStream::pair().unwrap();
            writer.write_all(b"old\n").unwrap();
            for _ in 0..31 {
                writer.write_all(b"line\r\n").unwrap();
            }
            writer.write_all(b"last\xff").unwrap();
            drop(writer);
            let mut log = [0; 256];
            let end = Instant::now() + Duration::from_secs(1);
            let report = allocation::with_reservation_limit(0, || {
                await_feed(&Alloc::new(attempts), &mut reader, &mut log, end)
            })
            .unwrap_err();
            if attempts == 0 {
                assert!(report.is_empty());
            } else {
                assert_eq!(
                    report,
                    format!("feed peer failed to start: {}last�", "line\n".repeat(31))
                );
            }
        }
    }
}
