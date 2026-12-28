//! What DNS says about the server and its domains.
use crate::{
    clock::RuntimeClock,
    dns_transport::PACKET_BYTES,
    machine::Machine,
    ports::{Clock, Deadline, Error},
    spf::{Dns, DnsError, Query, Record},
    spf_dns::Resolver,
};
use std::{net::IpAddr, time::Duration};
use td_crypto::SystemEntropy;

/// Where the mail of a domain goes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mx {
    Here,
    /// To another server, or to another one as well.
    Elsewhere,
    None,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Records {
    /// The addresses of the server's name.
    pub addresses: Vec<IpAddr>,
    pub domains: Vec<Mx>,
}

/// Ask the machine's DNS servers, for at most `time` in all.
pub fn records(
    machine: &Machine,
    host: &str,
    domains: &[String],
    time: Duration,
) -> Result<Records, Error> {
    let clock = RuntimeClock::new();
    let time = u64::try_from(time.as_millis()).map_err(|_| Error::Invalid)?;
    let end = Deadline::after(clock.monotonic()?, time)?;
    let mut entropy = SystemEntropy::try_new()?;
    let mut packet = [0; PACKET_BYTES];
    let admission = td_alloc::Alloc::new(1 << 20);
    let mut dns = Resolver::new(
        &admission,
        &machine.resolvers,
        &clock,
        end,
        &mut entropy,
        &mut packet,
    )?;
    let mut ask = |name: &str, kind| match dns.lookup(name, kind) {
        Ok(found) => Ok(found.unwrap_or_default()),
        Err(DnsError::Temporary | DnsError::Unavailable) => Err(Error::Dns),
        Err(DnsError::Permanent) => Err(Error::Invalid),
    };
    let mut addresses = Vec::new();
    for record in ask(host, Query::A)? {
        if let Record::Address(address) = record {
            td_alloc::push_in(&admission, &mut addresses, address).map_err(|_| Error::Capacity)?;
        }
    }
    let mut found = Vec::new();
    for domain in domains {
        let servers = ask(domain, Query::Mx)?;
        let own = |record: &Record| {
            matches!(record, Record::Name(name)
                if name.trim_end_matches('.').eq_ignore_ascii_case(host))
        };
        let mx = match servers.as_slice() {
            [] => Mx::None,
            servers if servers.iter().all(own) => Mx::Here,
            _ => Mx::Elsewhere,
        };
        td_alloc::push_in(&admission, &mut found, mx).map_err(|_| Error::Capacity)?;
    }
    Ok(Records {
        addresses,
        domains: found,
    })
}
