//! The process that owned a public Wayland connection when it was admitted.
use crate::{allocation, session, sys};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::{fs::MetadataExt, net::UnixStream};

/// Opcode, PID, proc directory inode and the declared application name.
pub(crate) const REQUEST_BYTES: usize = 13 + crate::app_policy::APPLICATION_NAME_MAX;

pub(crate) struct Target {
    pid: u32,
    directory: File,
    application: Option<&'static str>,
}

fn read_record(path: &str, buffer: &mut [u8]) -> Option<usize> {
    let mut file = File::open(path).ok()?;
    let mut n = 0;
    loop {
        let tail = buffer.get_mut(n..).filter(|v| !v.is_empty())?;
        let count = file.read(tail).ok()?;
        if count == 0 {
            return Some(n);
        }
        n += count;
    }
}

fn live_pid(fdinfo: &str) -> Option<u32> {
    let mut bytes = [0; 1024];
    let n = read_record(fdinfo, &mut bytes)?;
    std::str::from_utf8(bytes.get(..n)?)
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("Pid:"))?
        .trim()
        .parse()
        .ok()
}

impl Target {
    pub(crate) fn same_human_process(&self, other: &Self) -> bool {
        self.application.is_none()
            && other.application.is_none()
            && self.pid == other.pid
            && self
                .directory
                .metadata()
                .ok()
                .zip(other.directory.metadata().ok())
                .is_some_and(|(a, b)| a.ino() == b.ino())
    }

    pub(crate) fn capture(stream: &UnixStream) -> Option<Self> {
        let uid = sys::peer_uid(stream).ok()?;
        let application = if uid == session::HUMAN_UID {
            None
        } else {
            Some(
                session::application_policy()
                    .ok()?
                    .declaration_for_uid(uid)?
                    .application
                    .as_str(),
            )
        };
        Self::from_peer(stream, application)
    }

    fn from_peer(stream: &UnixStream, application: Option<&'static str>) -> Option<Self> {
        let peer = sys::peer_pidfd(stream).ok()?;
        let mut fd_path = [0; 32];
        let fdinfo = allocation::format_into(
            &mut fd_path,
            format_args!("/proc/self/fdinfo/{}", peer.as_raw_fd()),
        )
        .ok()?;
        let pid = live_pid(fdinfo).filter(|p| *p > 1)?;
        let mut pid_path = [0; 16];
        let path = allocation::format_into(&mut pid_path, format_args!("/proc/{pid}")).ok()?;
        let directory = File::open(path).ok()?;
        (live_pid(fdinfo) == Some(pid)).then_some(Self {
            pid,
            directory,
            application,
        })
    }

    pub(crate) fn duplicate(&self) -> Option<Self> {
        Some(Self {
            directory: self.directory.try_clone().ok()?,
            pid: self.pid,
            application: self.application,
        })
    }

    pub(crate) fn request<'a>(&self, storage: &'a mut [u8]) -> Option<&'a [u8]> {
        let inode = self.directory.metadata().ok()?.ino();
        let name = self.application.unwrap_or_default().as_bytes();
        let size = 13usize.checked_add(name.len())?;
        let mut frame = storage.get_mut(..size)?;
        frame.write_all(&[0x33]).ok()?;
        frame.write_all(&self.pid.to_be_bytes()).ok()?;
        frame.write_all(&inode.to_be_bytes()).ok()?;
        frame.write_all(name).ok()?;
        storage.get(..size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_socket_peer_reaches_the_wire_with_its_original_identity() {
        let (stream, _other) = UnixStream::pair().unwrap();
        let mut frame = [0; REQUEST_BYTES];
        let bytes = {
            let target = Target::from_peer(&stream, Some("demo"))
                .unwrap()
                .duplicate()
                .unwrap();
            let mut short = [0xff; 16];
            assert!(target.request(&mut short).is_none());
            assert_eq!(short, [0xff; 16]);
            target.request(&mut frame).unwrap()
        };
        let inode = File::open("/proc/self").unwrap().metadata().unwrap().ino();
        assert_eq!(
            bytes,
            [
                &[0x33][..],
                &std::process::id().to_be_bytes(),
                &inode.to_be_bytes(),
                b"demo"
            ]
            .concat()
        );
    }
}
