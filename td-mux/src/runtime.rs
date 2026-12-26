//! The lock serializes admission, stale socket reclamation and counting.
//! Same-uid processes and root share authority, as for td-fs private sockets.
use crate::{wire, Result};
use std::{
    env,
    fs::{self, File, Permissions, TryLockError},
    io::{self, Write},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use td_fs::{
    check_private_socket, check_private_socket_parent, private_dir, unix_connect_until, SocketPath,
};

/// Sessions under one home. Each is a process of its own, some 2 MiB and what
/// its terminal has kept, up to 33 MiB more; `list` holds a socket for each at
/// once, a quarter of a process's 1024 descriptors.
const LIMIT: usize = 256;
const FULL: &str = "256 sessions are open, the most there can be: end one (td-mux list names them)";
const CONNECT: Duration = Duration::from_millis(150);
pub struct Directory {
    pub home: PathBuf,
    dir: SocketPath,
}

fn child(parent: &Path, name: &str) -> Result<SocketPath> {
    let mut buffer = [0; SocketPath::MAX_LEN];
    let path = td_alloc::format_into(
        &mut buffer,
        format_args!("{}/{name}", parent.to_str().ok_or("non-UTF-8 home")?),
    )
    .map_err(|_| "socket path too long")?;
    Ok(SocketPath::new(Path::new(path))?)
}

impl Directory {
    pub fn open(name: &str) -> Result<Self> {
        let home = env::var_os("HOME").ok_or("HOME is unset")?;
        if !Path::new(&home).is_absolute() {
            return Err("HOME must be absolute".into());
        }
        let home = fs::canonicalize(home)?;
        let uid = fs::metadata("/proc/self")?.uid();
        if fs::metadata(&home)?.uid() != uid {
            return Err("expected your own home".into());
        }
        let dir = child(&home, ".td-mux")?;
        let path = child(dir.as_path(), name)?;
        td_fs::check_server_ancestors(dir.as_path(), uid)?;
        private_dir(dir.as_path())?;
        check_private_socket_parent(path.as_path())?;
        Ok(Self { home, dir })
    }

    pub fn dial(&self, name: &str) -> Result<UnixStream> {
        let path = child(self.dir.as_path(), name)?;
        check_private_socket(path.as_path())?;
        Ok(unix_connect_until(
            path.as_path(),
            Instant::now() + CONNECT,
        )?)
    }

    fn scan(
        &self,
        mut visit: impl FnMut(SocketPath, Option<UnixStream>) -> Result<()>,
    ) -> Result<usize> {
        let mut count = 0;
        for (index, entry) in fs::read_dir(self.dir.as_path())?.enumerate() {
            if index >= LIMIT {
                return Err("unexpected entries in .td-mux".into());
            }
            let filename = entry?.file_name();
            let name = filename
                .to_str()
                .filter(|s| td_mux_core::task(s))
                .ok_or("unexpected file in .td-mux")?;
            let path = child(self.dir.as_path(), name)?;
            if let Err(e) = check_private_socket(path.as_path()) {
                if e.kind() == io::ErrorKind::NotFound {
                    continue;
                }
                return Err(e.into());
            }
            match unix_connect_until(path.as_path(), Instant::now() + CONNECT) {
                Ok(stream) => {
                    visit(path, Some(stream))?;
                    count += 1;
                }
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    if let Err(error) = fs::remove_file(path.as_path()) {
                        if error.kind() != io::ErrorKind::NotFound {
                            return Err(error.into());
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(_) => {
                    visit(path, None)?;
                    count += 1;
                }
            }
        }
        Ok(count)
    }

    fn lock(&self) -> Result<File> {
        let lock = File::open(self.dir.as_path())?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match lock.try_lock() {
                Ok(()) => return Ok(lock),
                Err(TryLockError::Error(error)) => return Err(error.into()),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(_) => return Err("another td-mux operation is in progress".into()),
            }
        }
    }

    pub fn list(&self) -> Result<()> {
        let lock = self.lock()?;
        let mut snapshot: [Option<_>; LIMIT] = std::array::from_fn(|_| None);
        let mut slots = snapshot.iter_mut();
        self.scan(|path, stream| {
            // Ask immediately, before any unresponsive sibling can delay us.
            let stream = stream
                .and_then(|mut socket| wire::post(&mut socket, b'L', None).ok().map(|()| socket));
            *slots.next().ok_or(FULL)? = Some((path, stream));
            Ok(())
        })?;
        drop(lock);
        for (path, stream) in snapshot.into_iter().flatten() {
            let name = path
                .as_path()
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or("invalid task name")?;
            let state = match stream.and_then(|mut stream| wire::reply(&mut stream).ok()) {
                Some(b'A') => "attached",
                Some(b'D') => "detached",
                _ => "unavailable",
            };
            writeln!(io::stdout(), "{name}\t{state}")?;
        }
        Ok(())
    }

    pub fn bind(&self, name: &str) -> Result<Endpoint> {
        let _lock = self.lock()?;
        let path = child(self.dir.as_path(), name)?;
        check_private_socket_parent(path.as_path())?;
        let count = self.scan(|other, _| {
            if path == other {
                return Err(wire::EXISTS.into());
            }
            Ok(())
        })?;
        if count >= LIMIT {
            return Err(FULL.into());
        }
        let listener = UnixListener::bind(path.as_path())?;
        let meta = fs::symlink_metadata(path.as_path())?;
        let endpoint = Endpoint {
            listener,
            path,
            id: (meta.dev(), meta.ino()),
        };
        fs::set_permissions(path.as_path(), Permissions::from_mode(0o600))?;
        check_private_socket(path.as_path())?;
        endpoint.listener.set_nonblocking(true)?;
        Ok(endpoint)
    }
}

pub struct Endpoint {
    pub listener: UnixListener,
    path: SocketPath,
    id: (u64, u64),
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let path = self.path.as_path();
        if fs::symlink_metadata(path).is_ok_and(|m| (m.dev(), m.ino()) == self.id) {
            let _ = fs::remove_file(path);
        }
    }
}
