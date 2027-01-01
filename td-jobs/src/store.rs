//! Private per-name state. A job holds its lock throughout the run.

use crate::schedule::Record;
use crate::{path, read_into, Error, Result};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub const LOG_BYTES: usize = 64 * 1024;

pub struct Store(File);

impl Store {
    pub fn open(directory: &Path, create: bool) -> Result<Option<Self>> {
        if create {
            td_fs::private_dir(directory)?;
        } else if let Err(e) = td_fs::check_private_dir(directory) {
            if e.kind() == io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(e.into());
        }
        Ok(Some(Self(File::open(directory)?)))
    }

    pub fn worker_input(&self) -> Result<File> {
        Ok(self.0.try_clone()?)
    }

    // Only the dispatcher passes an already locked descriptor for this
    // job's directory. A new open cannot take the same exclusive lock.
    pub fn worker(&self) -> Result<Self> {
        let passed = Self(File::from(io::stdin().as_fd().try_clone_to_owned()?));
        let a = passed.0.metadata()?;
        let b = self.0.metadata()?;
        if (a.dev(), a.ino()) != (b.dev(), b.ino()) || !self.busy()? || !passed.lock()? {
            return Err(Error::Reason("missing dispatcher's job lock"));
        }
        Ok(passed)
    }

    fn file<'a>(&self, name: &str, buf: &'a mut [u8]) -> Result<&'a Path> {
        path(
            buf,
            format_args!("/proc/self/fd/{}/{name}", self.0.as_raw_fd()),
        )
    }

    pub fn load(&self) -> Result<Record> {
        let mut storage = [0; 64];
        let record = self.file("record", &mut storage)?;
        let file = match td_fs::open_real_file(record, "job record") {
            Ok((file, _)) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Record::default()),
            Err(e) => return Err(e.into()),
        };
        let mut line = [0; 128];
        let bytes = read_into(file, &mut line, "job record too long")?;
        std::str::from_utf8(bytes)
            .ok()
            .and_then(Record::parse)
            .ok_or(Error::Reason(
                "invalid job record, move it aside to reset this job",
            ))
    }

    pub fn save(&self, record: Record) -> Result<()> {
        let mut line = [0; 128];
        let bytes = td_alloc::format_into(&mut line, format_args!("{record}"))
            .map_err(|_| Error::Reason("cannot encode job record"))?;
        td_fs::replace(self.file("record", &mut [0; 64])?, bytes.as_bytes(), 0o600)?;
        Ok(())
    }

    pub fn lock(&self) -> Result<bool> {
        match self.0.try_lock() {
            Ok(()) => Ok(true),
            Err(std::fs::TryLockError::WouldBlock) => Ok(false),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    pub fn busy(&self) -> Result<bool> {
        match self.0.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    pub fn output(&self, bytes: &[u8], complete: bool) -> Result<()> {
        if complete {
            td_fs::replace(self.file("log", &mut [0; 64])?, bytes, 0o600)?;
        } else {
            td_fs::replace_cache(&self.0, "log".as_ref(), bytes)?;
        }
        Ok(())
    }

    pub fn print_log(&self, out: &mut impl Write) -> Result<()> {
        let mut storage = [0; 64];
        let path = self.file("log", &mut storage)?;
        let file = match td_fs::open_real_file(path, "job log") {
            Ok((file, _)) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Error::NoLog),
            Err(e) => return Err(e.into()),
        };
        io::copy(&mut file.take(LOG_BYTES as u64), out)?;
        Ok(())
    }
}
