//! Socket names relative to an open directory the caller identified.
use crate::invalid;
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::Path,
};
use td_fs::SocketPath;

pub(super) struct Directory(File);

impl Directory {
    pub(super) fn open(path: &Path, device: u64, inode: u64) -> io::Result<Self> {
        // O_DIRECTORY | O_NOFOLLOW: never open a substituted device or FIFO.
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(0x10000 | 0x20000)
            .open(path)?;
        let info = dir.metadata()?;
        if info.dev() != device
            || info.ino() != inode
            || info.uid() != fs::metadata("/proc/self")?.uid()
            || info.mode() & 0o7777 != 0o700
        {
            return Err(invalid(
                "endpoint directory identity, owner or mode differs",
            ));
        }
        Ok(Self(dir))
    }
}

pub(super) struct Endpoint<'a> {
    path: SocketPath,
    directory: Option<&'a Directory>,
}

pub(super) struct Endpoints<'a> {
    pub(super) control: Option<Endpoint<'a>>,
    pub(super) screen: Option<Endpoint<'a>>,
    pub(super) keyboard: Option<Endpoint<'a>>,
    pub(super) serial_input: Option<Endpoint<'a>>,
    pub(super) hotplug: Option<Endpoint<'a>>,
    pub(super) usb_port: Option<Endpoint<'a>>,
    pub(super) pointer: Option<Endpoint<'a>>,
    pub(super) vm_port: Option<Endpoint<'a>>,
    pub(super) forward_ssh: Option<Endpoint<'a>>,
}

impl<'a> Endpoint<'a> {
    pub(super) fn new(name: &OsStr, directory: Option<&'a Directory>) -> io::Result<Self> {
        let name = Path::new(name);
        let path = if let Some(dir) = directory {
            if name.file_name() != Some(name.as_os_str()) {
                return Err(invalid("endpoint must be one filename"));
            }
            let leaf = name
                .to_str()
                .ok_or_else(|| invalid("non-UTF-8 endpoint name"))?;
            let mut bytes = [0; SocketPath::MAX_LEN];
            let mut out = io::Cursor::new(bytes.as_mut_slice());
            write!(out, "/proc/self/fd/{}/{leaf}", dir.0.as_raw_fd())
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
            let used = out.position() as usize;
            let bytes = bytes.get(..used).ok_or(io::ErrorKind::InvalidInput)?;
            SocketPath::new(Path::new(OsStr::from_bytes(bytes)))?
        } else {
            SocketPath::new(name)?
        };
        Ok(Self { path, directory })
    }

    pub(super) fn bind_path(&self) -> io::Result<&Path> {
        let path = self.path.as_path();
        if self.directory.is_none() {
            td_fs::check_private_socket_parent(path)?;
        }
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::{
        fs::{symlink, PermissionsExt},
        net::UnixDatagram,
    };

    #[test]
    fn socket_names_stay_with_the_pinned_directory() -> io::Result<()> {
        let root = td_fs::TempDir::new("td-vmm-endpoint")?;
        let path = root.path().join("original");
        let moved = root.path().join("moved");
        fs::DirBuilder::new().create(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        let id = fs::metadata(&path)?;
        let pinned = Directory::open(&path, id.dev(), id.ino())?;
        fs::rename(&path, &moved)?;
        symlink(&moved, &path)?;
        assert!(Directory::open(&path, id.dev(), id.ino()).is_err());
        fs::remove_file(&path)?;
        fs::create_dir(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        assert!(Directory::open(&path, id.dev(), id.ino()).is_err());
        let prefix = format!("/proc/self/fd/{}/", pinned.0.as_raw_fd());
        let longest = "a".repeat(SocketPath::MAX_LEN - prefix.len());
        let expected = format!("{prefix}{longest}");
        let over = format!("{longest}b");
        (|| -> io::Result<()> {
            let endpoint = Endpoint::new(longest.as_ref(), Some(&pinned))?;
            assert_eq!(endpoint.bind_path()?, Path::new(&expected));
            assert_eq!(
                Endpoint::new(over.as_ref(), Some(&pinned))
                    .err()
                    .map(|e| e.kind()),
                Some(io::ErrorKind::InvalidInput)
            );
            Ok(())
        })()?;
        let sock = Endpoint::new("keyboard".as_ref(), Some(&pinned))?;
        let _bound = UnixDatagram::bind(sock.bind_path()?)?;
        assert!(moved.join("keyboard").exists());
        assert!(!path.join("keyboard").exists());
        for bad in [
            "",
            ".",
            "..",
            "/elsewhere",
            "two/names",
            "./screen",
            "screen/",
        ] {
            assert!(Endpoint::new(bad.as_ref(), Some(&pinned)).is_err(), "{bad}");
        }
        assert!(Endpoint::new("keyboard".as_ref(), None).is_err());
        fs::set_permissions(&moved, fs::Permissions::from_mode(0o750))?;
        assert!(Directory::open(&moved, id.dev(), id.ino()).is_err());
        Ok(())
    }
}
