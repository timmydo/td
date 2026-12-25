//! The listening process: root, holds no key material past its start-up check,
//! parses no SSH, and caps how many unauthenticated connections exist at once.

use super::account::SingleUser;
use super::config::ServerConfig;
use super::keys;
use super::log;
use super::owner;
use crate::sys;
use std::collections::HashMap;
use std::io::Read;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_UNAUTHENTICATED: u32 = 64;
const MAX_UNAUTHENTICATED_PER_SOURCE: u32 = 8;
const ACCEPT_ERROR_PAUSE: Duration = Duration::from_millis(100);

const V6_HOST_BITS: u32 = 64;

/// What the per-source cap counts by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Source {
    /// One IPv4 address, however it arrived, or one IPv6 /64, which is what a
    /// single site is routinely handed.
    Address(IpAddr),
    /// The local account that connected over loopback, whichever loopback
    /// address it used; those the kernel names no owner for share one.
    Account(Option<u32>),
}

impl Source {
    fn of(peer: SocketAddr, account: impl FnOnce() -> Option<u32>) -> Self {
        match peer.ip().to_canonical() {
            ip if ip.is_loopback() => Self::Account(account()),
            IpAddr::V6(v6) => Self::Address(IpAddr::V6(Ipv6Addr::from(
                (u128::from(v6) >> V6_HOST_BITS) << V6_HOST_BITS,
            ))),
            v4 => Self::Address(v4),
        }
    }

    fn accepted(socket: &TcpStream, peer: SocketAddr) -> Self {
        Self::of(peer, || owner::account(peer, socket.local_addr().ok()?))
    }
}

/// Admits a new connection against both caps, or refuses it. The total is the
/// remote peers' alone: neither they nor another account can use up what a
/// local account, boot health's among them, connects with.
#[derive(Debug, Default)]
struct Admission {
    remote: u32,
    per_source: HashMap<Source, u32>,
}

impl Admission {
    fn try_admit(&mut self, source: Source) -> bool {
        let remote = matches!(source, Source::Address(_));
        let at_source = self.per_source.get(&source).copied().unwrap_or(0);
        if (remote && self.remote >= MAX_UNAUTHENTICATED)
            || at_source >= MAX_UNAUTHENTICATED_PER_SOURCE
        {
            return false;
        }
        self.remote += u32::from(remote);
        self.per_source.insert(source, at_source + 1);
        true
    }

    fn release(&mut self, source: Source) {
        if matches!(source, Source::Address(_)) {
            self.remote = self.remote.saturating_sub(1);
        }
        let remaining = self
            .per_source
            .get(&source)
            .copied()
            .unwrap_or(0)
            .saturating_sub(1);
        if remaining == 0 {
            self.per_source.remove(&source);
        } else {
            self.per_source.insert(source, remaining);
        }
    }
}

pub fn main(config_path: &str, single_user: Option<&SingleUser>) -> i32 {
    match run(config_path, single_user) {
        Ok(()) => 0,
        Err(error) => {
            log::line(format_args!("td-sshd: {error}"));
            1
        }
    }
}

/// `-t`, and the same refusal at start: boot health sees a bad key or policy as
/// the unit failing to become ready.
pub fn validate(
    config_path: &str,
    single_user: Option<&SingleUser>,
) -> crate::error::Result<ServerConfig> {
    let config = read_config(config_path, single_user.is_some())?;
    let admission = td_alloc::Alloc::UNLIMITED;
    keys::load_host_key(&admission, &config.host_key, single_user)?;
    Ok(config)
}

pub fn read_config(config_path: &str, allow_port_zero: bool) -> Result<ServerConfig, String> {
    let text =
        std::fs::read_to_string(config_path).map_err(|error| format!("{config_path}: {error}"))?;
    ServerConfig::parse(&text, allow_port_zero).map_err(|error| format!("{config_path}: {error}"))
}

