//! One length-prefixed SCGI request per connection, on a fixed local socket.
use crate::{directory, invalid};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::Duration;
use td_alloc::format_into;

pub(crate) const REVIEW_COOKIE: &str = "__Host-td-review";

pub(crate) fn frame<'a>(input: &mut impl Read, buf: &'a mut [u8]) -> io::Result<&'a str> {
    let mut size = 0;
    for i in 0..=5 {
        let mut byte = [0];
        input.read_exact(&mut byte)?;
        let [byte] = byte;
        match byte {
            b':' if i > 0 => break,
            b'0'..=b'9' if i < 5 && (i > 0 || byte != b'0') => {
                size = size * 10 + usize::from(byte - b'0')
            }
            _ => return Err(invalid()),
        }
    }
    let bytes = buf.get_mut(..size).ok_or_else(invalid)?;
    input.read_exact(bytes)?;
    let mut comma = [0];
    input.read_exact(&mut comma)?;
    if comma != *b"," {
        return Err(invalid());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
    text.strip_suffix('\0').ok_or_else(invalid)
}

pub(crate) struct Runtime {
    guard: File,
    mode: u32,
}

fn owned(run: &Path) -> io::Result<Runtime> {
    let guard = directory(run)?;
    let opened = guard.metadata()?;
    let named = run.symlink_metadata()?;
    let mode = match opened.mode() & 0o7777 {
        0o700 | 0o2700 => 0o600,
        0o2710 => 0o660,
        _ => return Err(invalid()),
    };
    if !named.is_dir()
        || (named.dev(), named.ino()) != (opened.dev(), opened.ino())
        || opened.uid() != fs::metadata("/proc/self")?.uid()
    {
        return Err(invalid());
    }
    Ok(Runtime { guard, mode })
}

impl Runtime {
    pub(crate) fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            guard: self.guard.try_clone()?,
            mode: self.mode,
        })
    }

    pub(crate) fn lock(repo: &Path, run: &Path) -> io::Result<Self> {
        let root = directory(repo)?.metadata()?;
        let runtime = owned(run)?;
        let opened = runtime.guard.metadata()?;
        if (opened.dev(), opened.ino()) == (root.dev(), root.ino()) {
            return Err(invalid());
        }
        runtime.guard.try_lock().map_err(|e| match e {
            fs::TryLockError::Error(e) => e,
            fs::TryLockError::WouldBlock => io::Error::other("handler busy"),
        })?;
        Ok(runtime)
    }

    pub(crate) fn path<'a>(&self, buf: &'a mut [u8; 128], name: &str) -> io::Result<&'a Path> {
        Ok(Path::new(
            format_into(
                buf,
                format_args!("/proc/self/fd/{}/{name}", self.guard.as_raw_fd()),
            )
            .map_err(|_| invalid())?,
        ))
    }

    pub(crate) fn dir(&self) -> &File {
        &self.guard
    }

    fn operator(&self, create: bool) -> io::Result<Self> {
        let mut buf = [0; 128];
        let path = self.path(&mut buf, "operator")?;
        if create {
            td_fs::private_dir(path)?;
        }
        let dir = owned(path)?;
        if dir.mode != 0o600 {
            return Err(invalid());
        }
        Ok(dir)
    }

    pub(crate) fn control(&self) -> io::Result<UnixListener> {
        self.operator(true)?.bind("control.sock")
    }

    pub(crate) fn connect(run: &Path) -> io::Result<UnixStream> {
        let dir = owned(run)?.operator(false)?;
        let mut buf = [0; 128];
        let path = dir.path(&mut buf, "control.sock")?;
        let m = path.symlink_metadata()?;
        if !m.file_type().is_socket()
            || m.mode() & 0o7777 != 0o600
            || m.uid() != dir.guard.metadata()?.uid()
        {
            return Err(invalid());
        }
        UnixStream::connect(path)
    }

    pub(crate) fn bind(&self, name: &str) -> io::Result<UnixListener> {
        let mut buf = [0; 128];
        let socket = self.path(&mut buf, name)?;
        let mut staging = [0; 128];
        let temp = self.path(&mut staging, ".listener")?;
        for file in [socket, temp] {
            match file.symlink_metadata() {
                Ok(m) if !m.file_type().is_socket() => return Err(invalid()),
                Ok(_) if file == temp => fs::remove_file(file)?,
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        let listener = UnixListener::bind(temp)?;
        let publish = || {
            fs::set_permissions(temp, fs::Permissions::from_mode(self.mode))?;
            let m = temp.symlink_metadata()?;
            if !m.file_type().is_socket()
                || m.mode() & 0o7777 != self.mode
                || (self.mode == 0o660 && m.gid() != self.guard.metadata()?.gid())
            {
                return Err(invalid());
            }
            fs::rename(temp, socket)
        };
        if let Err(e) = publish() {
            let _ = fs::remove_file(temp);
            return Err(e);
        }
        Ok(listener)
    }
}

pub(crate) fn serve(
    listener: &UnixListener,
    handle: impl Fn(UnixStream) + Sync,
    count: usize,
) -> ! {
    std::thread::scope(|scope| {
        let worker = || loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    let timeout = Some(Duration::from_secs(30));
                    if stream.set_read_timeout(timeout).is_ok()
                        && stream.set_write_timeout(timeout).is_ok()
                    {
                        handle(stream);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => std::thread::sleep(Duration::from_millis(200)),
            }
        };
        for _ in 1..count {
            if std::thread::Builder::new()
                .spawn_scoped(scope, worker)
                .is_err()
            {
                break;
            }
        }
        worker()
    })
}
