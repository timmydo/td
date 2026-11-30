//! Two loopback aliases inside the disposable x86-64 Linux peer only.
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("the metadata peer requires x86-64 Linux");

use std::{io, net::UdpSocket, os::fd::AsRawFd};

pub(super) fn configure(azure: bool) -> io::Result<()> {
    let socket = UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    alias(&socket, *b"lo:imds\0", [169, 254, 169, 254])?;
    if azure {
        alias(&socket, *b"lo:wire\0", [168, 63, 129, 16])?;
    }
    Ok(())
}

// Linux x86-64 struct ifreq: IFNAMSIZ bytes followed by a 24-byte union.
// sockaddr_in starts with the native AF_INET, port zero, then the IPv4 octets.
#[allow(unsafe_code)]
fn alias(socket: &UdpSocket, name: [u8; 8], ip: [u8; 4]) -> io::Result<()> {
    unsafe extern "C" {
        fn ioctl(fd: i32, request: usize, ...) -> i32;
    }
    #[repr(C, align(8))]
    struct Ifreq {
        name: [u8; 16],
        family: u16,
        port: u16,
        ip: [u8; 4],
        pad: [u8; 16],
    }
    const {
        assert!(size_of::<Ifreq>() == 40);
    }
    let mut req = Ifreq {
        name: [0; 16],
        family: 2,
        port: 0,
        ip,
        pad: [0; 16],
    };
    if let Some(out) = req.name.first_chunk_mut::<8>() {
        *out = name;
    }
    // SAFETY: the fixed SIOCSIFADDR operation takes one live x86-64 ifreq;
    // its socket and all storage stay owned across the synchronous call.
    if unsafe { ioctl(socket.as_raw_fd(), 0x8916, &raw mut req) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
