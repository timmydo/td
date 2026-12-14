//! Private Linux x86-64 Unix socket publication. No worker or consumer access.

use std::ffi::OsStr;
use std::fs::{self, File, Metadata, OpenOptions, Permissions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path};
use td_widgets::control_socket::{
    overflow_uid, socket_name, status_uid, unambiguous_uid, DescriptorPath, RecordError,
    PATH_BYTES, STATUS_BYTES, UID_BYTES,
};

const O_DIRECTORY: i32 = 0o200000;
const O_NOFOLLOW: i32 = 0o400000;
const O_PATH: i32 = 0o10000000;

/// Owns the listener and pins both its parent and filesystem socket inode.
/// Explicit close reports cleanup errors; Drop attempts the same check.
#[derive(Debug)]
pub struct Socket {
    listener: UnixListener,
    parent: File,
    pinned_path: PinnedPath,
    node: File,
    cleanup: bool,
}

impl Socket {
    /// Existing names are never replaced or connected to, including stale sockets.
    /// Requires an absolute pathname and an owned mode-0700 parent.
    pub fn bind(path: &Path) -> io::Result<Self> {
        Self::bind_with(path, current_uid()?, || Ok(()))
    }

    fn bind_with(
        path: &Path,
        uid: u32,
        before_check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<Self> {
        let name = socket_name(path.as_os_str().as_bytes()).ok_or_else(|| invalid(
            "control socket needs an absolute non-NUL path of at most 107 bytes and a basename of at most 80 bytes",
        ))?;
        let parent_path = path
            .parent()
            .ok_or_else(|| invalid("missing socket parent"))?;
        let parent = directory(parent_path, uid)?;
        let original_parent = parent.metadata()?;
        private_parent(&original_parent, uid)?;
        let pinned_path = descriptor_path(&parent, Some(name))?;
        if pinned_path.0.bytes().len() > PATH_BYTES {
            return Err(invalid(
                "descriptor-pinned socket path exceeds Linux pathname limit",
            ));
        }
        match fs::symlink_metadata(&pinned_path) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "control endpoint already exists; remove it explicitly",
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(&pinned_path)?;
        let node = OpenOptions::new()
            .read(true)
            .custom_flags(O_PATH | O_NOFOLLOW)
            .open(&pinned_path)
            .map_err(|error| {
                publication_error(
                    "socket bound but inode could not be pinned; name retained",
                    error,
                )
            })?;
        let metadata = node.metadata()?;
        if !metadata.file_type().is_socket() || metadata.uid() != uid {
            return Err(io::Error::other(
                "bound socket name changed before inode pinning; name retained",
            ));
        }
        let socket = Self {
            listener,
            parent,
            pinned_path,
            node,
            cleanup: true,
        };
        // The kernel procfs link addresses the pinned inode, not a renamed leaf.
        fs::set_permissions(
            descriptor_path(&socket.node, None)?,
            Permissions::from_mode(0o600),
        )?;
        let metadata = socket.node.metadata()?;
        if metadata.mode() & 0o7777 != 0o600 || metadata.uid() != uid {
            return Err(io::Error::other(
                "control socket permissions could not be established",
            ));
        }
        socket.listener.set_nonblocking(true)?;
        before_check()?;
        let visible_parent = directory(parent_path, uid)?.metadata()?;
        private_parent(&visible_parent, uid)?;
        if identity(&visible_parent) != identity(&original_parent) {
            return Err(io::Error::other(
                "control socket parent changed during publication",
            ));
        }
        socket.check_name()?;
        Ok(socket)
    }

    /// Accepted connections are nonblocking too; a separate worker owns all
    /// framing, connection admission, deadlines and response scheduling.
    pub fn accept(&self) -> io::Result<UnixStream> {
        let (stream, _) = self.listener.accept()?;
        stream.set_nonblocking(true)?;
        Ok(stream)
    }

    pub fn close(mut self) -> io::Result<()> {
        self.cleanup = false;
        self.remove_named()
    }

    fn check_name(&self) -> io::Result<()> {
        let named = fs::symlink_metadata(&self.pinned_path)?;
        if !named.file_type().is_socket() || identity(&named) != identity(&self.node.metadata()?) {
            return Err(io::Error::other(
                "control socket name no longer identifies the owned inode",
            ));
        }
        Ok(())
    }

    fn remove_named(&self) -> io::Result<()> {
        let result = self
            .check_name()
            .and_then(|()| fs::remove_file(&self.pinned_path));
        match result {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Distinguish an absent leaf from lost procfs descriptor access.
                fs::metadata(descriptor_path(&self.parent, None)?).map_err(|error| {
                    publication_error("control cleanup parent is unavailable", error)
                })?;
                Ok(())
            }
            Ok(()) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        if self.cleanup {
            let _ = self.remove_named();
        }
    }
}

#[derive(Debug)]
struct PublicationError {
    context: &'static str,
    cause: io::Error,
}

impl std::fmt::Display for PublicationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.context, self.cause)
    }
}

