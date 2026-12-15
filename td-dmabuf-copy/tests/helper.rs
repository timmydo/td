//! The built helper, run as the compositor runs it: its standard input a
//! socket. These reach the confined loop through the paths that need no
//! descriptor — a record that carries none is refused, and the
//! compositor's end closing ends the helper cleanly — so a filter that
//! killed the helper for its own loop's calls reds them. The copy itself
//! needs a dma-buf, which the td-vmm boot check supplies.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::Duration;

const REQUEST_BYTES: usize = 24 + 16 * 16;

#[test]
fn the_confined_helper_refuses_a_bare_record_and_ends_with_its_socket() {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_td-dmabuf-copy"))
        .env_clear()
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut ours = ours;
    ours.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut record = [0u8; REQUEST_BYTES];
    record[..4].copy_from_slice(&0x7464_6331u32.to_le_bytes());
    ours.write_all(&record).unwrap();
    let mut reply = [0u8; 1];
    ours.read_exact(&mut reply).unwrap();
    assert_eq!(reply, [1], "refused as a request");
    drop(ours);
    let status = child.wait().unwrap();
    assert!(status.success(), "{status:?}");
}
