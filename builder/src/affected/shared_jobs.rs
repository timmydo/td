//! The build jobs a run's cargo lanes share: a GNU make jobserver, which
//! cargo and rustc take jobs from. Each cargo has one job of its own and
//! takes the rest from here only while it compiles, so a lane running tests
//! leaves them to the others, and jobs added later reach a cargo that is
//! already running. Children open the pipe by its name under this process's
//! `/proc` entry; none inherits a descriptor.

use std::fs::{File, OpenOptions};
use std::io::{PipeReader, PipeWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

use td_engine::allocation::{format_in, Alloc};

/// What `CARGO_MAKEFLAGS` says before the pipe's path.
const FLAGS: &str = "-j --jobserver-auth=fifo:";

/// Linux's `O_NONBLOCK` as x86-64 spells it; the builder runs only there
/// (`sys.rs`).
const O_NONBLOCK: i32 = 0o4000;

pub(super) struct SharedJobs {
    /// Keeps the pipe open under the name in `makeflags`.
    _name: PipeReader,
    /// The same pipe, read without waiting.
    free: File,
    add: PipeWriter,
    makeflags: String,
}

impl SharedJobs {
    /// None shared yet. An error leaves each cargo its own job count.
    pub(super) fn new(admission: &Alloc) -> std::io::Result<Self> {
        let (name, add) = std::io::pipe()?;
        let (process, fd) = (std::process::id(), name.as_raw_fd());
        let makeflags = format_in(admission, format_args!("{FLAGS}/proc/{process}/fd/{fd}"))
            .map_err(|_| std::io::ErrorKind::OutOfMemory)?;
        let free = OpenOptions::new()
            .read(true)
            .custom_flags(O_NONBLOCK)
            .open(makeflags.strip_prefix(FLAGS).unwrap_or_default())?;
        Ok(Self {
            _name: name,
            free,
            add,
            makeflags,
        })
    }

    /// `CARGO_MAKEFLAGS` for a cargo that shares these jobs.
    pub(super) fn makeflags(&self) -> &str {
        &self.makeflags
    }

    /// Share `jobs` more. A failed write shares fewer, which only costs time.
    pub(super) fn add(&self, jobs: usize) {
        for _ in 0..jobs {
            if (&self.add).write_all(b"+").is_err() {
                return;
            }
        }
    }

    /// Take back `jobs`, all or none, without waiting for one in use. Two
    /// calls at once can each miss what the other holds; the lanes call
    /// this under their grants' lock.
    pub(super) fn take(&self, jobs: usize) -> bool {
        for taken in 0..jobs {
            if (&self.free).read_exact(&mut [0u8; 1]).is_err() {
                self.add(taken);
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn jobs_are_taken_back_all_or_none() {
        let jobs = SharedJobs::new(&Alloc::UNLIMITED).unwrap();
        assert!(jobs.take(0));
        assert!(!jobs.take(1));
        jobs.add(3);
        assert!(!jobs.take(4));
        assert!(jobs.take(3));
        assert!(!jobs.take(1));
    }
}