impl std::error::Error for PublicationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

fn publication_error(context: &'static str, cause: io::Error) -> io::Error {
    io::Error::other(PublicationError { context, cause })
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn identity(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn private_parent(metadata: &Metadata, uid: u32) -> io::Result<()> {
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o7777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "control socket parent must be caller-owned mode 0700",
        ));
    }
    Ok(())
}

#[derive(Debug)]
struct PinnedPath(DescriptorPath);

impl AsRef<Path> for PinnedPath {
    fn as_ref(&self) -> &Path {
        Path::new(OsStr::from_bytes(self.0.bytes()))
    }
}

fn descriptor_path(file: &File, child: Option<&[u8]>) -> io::Result<PinnedPath> {
    DescriptorPath::new(file.as_raw_fd(), child)
        .map(PinnedPath)
        .ok_or_else(|| invalid("invalid control descriptor path"))
}

fn directory(path: &Path, uid: u32) -> io::Result<File> {
    if !path.is_absolute() {
        return Err(invalid("socket parent must be absolute"));
    }
    let open = |path: &Path| {
        OpenOptions::new()
            .read(true)
            .custom_flags(O_PATH | O_DIRECTORY | O_NOFOLLOW)
            .open(path)
    };
    let mut current = open(Path::new("/"))?;
    trusted_ancestor(&current.metadata()?, uid)?;
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => {
                current = open(descriptor_path(&current, Some(name.as_bytes()))?.as_ref())?;
                trusted_ancestor(&current.metadata()?, uid)?;
            }
            _ => {
                return Err(invalid(
                    "socket parent requires normal directory components",
                ))
            }
        }
    }
    Ok(current)
}

fn trusted_ancestor(metadata: &Metadata, uid: u32) -> io::Result<()> {
    if !metadata.is_dir()
        || (metadata.uid() != uid && metadata.uid() != 0)
        || (metadata.mode() & 0o022 != 0 && metadata.mode() & 0o1000 == 0)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "socket ancestors must be caller/root-owned and not group/other-writable unless sticky",
        ));
    }
    Ok(())
}

fn current_uid() -> io::Result<u32> {
    let admission = td_alloc::Alloc::UNLIMITED;
    current_uid_in(&admission)
}

fn current_uid_in(admission: &dyn td_alloc::Reservations) -> io::Result<u32> {
    let mut status = td_alloc::filled_vec(admission, STATUS_BYTES + 1, 0)
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    let bytes = read_record(File::open("/proc/self/status")?, &mut status)?;
    let uid = status_uid(bytes).map_err(record_error)?;
    let mut value = [0; UID_BYTES + 1];
    let bytes = read_record(File::open("/proc/sys/kernel/overflowuid")?, &mut value)?;
    let overflow = overflow_uid(bytes).map_err(record_error)?;
    unambiguous_uid(uid, overflow).map_err(record_error)
}

