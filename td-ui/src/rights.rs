//! Descriptors a peer sends beside a Unix stream's bytes, received for a
//! program with no raw boundary of its own: the transport's one receive
//! (UNSAFE.md's td-ui record) behind a safe, bounded call, every
//! descriptor adopted before any refusal and handed out as a `File` the
//! caller owns. td-web takes the files the person chose in td-portal's
//! file chooser this way (td-web/DESIGN.md, "Form controls").

use crate::sys;
use std::fs::File;
use std::io;
use std::os::unix::net::UnixStream;

/// The most descriptors one receive hands out; more are all closed and
/// the receive refused.
pub const MAX_RIGHTS: usize = 4;

/// Reads at most `bytes.len()` bytes from `stream` into `bytes`, and
/// hands each descriptor that came with them to `rights` as its own
/// `File`, in the order sent: how many bytes came. Zero bytes is the
/// stream's end. A receive carrying more than `MAX_RIGHTS` descriptors,
/// truncated or malformed ancillary data, or any ancillary kind but
/// `SCM_RIGHTS` is refused, every descriptor delivered with it closed
/// and none handed out; the bytes it brought are lost with them, so a
/// refusal ends the stream for its caller, which can no longer tell where
/// a message begins. Every descriptor is opened close-on-exec.
pub fn receive(
    stream: &UnixStream,
    bytes: &mut [u8],
    rights: &mut dyn FnMut(File),
) -> io::Result<usize> {
    let (count, fds) = sys::receive(stream, bytes).map_err(|error| match error.kind() {
        // The transport's own refusals name Wayland: said for any stream.
        io::ErrorKind::Other => io::Error::other("a receive's ancillary data was refused"),
        _ => error,
    })?;
    if fds.len() > MAX_RIGHTS {
        return Err(io::Error::other("more descriptors than one receive takes"));
    }
    for fd in fds {
        rights(File::from(fd));
    }
    Ok(count)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::OwnedFd;

    /// A descriptor sent beside bytes arrives with them as a file that
    /// reads what the sender's end is given; bytes alone bring none; the
    /// stream's end is zero bytes.
    #[test]
    fn a_descriptor_arrives_as_a_file_beside_its_bytes() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        let (mut writer, shared) = UnixStream::pair().unwrap();
        let shared = File::from(OwnedFd::from(shared));
        sys::send_file(&sender, b"frame", &shared).unwrap();
        drop(shared);
        let mut bytes = [0u8; 16];
        let mut files = Vec::new();
        let count = receive(&receiver, &mut bytes, &mut |file| files.push(file)).unwrap();
        assert_eq!(&bytes[..count], b"frame");
        assert_eq!(files.len(), 1);
        writer.write_all(b"chosen").unwrap();
        drop(writer);
        let mut read = String::new();
        files[0].read_to_string(&mut read).unwrap();
        assert_eq!(read, "chosen");
        (&sender).write_all(b"plain").unwrap();
        let mut more = 0;
        let count = receive(&receiver, &mut bytes, &mut |_| more += 1).unwrap();
        assert_eq!((&bytes[..count], more), (&b"plain"[..], 0));
        drop(sender);
        let end = receive(&receiver, &mut bytes, &mut |_| more += 1).unwrap();
        assert_eq!((end, more), (0, 0), "the end");
    }
}
