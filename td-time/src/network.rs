//! DNS, socket and monotonic clock adapter for the query child.
use std::fs::File;
use std::io::Read;
use std::net::{ToSocketAddrs, UdpSocket};
use std::time::Instant;
use td_time::ntp::{agreement, request, response, Sample, MAX_RTT};

const SERVERS: &[&str] = &["time.cloudflare.com", "time.nist.gov"];

fn sample(server: &str, origin: Instant) -> Result<Sample, String> {
    // The caller runs this DNS/network-only operation in a deadline-owned
    // child; std's synchronous resolver itself offers no timeout API.
    let addresses = (server, 123)
        .to_socket_addrs()
        .map_err(|error| format!("resolve {server}: {error}"))?;
    let mut addresses: Vec<_> = addresses.take(16).collect();
    let selected: Vec<_> = match (
        addresses.iter().find(|address| address.is_ipv4()),
        addresses.iter().find(|address| address.is_ipv6()),
    ) {
        (Some(v4), Some(v6)) => vec![*v4, *v6],
        _ => addresses.drain(..).take(2).collect(),
    };
    let mut last = "no NTP address".to_owned();
    for address in selected {
        let attempt = || -> Result<Sample, String> {
            let socket = UdpSocket::bind(if address.is_ipv4() {
                "0.0.0.0:0"
            } else {
                "[::]:0"
            })
            .map_err(|error| error.to_string())?;
            socket.connect(address).map_err(|error| error.to_string())?;
            socket
                .set_read_timeout(Some(MAX_RTT))
                .map_err(|error| error.to_string())?;
            socket
                .set_write_timeout(Some(MAX_RTT))
                .map_err(|error| error.to_string())?;
            let mut nonce = [0; 8];
            File::open("/dev/urandom")
                .and_then(|mut file| file.read_exact(&mut nonce))
                .map_err(|error| error.to_string())?;
            let request = request(&nonce)?;
            let started = Instant::now();
            if socket.send(&request).map_err(|error| error.to_string())? != request.len() {
                return Err("short NTP send".into());
            }
            let mut packet = [0; 49];
            let size = socket
                .recv(&mut packet)
                .map_err(|error| error.to_string())?;
            let received = Instant::now();
            let utc_millis = response(
                packet.get(..size).ok_or("NTP receive size")?,
                &nonce,
                received.duration_since(started),
            )?;
            Ok(Sample {
                utc_millis,
                received: received
                    .checked_duration_since(origin)
                    .ok_or("sample is in the future")?,
                peer: address.ip(),
            })
        };
        match attempt() {
            Ok(value) => return Ok(value),
            Err(error) => last = error,
        }
    }
    Err(format!("{server}: {last}"))
}

pub(crate) fn query() -> Result<u64, String> {
    let origin = Instant::now();
    let first = sample(SERVERS.first().ok_or("missing first time source")?, origin)?;
    let second = sample(SERVERS.get(1).ok_or("missing second time source")?, origin)?;
    agreement(&first, &second, origin.elapsed()).map_err(Into::into)
}