fn run(config_path: &str, single_user: Option<&SingleUser>) -> crate::error::Result<()> {
    // Every stage and account process inherits this; td-svc promises no umask.
    sys::raise_umask_floor().map_err(|error| format!("umask: {error}"))?;
    let config = validate(config_path, single_user)?;
    let listener = TcpListener::bind(SocketAddr::new(config.listen, config.port))
        .map_err(|error| format!("bind {}:{}: {error}", config.listen, config.port))?;
    let bound = listener
        .local_addr()
        .map_err(|error| format!("local address: {error}"))?;
    if config.port == 0 {
        log::line(format_args!("td-sshd: listening on port {}", bound.port()));
    } else {
        log::line(format_args!(
            "Server listening on {} port {}.",
            bound.ip(),
            bound.port()
        ));
    }
    let admission = Arc::new(Mutex::new(Admission::default()));
    loop {
        let (socket, peer) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(error) => {
                // Running out of descriptors must not spin or end the service.
                log::line(format_args!("td-sshd: accept: {error}"));
                std::thread::sleep(ACCEPT_ERROR_PAUSE);
                continue;
            }
        };
        let source = Source::accepted(&socket, peer);
        let admitted = admission
            .lock()
            .map(|mut state| state.try_admit(source))
            .unwrap_or(false);
        if !admitted {
            log::line(format_args!(
                "td-sshd: too many unauthenticated connections; dropping {}",
                peer.ip().to_canonical()
            ));
            continue;
        }
        if let Err(error) = spawn_connection(socket, source, config_path, single_user, &admission) {
            log::line(format_args!("td-sshd: spawning a connection: {error}"));
            if let Ok(mut state) = admission.lock() {
                state.release(source);
            }
        }
    }
}

