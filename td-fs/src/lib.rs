//! td's shared file helpers, std-only, one file per helper.
//!
//! A crate cargo builds depends on td-fs by path and calls these through
//! the crate. Direct builds link the publication helper or device decoder
//! alone as an rlib when needed.
//! Other direct builds mount only the files they need by path. The
//! device decoder is mounted in td-authd, td-boot, td-compositor,
//! td-dmabuf-probe, td-fido, td-install, td-jail and td-luks.
//! td-boot and td-install also use `real_file.rs`. td-net includes
//! `real_file.rs` and `replace.rs`, td-update and td-vm-guest
//! include `private_dir.rs` alone, and td-authd includes `held_lock.rs`
//! (and `temp_dir.rs` for its tests). The recipe library includes
//! `real_file.rs`. The evaluator's host harnesses include `sparse.rs`
//! for disk copies and `temp_dir.rs` for disposable fixtures.

#![deny(unsafe_code)]

mod publication;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use publication::{has_attributes, publish_unnamed, rename_entry, space, touch_path, Space};
pub use publication::{replace, replace_with};
#[cfg(target_os = "linux")]
pub use publication::{replace_cache, replace_stream, replace_stream_strict, SyncTimes};

mod bounded;
mod device;
mod held_lock;
mod on_path;
mod private_dir;
mod private_socket;
mod real_file;
pub mod sparse;
mod unix_connect;

pub use bounded::read_bounded;
pub use device::device_numbers;
pub use held_lock::HeldLock;
pub use on_path::{executable_in, executable_on_path};
pub use private_dir::{check_private_dir, private_dir};
pub use private_socket::{
    check_private_socket, check_private_socket_parent, check_server_ancestors, check_server_socket,
    SocketPath,
};
pub use real_file::{open_real_file, read_bounded_real_file};
pub use unix_connect::{connect_until as unix_connect_until, ConnectGroup as UnixConnectGroup};
pub use unix_connect::{
    MAX_CONNECTORS as UNIX_CONNECTORS, STACK_BYTES as UNIX_CONNECT_STACK_BYTES,
};

mod temp_dir;
pub use temp_dir::{remove as remove_owned_tree, TempDir};

#[test]
fn device_fields_are_disjoint() {
    assert_eq!(device_numbers(0x103), (1, 3));
    assert_eq!(device_numbers(1 << 20), (0, 256));
    assert_eq!(device_numbers(1 << 44), (4096, 0));
    assert_eq!(device_numbers(u64::MAX), (0xffff_ffff, 0xffff_ffff));
}

#[cfg(test)]
mod sparse_tests {
    use super::*;
    use std::{
        fs::{self, File},
        io,
        time::Instant,
    };