// Each buffer includes the overflow byte. A full buffer always reaches
// the parser intact, even if the record arrived in several reads.
fn read_record(mut input: impl Read, bytes: &mut [u8]) -> io::Result<&[u8]> {
    let mut used = 0;
    while used < bytes.len() {
        let rest = bytes.get_mut(used..).ok_or(io::ErrorKind::InvalidData)?;
        match input.read(rest) {
            Ok(0) => break,
            Ok(n) if n <= rest.len() => used += n,
            Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    bytes
        .get(..used)
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

fn record_error(error: RecordError) -> io::Error {
    match error {
        RecordError::Invalid(message) => invalid(message),
        RecordError::Denied(message) => io::Error::new(io::ErrorKind::PermissionDenied, message),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::{symlink, DirBuilderExt};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use td_widgets::control_socket::NAME_BYTES;

    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            // Short fixed parent separates the basename and whole-path caps.
            for _ in 0..128 {
                let path = Path::new("/tmp").join(format!(
                    "tds{:x}-{:x}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::DirBuilder::new().mode(0o700).create(&path) {
                    Ok(()) => {
                        fs::set_permissions(&path, Permissions::from_mode(0o700)).unwrap();
                        return Self(path);
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("socket fixture: {error}"),
                }
            }
            panic!("socket fixture names exhausted");
        }
        fn path(&self, leaf: &str) -> PathBuf {
            self.0.join(leaf)
        }
        fn child(&self, name: &str) -> PathBuf {
            let path = self.path(name);
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, Permissions::from_mode(0o700)).unwrap();
            path
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn flags(file: &impl AsRawFd) -> u32 {
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd())).unwrap();
        let flags = info
            .lines()
            .find_map(|line| line.strip_prefix("flags:\t"))
            .unwrap();
        u32::from_str_radix(flags, 8).unwrap()
    }

    #[test]
    fn private_socket_is_reachable_by_requested_path_nonblocking_and_owned_on_close() {
        let dir = Directory::new();
        let path = dir.path("control");
        let socket = Socket::bind(&path).unwrap();
        let meta = fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_socket());
        assert_eq!(meta.mode() & 0o7777, 0o600);
        assert_eq!(meta.uid(), current_uid().unwrap());
        assert_eq!(flags(&socket.listener) & 0o4000, 0o4000);
        assert_ne!(flags(&socket.listener) & 0o2000000, 0);
        assert_eq!(
            socket.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let mut client = UnixStream::connect(&path).unwrap();
        let mut server = socket.accept().unwrap();
        assert_eq!(flags(&server) & 0o4000, 0o4000);
        assert_ne!(flags(&server) & 0o2000000, 0); // close-on-exec
        client.write_all(b"ping").unwrap();
        let mut bytes = [0; 4];
        server.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"ping");
        socket.close().unwrap();
        assert!(!path.exists());
        assert_eq!(fs::metadata(&dir.0).unwrap().mode() & 0o7777, 0o700);
    }

    #[test]
    fn existing_files_directories_symlinks_live_and_stale_sockets_are_never_replaced() {
        let dir = Directory::new();
        let file = dir.path("file");
        fs::write(&file, b"keep").unwrap();
        let directory = dir.child("directory");
        let link = dir.path("link");
        symlink("missing", &link).unwrap();
        let endpoint = dir.path("socket");
        let listener = UnixListener::bind(&endpoint).unwrap();
        for path in [&file, &directory, &link, &endpoint] {
            let before = fs::symlink_metadata(path).unwrap();
            assert_eq!(
                Socket::bind(path).err().unwrap().kind(),
                io::ErrorKind::AlreadyExists
            );
            assert_eq!(
                identity(&before),
                identity(&fs::symlink_metadata(path).unwrap())
            );
        }
        drop(listener);
        assert_eq!(
            Socket::bind(&endpoint).err().unwrap().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&file).unwrap(), b"keep");
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("missing"));
    }

    #[test]
    fn unowned_nonprivate_symlinked_and_escaping_parents_refuse_before_binding() {
        let dir = Directory::new();
        let path = dir.path("control");
        let uid = current_uid().unwrap();
        assert_eq!(
            Socket::bind_with(&path, uid.wrapping_add(1), || Ok(()))
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        for mode in [0o755, 0o750, 0o770, 0o1700, 0o2700] {
            fs::set_permissions(&dir.0, Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                Socket::bind(&path).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert!(!path.exists());
        }
        fs::set_permissions(&dir.0, Permissions::from_mode(0o700)).unwrap();
        let real = dir.child("real");
        symlink(&real, dir.path("alias")).unwrap();
        assert_eq!(
            Socket::bind(&dir.path("alias/control")).unwrap_err().kind(),
            io::ErrorKind::NotADirectory
        );
        assert!(!real.join("control").exists());
        let nested = dir.child("real/nested");
        assert_eq!(
            Socket::bind(&dir.path("alias/nested/control"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotADirectory
        );
        assert!(!nested.join("control").exists());
        assert_eq!(
            Socket::bind(&dir.path("real/../control"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        for path in [
            Path::new("relative"),
            Path::new("/"),
            Path::new("/tmp/\0control"),
        ] {
            assert_eq!(
                Socket::bind(path).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(
            Socket::bind(&dir.path(".")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            Socket::bind(&dir.path(&"x".repeat(PATH_BYTES)))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(!dir.path("control").exists());
    }

    #[test]
    fn cleanup_refuses_a_replacement_file_or_new_socket_at_the_same_name() {
        let dir = Directory::new();
        let path = dir.path("control");
        let socket = Socket::bind(&path).unwrap();
        fs::rename(&path, dir.path("moved")).unwrap();
        fs::write(&path, b"replacement stays").unwrap();
        assert!(socket.close().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"replacement stays");

        let path = dir.path("second");
        let old = Socket::bind(&path).unwrap();
        fs::rename(&path, dir.path("old-second")).unwrap();
        let new = Socket::bind(&path).unwrap();
        let identity_before = identity(&fs::symlink_metadata(&path).unwrap());
        drop(old);
        assert_eq!(
            identity(&fs::symlink_metadata(&path).unwrap()),
            identity_before
        );
        let _peer = UnixStream::connect(&path).unwrap();
        assert!(new.accept().is_ok());
        new.close().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn renamed_parent_cleanup_uses_the_pinned_directory_not_a_replacement_path() {
        let dir = Directory::new();
        let parent = dir.child("parent");
        let path = parent.join("control");
        let socket = Socket::bind(&path).unwrap();
        fs::rename(&parent, dir.path("old-parent")).unwrap();
        dir.child("parent");
        fs::write(&path, b"new directory's file").unwrap();
        socket.close().unwrap();
        assert!(!dir.path("old-parent/control").exists());
        assert_eq!(fs::read(&path).unwrap(), b"new directory's file");
    }

    #[test]
    fn publication_rechecks_parent_identity_and_cleans_only_its_pinned_candidate() {
        let dir = Directory::new();
        let parent = dir.child("parent");
        let path = parent.join("control");
        let result = Socket::bind_with(&path, current_uid().unwrap(), || {
            fs::rename(&parent, dir.path("old-parent"))?;
            dir.child("parent");
            fs::write(&path, b"keep")
        });
        assert!(result.is_err());
        assert!(!dir.path("old-parent/control").exists());
        assert_eq!(fs::read(&path).unwrap(), b"keep");
    }

    #[test]
    fn ownership_reads_admit_storage_and_stop_after_the_overflow_byte() {
        assert_eq!(
            current_uid_in(&td_alloc::Alloc::new(0)).unwrap_err().kind(),
            io::ErrorKind::OutOfMemory
        );
        assert_eq!(
            current_uid_in(&td_alloc::Alloc::new(1)).unwrap(),
            current_uid().unwrap()
        );
        let mut bytes = [0; UID_BYTES + 1];
        let mut reader = (&b"42949"[..]).chain(&b"67295\nxy"[..]);
        let record = read_record(&mut reader, &mut bytes).unwrap();
        assert_eq!(record, b"4294967295\nx");
        assert!(overflow_uid(record).is_err());
        assert_eq!(reader.into_inner().1, b"y");
        let record = read_record(&b"12\n"[..], &mut bytes).unwrap();
        assert_eq!(overflow_uid(record).unwrap(), 12);
    }

    #[test]
    fn publication_errors_keep_the_cause_and_display_it_with_context() {
        use std::error::Error;

        let cause = io::Error::from_raw_os_error(2);
        let expected = format!("publication: {cause}");
        let error = publication_error("publication", cause);
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert_eq!(error.to_string(), expected);
        let cause = error.source().unwrap().downcast_ref::<io::Error>().unwrap();
        assert_eq!(cause.raw_os_error(), Some(2));
    }

    #[test]
    fn malformed_and_denied_records_keep_their_error_kinds() {
        assert_eq!(
            record_error(status_uid(b"").unwrap_err()).kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            record_error(unambiguous_uid(1, 1).unwrap_err()).kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn private_parent_under_shared_ancestor_requires_sticky_protection() {
        let dir = Directory::new();
        let shared = dir.child("shared");
        let parent = dir.child("shared/private");
        fs::set_permissions(&shared, Permissions::from_mode(0o777)).unwrap();
        let path = parent.join("control");
        assert_eq!(
            Socket::bind(&path).err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(!path.exists());
        fs::set_permissions(&shared, Permissions::from_mode(0o1777)).unwrap();
        Socket::bind(&path).unwrap().close().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn basename_limit_trailing_slash_and_missing_cleanup_are_explicit() {
        let dir = Directory::new();
        let accepted = dir.path(&"x".repeat(NAME_BYTES));
        let refused = dir.path(&"x".repeat(NAME_BYTES + 1));
        assert!(refused.as_os_str().as_bytes().len() <= PATH_BYTES);
        Socket::bind(&accepted).unwrap().close().unwrap();
        assert_eq!(
            Socket::bind(&refused).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(!refused.exists());
        assert_eq!(
            Socket::bind(&dir.path("control/")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let path = dir.path("control");
        let socket = Socket::bind(&path).unwrap();
        fs::remove_file(&path).unwrap();
        socket.close().unwrap();
    }
}