fn spawn_connection(
    socket: TcpStream,
    source: Source,
    config_path: &str,
    single_user: Option<&SingleUser>,
    admission: &Arc<Mutex<Admission>>,
) -> std::io::Result<()> {
    let _ = socket.set_nodelay(true);
    let (child_sender, child_receiver) = std::sync::mpsc::channel::<Child>();
    let admission = admission.clone();
    // The watcher exists first: failing to start one costs this connection, here
    // and with no process abandoned, and the caller releases its slot.
    std::thread::Builder::new().spawn(move || {
        let Ok(mut child) = child_receiver.recv() else {
            return;
        };
        // A byte means authenticated, EOF means the monitor ended. Both stop this
        // connection counting. The status pipe is closed by the monitor's exec.
        if let Some(mut status) = child.stdout.take() {
            let mut byte = [0u8; 1];
            let _ = status.read(&mut byte);
        }
        if let Ok(mut state) = admission.lock() {
            state.release(source);
        }
        let _ = child.wait();
    })?;
    let mut command = Command::new("/proc/self/exe");
    command.arg("--connection").arg("-f").arg(config_path);
    if let Some(single) = single_user {
        command
            .arg("--single-user")
            .arg(&single.name)
            .env("HOME", &single.home)
            .env("SHELL", &single.shell);
    }
    let child = command
        .stdin(Stdio::from(OwnedFd::from(socket)))
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    // The watcher outlives this send unless the process is ending anyway.
    let _ = child_sender.send(child);
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// A remote peer's source; one over loopback has no owner here.
    fn from(address: &str) -> Source {
        Source::of(SocketAddr::new(address.parse().unwrap(), 40000), || None)
    }

    fn local(address: &str, uid: u32) -> Source {
        Source::of(SocketAddr::new(address.parse().unwrap(), 40000), || {
            Some(uid)
        })
    }

    /// Eight connections from each of eight addresses: every remote slot.
    fn flooded() -> Admission {
        let mut admission = Admission::default();
        for host in 1..=MAX_UNAUTHENTICATED / MAX_UNAUTHENTICATED_PER_SOURCE {
            for _ in 0..MAX_UNAUTHENTICATED_PER_SOURCE {
                assert!(admission.try_admit(from(&format!("203.0.113.{host}"))));
            }
        }
        assert!(!admission.try_admit(from("198.51.100.1")));
        admission
    }

    #[test]
    fn remote_peers_holding_every_slot_leave_loopback_its_own() {
        let mut admission = flooded();
        for uid in [0, 1000] {
            for _ in 0..MAX_UNAUTHENTICATED_PER_SOURCE {
                assert!(admission.try_admit(local("127.0.0.1", uid)));
            }
            assert!(!admission.try_admit(local("127.0.0.1", uid)));
        }
        // Loopback coming and going neither takes nor frees a remote slot.
        admission.release(local("127.0.0.1", 0));
        assert!(!admission.try_admit(from("198.51.100.1")));
        admission.release(from("203.0.113.1"));
        assert!(admission.try_admit(from("198.51.100.1")));
        assert!(!admission.try_admit(from("198.51.100.1")));
    }

    #[test]
    fn an_account_cannot_use_up_anothers_loopback_allowance() {
        let mut admission = Admission::default();
        // Every loopback address is the same account's, mapped or not.
        for host in 1..=MAX_UNAUTHENTICATED_PER_SOURCE {
            assert!(admission.try_admit(local(&format!("127.0.0.{host}"), 65537)));
        }
        for address in ["127.0.0.99", "::ffff:127.0.0.1", "::1"] {
            assert!(!admission.try_admit(local(address, 65537)), "{address}");
        }
        // Nor can those whose owner the kernel does not name.
        while admission.try_admit(from("127.0.0.1")) {}
        assert!(admission.try_admit(local("127.0.0.1", 1000)));
        assert!(admission.try_admit(from("203.0.113.1")));
    }

    #[test]
    fn admission_caps_per_source_and_total_and_release_reopens() {
        let mut admission = Admission::default();
        let source = from("10.0.0.1");
        for _ in 0..MAX_UNAUTHENTICATED_PER_SOURCE {
            assert!(admission.try_admit(source));
        }
        assert!(!admission.try_admit(source));
        admission.release(source);
        assert!(admission.try_admit(source));

        let mut admission = Admission::default();
        for index in 0..MAX_UNAUTHENTICATED {
            assert!(admission.try_admit(from(&format!("10.0.1.{index}"))));
        }
        assert!(!admission.try_admit(from("9.9.9.9")));
    }

    #[test]
    fn a_mapped_address_counts_as_its_ipv4_source() {
        let mut admission = Admission::default();
        let v4 = from("10.0.0.1");
        let mapped = from("::ffff:10.0.0.1");
        for index in 0..MAX_UNAUTHENTICATED_PER_SOURCE {
            assert!(admission.try_admit(if index % 2 == 0 { v4 } else { mapped }));
        }
        assert!(!admission.try_admit(v4));
        assert!(!admission.try_admit(mapped));
        admission.release(mapped);
        assert!(admission.try_admit(v4));
        // A different IPv4 source is a different source.
        assert!(admission.try_admit(from("10.0.0.2")));
    }

    #[test]
    fn ipv6_counts_by_its_64() {
        let mut admission = Admission::default();
        for host in 1..=MAX_UNAUTHENTICATED_PER_SOURCE {
            let address = format!("2001:db8:0:1::{host:x}");
            assert!(admission.try_admit(from(&address)), "{address}");
        }
        let same = from("2001:db8:0:1:ffff::1");
        assert!(!admission.try_admit(same));
        assert!(admission.try_admit(from("2001:db8:0:2::1")));
        admission.release(same);
        assert!(admission.try_admit(same));
    }

    #[test]
    fn releasing_more_than_was_admitted_does_not_underflow() {
        let mut admission = Admission::default();
        admission.release(from("1.1.1.1"));
        assert!(admission.try_admit(from("1.1.1.1")));
    }
}