    #[test]
    fn holes_survive_short_reads_and_an_interruption() -> io::Result<()> {
        let dir = TempDir::new("td-sparse")?;
        let path = dir.join("image");
        let out = File::options().append(true).create_new(true).open(&path)?;
        let data = b"\0\0a\0\0\0b\0\0";
        let input = data.as_slice();
        struct Interrupted<T>(T, bool);
        impl<T: io::Read> io::Read for Interrupted<T> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if std::mem::take(&mut self.1) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                self.0
                    .read(buf.get_mut(..2).ok_or(io::ErrorKind::InvalidInput)?)
            }
        }
        assert_eq!(
            sparse::copy(Interrupted(input, true), &out, &mut [0; 8], None)?,
            data.len() as u64
        );
        assert_eq!(fs::read(&path)?, data);
        Ok(())
    }

    #[test]
    fn empty_and_all_zero_streams_need_no_data_blocks() -> io::Result<()> {
        use std::{io::Read, os::unix::fs::MetadataExt};
        let dir = TempDir::new("td-sparse-empty")?;
        for length in [0, (2 << 20) + 3] {
            let file = File::create_new(dir.join(length.to_string()))?;
            let count = sparse::copy(io::repeat(0).take(length), &file, &mut [0; 8192], None)?;
            file.sync_all()?;
            let info = file.metadata()?;
            assert_eq!((count, info.len()), (length, length));
            assert!(info.blocks() * 512 < 128 * 1024);
        }
        Ok(())
    }

    #[test]
    fn invalid_or_expired_copies_preserve_the_destination() -> io::Result<()> {
        let dir = TempDir::new("td-sparse-invalid")?;
        let path = dir.join("image");
        let out = File::create_new(&path)?;
        let input = b"new".as_slice();
        assert_eq!(
            sparse::copy(input, &out, &mut [], None)
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::InvalidInput)
        );
        assert_eq!(
            sparse::copy(input, &out, &mut [0; 8], Some(Instant::now()))
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::TimedOut)
        );
        assert_eq!(out.metadata()?.len(), 0);
        fs::write(&path, b"retained")?;
        assert!(sparse::copy(input, &out, &mut [0; 8], None).is_err());
        assert_eq!(fs::read(&path)?, b"retained");
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod write_tests {
    use super::*;
    use std::io;

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn unnamed_publication_only_admits_a_literal_name_and_an_unlinked_regular_file() {
        use std::fs::File;
        let dir = TempDir::new("unnamed-file").unwrap();
        let parent = File::open(dir.path()).unwrap();
        let path = dir.join("source");
        let source = File::create(&path).unwrap();
        let invalid = |name: &str| {
            assert_eq!(
                publish_unnamed(&source, &parent, name.as_ref())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        };
        invalid("copy");
        std::fs::remove_file(&path).unwrap();
        for name in ["", ".", "..", "a/b", "a\\b\0", &"q".repeat(256)] {
            invalid(name);
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_partial_stream_write_cannot_replace_a_complete_file() {
        use std::io::Write;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = TempDir::new("replace-short").unwrap();
        let path = dir.join("output");
        std::fs::write(&path, b"previous").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let old = std::fs::metadata(&path).unwrap();
        let result = replace_stream(
            &std::fs::File::open(dir.path()).unwrap(),
            path.file_name().unwrap(),
            0o600,
            |stage| {
                stage.write_all(b"partial")?;
                Err(io::Error::from_raw_os_error(28))
            },
            |stage, dest| std::fs::rename(stage, dest),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::StorageFull);
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!(
            (after.ino(), after.mode(), after.nlink()),
            (old.ino(), old.mode(), old.nlink())
        );
        assert_eq!(std::fs::read(path).unwrap(), b"previous");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_moved_directory_owns_the_failed_stream_and_its_cleanup() {
        use std::io::Write;
        let dir = TempDir::new("archive-dir-move").unwrap();
        let old = dir.join("old");
        let moved = dir.join("moved");
        std::fs::create_dir(&old).unwrap();
        let directory = std::fs::File::open(&old).unwrap();
        let result = replace_stream(
            &directory,
            "archive".as_ref(),
            0o600,
            |stage| {
                stage.write_all(b"partial")?;
                std::fs::rename(&old, &moved)?;
                std::fs::create_dir(&old)?;
                Err(io::ErrorKind::StorageFull.into())
            },
            |src, dst| std::fs::rename(src, dst),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::StorageFull);
        assert_eq!(std::fs::read_dir(old).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(moved).unwrap().count(), 0);
    }

    #[test]
    fn file_and_directory_sync_fail_on_opposite_sides_of_publication() {
        use std::io::Write;
        let dir = TempDir::new("archive-sync").unwrap();
        let path = dir.join("archive");
        for fail_directory in [false, true] {
            std::fs::write(&path, b"old").unwrap();
            let error = crate::publication::staging::stream_with_sync(
                &std::fs::File::open(dir.path()).unwrap(),
                &path,
                0o600,
                |file| file.write_all(b"new"),
                |stage| std::fs::rename(stage, &path),
                |file, _| {
                    if file.metadata()?.is_dir() == fail_directory {
                        Err(io::ErrorKind::StorageFull.into())
                    } else {
                        file.sync_all()
                    }
                },
            )
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::StorageFull);
            assert_eq!(error.to_string().contains("published"), fail_directory);
            assert_eq!(
                std::fs::read(&path).unwrap(),
                if fail_directory { b"new" } else { b"old" }
            );
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn disposable_cache_replaces_one_private_inode_under_the_pinned_directory() {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("replace-cache").unwrap();
        let slot = dir.join("slot");
        let moved = dir.join("moved");
        std::fs::create_dir(&slot).unwrap();
        let parent = std::fs::File::open(&slot).unwrap();
        let publish = |name: &str, bytes: &[u8]| replace_cache(&parent, name.as_ref(), bytes);
        publish("index", b"old").unwrap();
        let mut pinned = std::fs::File::open(slot.join("index")).unwrap();
        std::fs::rename(&slot, &moved).unwrap();
        std::fs::create_dir(&slot).unwrap();
        assert!(publish("../escape", b"no").is_err());
        publish("index", b"new").unwrap();
        let mut old = String::new();
        pinned.read_to_string(&mut old).unwrap();
        assert_eq!(old, "old");
        assert!(!slot.join("index").exists());
        assert!(!dir.join("escape").exists());
        let path = moved.join("index");
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o077,
            0
        );
        assert_eq!(std::fs::read_dir(moved).unwrap().count(), 1);
    }

    #[test]
    fn unsupported_directory_sync_only_succeeds_under_portable_policy() {
        use crate::publication::staging::{stream_with_sync, SyncPoint};
        use std::io::Write;
        let dir = TempDir::new("strict-sync").unwrap();
        let path = dir.join("out");
        let directory = std::fs::File::open(dir.path()).unwrap();
        for strict in [true, false] {
            let mut steps = Vec::new();
            let seen = std::cell::Cell::new(false);
            let result = stream_with_sync(
                &directory,
                &path,
                0o600,
                |file| file.write_all(b"complete"),
                |stage| {
                    std::fs::rename(stage, &path)?;
                    seen.set(true);
                    Ok(())
                },
                |file, point| {
                    let is_dir = matches!(point, SyncPoint::Directory);
                    assert_eq!(is_dir, file.metadata()?.is_dir());
                    assert_eq!(is_dir, seen.get());
                    steps.push(is_dir);
                    let result = if is_dir {
                        Err(io::ErrorKind::InvalidInput.into())
                    } else {
                        file.sync_all()
                    };
                    if strict {
                        result
                    } else {
                        point.if_supported(result)
                    }
                },
            );
            assert_eq!(steps, [false, true]);
            if strict {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
            } else {
                result.unwrap();
            }
            assert_eq!(std::fs::read(&path).unwrap(), b"complete");
        }
    }

    #[test]
    fn a_temporary_left_by_a_crash_is_passed_over_not_removed() {
        let dir = TempDir::new("replace-squat").unwrap();
        let path = dir.join("state");
        // The names the next calls in this process would take, as a crashed
        // process with this pid would have left them. Tests in other
        // threads take serials too, which only moves this one further on.
        let next =
            crate::publication::staging::REPLACE_SERIAL.load(std::sync::atomic::Ordering::Relaxed);
        let squatters: Vec<_> = (next..next + 8)
            .map(|serial| dir.join(format!(".td-replace.{}.{serial}.tmp", std::process::id())))
            .collect();
        for squatter in &squatters {
            std::fs::write(squatter, b"left").unwrap();
        }
        replace(&path, b"placed", 0o600).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"placed");
        for squatter in &squatters {
            assert_eq!(std::fs::read(squatter).unwrap(), b"left");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod held_lock_tests {
    use super::*;
    use std::fs::{File, OpenOptions, TryLockError};
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    fn open(path: &Path) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .unwrap()
    }

    /// Ends the child however the test ends.
    struct Reaped(Child);

    impl Drop for Reaped {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A child holding a copy of the description, as one another thread
    /// forked would until it execs, does not keep a dropped lock held.
    #[test]
    fn a_dropped_lock_is_free_while_a_child_shares_its_description() {
        let dir = TempDir::new("td-fs-held-lock").unwrap();
        for (name, shared) in [("exclusive", false), ("shared", true)] {
            let path = dir.join(name);
            let file = open(&path);
            if shared {
                file.try_lock_shared().unwrap();
            } else {
                file.try_lock().unwrap();
            }
            let mut child = Reaped(
                Command::new("sleep")
                    .arg("60")
                    .stdin(Stdio::from(file.try_clone().unwrap()))
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap(),
            );
            let held = HeldLock::new(file);
            let other = open(&path);
            assert!(matches!(other.try_lock(), Err(TryLockError::WouldBlock)));
            drop(held);
            other.try_lock().unwrap();
            // The child still holds its copy: the lock was free all the same.
            assert!(child.0.try_wait().unwrap().is_none());
        }
    }

    /// A handed-off lock stays taken for the child that keeps it, and
    /// comes free when the child's last copy closes.
    #[test]
    fn a_handed_off_lock_stays_with_the_child() {
        let dir = TempDir::new("td-fs-held-lock").unwrap();
        let path = dir.join("lease");
        let file = open(&path);
        file.try_lock().unwrap();
        let held = HeldLock::new(file);
        let mut child = Reaped(
            Command::new("sleep")
                .arg("60")
                .stdin(held.try_clone().unwrap())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        held.hand_off();
        let other = open(&path);
        assert!(matches!(other.try_lock(), Err(TryLockError::WouldBlock)));
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        // A sibling test's fork may keep a copy of the description briefly.
        let deadline = Instant::now() + Duration::from_secs(5);
        while let Err(e) = other.try_lock() {
            assert!(matches!(e, TryLockError::WouldBlock), "{e}");
            assert!(Instant::now() < deadline, "the lease outlived its child");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
