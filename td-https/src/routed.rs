//! Each gateway alone owns one runtime directory. The router can
//! connect to its two sockets but cannot replace them.
use super::{serve, Application, Control, Error, Listener, Settings};
use std::{
    fs::{self, File},
    io,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::Path,
    time::Instant,
};
use td_fs::SocketPath;

fn invalid() -> io::Error {
    io::ErrorKind::InvalidInput.into()
}

#[derive(Clone, Copy)]
pub(super) struct Paths {
    pub(super) http: SocketPath,
    pub(super) tls: SocketPath,
}
impl Paths {
    pub(super) fn new(dir: &Path) -> io::Result<Self> {
        if !dir.is_absolute() {
            return Err(invalid());
        }
        let path = |name: &str| {
            let mut buf = [0; SocketPath::MAX_LEN];
            let text = td_alloc::format_into(
                &mut buf,
                format_args!("{dir}/{name}.sock", dir = dir.to_str().ok_or_else(invalid)?),
            )
            .map_err(|_| invalid())?;
            SocketPath::new(Path::new(text))
        };
        Ok(Self {
            http: path("http")?,
            tls: path("tls")?,
        })
    }
}

fn directory(path: &Path) -> io::Result<(fs::Metadata, u32)> {
    let dir = path.parent().ok_or_else(invalid)?;
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir() {
        return Err(invalid());
    }
    let mode = socket_mode(meta.mode() & 0o7777, meta.uid()).ok_or_else(invalid)?;
    if mode == 0o600 {
        td_fs::check_private_socket_parent(path)?
    } else {
        td_fs::check_server_ancestors(dir, meta.uid())?
    }
    Ok((meta, mode))
}

fn socket_mode(mode: u32, owner: u32) -> Option<u32> {
    match mode {
        0o700 => Some(0o600),
        0o2710 if owner != 0 => Some(0o660),
        _ => None,
    }
}
fn trusted(dir: (u32, u32), socket: (u32, u32), mode: u32) -> bool {
    dir.0 == socket.0 && (mode == 0o600 || dir.1 == socket.1)
}

fn checked(path: &Path, dir: &fs::Metadata, mode: u32) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    if !meta.file_type().is_socket()
        || meta.mode() & 0o7777 != mode
        || !trusted((dir.uid(), dir.gid()), (meta.uid(), meta.gid()), mode)
    {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn connect(
    group: &'static td_fs::UnixConnectGroup,
    path: SocketPath,
    deadline: Instant,
) -> io::Result<UnixStream> {
    let (dir, mode) = directory(path.as_path())?;
    checked(path.as_path(), &dir, mode)?;
    group.connect_until(path, deadline)
}

struct Lock(File);
impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
pub(super) struct Bound {
    _guard: Lock,
    pub(super) http: UnixListener,
    pub(super) tls: UnixListener,
}
pub(super) fn bind(dir: &Path) -> io::Result<Bound> {
    let paths = Paths::new(dir)?;
    let (meta, mode) = directory(paths.http.as_path())?;
    if meta.uid() != fs::metadata("/proc/self")?.uid() {
        return Err(invalid());
    }
    let guard = File::open(dir)?;
    guard.try_lock()?;
    let open = |path: &Path| {
        match path.symlink_metadata() {
            Ok(m) if m.file_type().is_socket() && m.uid() == meta.uid() => fs::remove_file(path)?,
            Ok(_) => return Err(invalid()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        let listener = UnixListener::bind(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        checked(path, &meta, mode)?;
        Ok(listener)
    };
    Ok(Bound {
        _guard: Lock(guard),
        http: open(paths.http.as_path())?,
        tls: open(paths.tls.as_path())?,
    })
}

/// Serve one fixed gateway behind a local router. The caller has
/// accepted the CA terms. The public port is used only for Host checks.
pub fn run_routed(
    settings: &Settings,
    state: &Path,
    socket: Application<'_>,
    dir: &Path,
    port: u16,
    control: &Control,
) -> Result<(), Error> {
    if port == 0 {
        return Err(Error::Invalid);
    }
    let bound = bind(dir).map_err(|_| Error::Transport)?;
    serve(
        settings,
        state,
        socket,
        Listener::Routed(bound.http),
        Listener::Routed(bound.tls),
        port,
        control,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn owner_and_group_must_match_the_shared_directory() {
        assert_eq!(socket_mode(0o2710, 978), Some(0o660));
        assert_eq!(socket_mode(0o2710, 0), None);
        assert_eq!(socket_mode(0o2770, 978), None);
        assert!(trusted((978, 977), (978, 977), 0o660));
        assert!(!trusted((978, 977), (979, 977), 0o660));
        assert!(!trusted((978, 977), (978, 978), 0o660));
    }

    #[test]
    fn private_endpoints_restart_and_preserve_files() -> io::Result<()> {
        let dir = td_fs::TempDir::new("https-route")?;
        let bound = bind(dir.path())?;
        assert!(bind(dir.path()).is_err());
        let path = dir.join("tls.sock");
        td_fs::check_private_socket(&path)?;
        drop(bound);
        drop(bind(dir.path())?);
        fs::remove_file(&path)?;
        fs::write(&path, b"keep")?;
        assert!(bind(dir.path()).is_err());
        assert_eq!(fs::read(path)?, b"keep");
        Ok(())
    }
}
