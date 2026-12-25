//! Which account opened a connection that arrived over loopback, from the
//! kernel's socket table (DESIGN.md section 4, "Listener").

use std::fs::File;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

const TABLE: &str = "/proc/net/tcp";
const ESTABLISHED: &[u8] = b"01";
/// Many of the table's fixed-width lines.
const CHUNK: usize = 4096;

type End = (Ipv4Addr, u16);

/// The uid of the socket at `peer` whose other end is `local`, or nothing when
/// the kernel shows no such IPv4 connection.
pub fn account(peer: SocketAddr, local: SocketAddr) -> Option<u32> {
    find(File::open(TABLE).ok()?, end(peer)?, end(local)?)
}

fn end(address: SocketAddr) -> Option<End> {
    match address.ip().to_canonical() {
        IpAddr::V4(ip) => Some((ip, address.port())),
        IpAddr::V6(_) => None,
    }
}

fn find(mut table: impl Read, peer: End, local: End) -> Option<u32> {
    let mut chunk = [0u8; CHUNK];
    let mut held = 0usize;
    loop {
        // A line longer than the chunk leaves no room, and so reads as the end.
        let read = table.read(chunk.get_mut(held..)?).ok()?;
        if read == 0 {
            return None;
        }
        let filled = held.saturating_add(read);
        let mut rest = chunk.get(..filled)?;
        while let Some(newline) = rest.iter().position(|byte| *byte == b'\n') {
            let (line, after) = rest.split_at_checked(newline.saturating_add(1))?;
            if let Some(uid) = owner(line, peer, local) {
                return Some(uid);
            }
            rest = after;
        }
        held = rest.len();
        chunk.copy_within(filled.saturating_sub(held)..filled, 0);
    }
}

/// A row's uid when it is the wanted socket. Only an established one has an
/// owner: the kernel prints 0 for a socket its process has closed.
fn owner(line: &[u8], peer: End, local: End) -> Option<u32> {
    let mut fields = line
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty())
        .skip(1);
    if parse_end(fields.next()?)? != peer
        || parse_end(fields.next()?)? != local
        || fields.next()? != ESTABLISHED
    {
        return None;
    }
    std::str::from_utf8(fields.nth(3)?).ok()?.parse().ok()
}

/// `0100007F:0016`: the address as the host reads its four network-order bytes.
fn parse_end(field: &[u8]) -> Option<End> {
    let (ip, port) = std::str::from_utf8(field).ok()?.split_once(':')?;
    let ip = u32::from_str_radix(ip, 16).ok()?;
    Some((
        Ipv4Addr::from(ip.to_ne_bytes()),
        u16::from_str_radix(port, 16).ok()?,
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::os::unix::fs::MetadataExt;

    const PEER: End = (Ipv4Addr::LOCALHOST, 0xc001);
    const LOCAL: End = (Ipv4Addr::LOCALHOST, 22);

    fn row(from: End, to: End, state: &str, uid: u32) -> String {
        let hex = |(ip, port): End| format!("{:08X}:{port:04X}", u32::from_ne_bytes(ip.octets()));
        format!(
            "{:<149}\n",
            format!(
                "   0: {} {} {state} 00000000:00000000 00:00000000 00000000 {uid:5}        0 77 1",
                hex(from),
                hex(to)
            )
        )
    }

    /// Hands out a few bytes at a time, so lines cross reads.
    struct Dribble<'a>(&'a [u8]);

    impl Read for Dribble<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let count = buffer.len().min(self.0.len()).min(7);
            let (now, later) = self.0.split_at(count);
            buffer.get_mut(..count).unwrap().copy_from_slice(now);
            self.0 = later;
            Ok(count)
        }
    }

    #[test]
    fn only_the_peers_own_established_socket_names_the_account() {
        let header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when\n";
        let others = [
            row(LOCAL, PEER, "01", 0),
            row(PEER, (Ipv4Addr::LOCALHOST, 80), "01", 5),
            row((Ipv4Addr::new(127, 0, 0, 2), PEER.1), LOCAL, "01", 6),
            row(PEER, LOCAL, "06", 0),
        ]
        .concat();
        let table = format!("{header}{others}{}", row(PEER, LOCAL, "01", 65537));
        assert_eq!(find(table.as_bytes(), PEER, LOCAL), Some(65537));
        assert_eq!(find(Dribble(table.as_bytes()), PEER, LOCAL), Some(65537));
        let without = format!("{header}{others}");
        assert_eq!(find(without.as_bytes(), PEER, LOCAL), None);
        assert_eq!(find([b'x'; 2 * CHUNK].as_slice(), PEER, LOCAL), None);
    }

    #[test]
    fn a_real_loopback_connection_is_this_processs() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, peer) = listener.accept().unwrap();
        let expected = std::fs::metadata("/proc/self").unwrap().uid();
        assert_eq!(account(peer, server.local_addr().unwrap()), Some(expected));
    }
}
