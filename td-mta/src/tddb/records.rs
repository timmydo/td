//! What DNS says about the server and its domains.
use crate::{
    clock::RuntimeClock,
    dns_transport::PACKET_BYTES,
    machine::Machine,
    mta_sts::{Policy, HOST},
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

/// Which policy a domain announces.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Announced {
    This,
    /// Another one, or more than one, which counts as none.
    Another,
    None,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Records {
    /// The addresses of the server's name.
    pub addresses: Vec<IpAddr>,
    pub domains: Vec<Mx>,
    /// The addresses of the host that serves each policy, and what DNS says
    /// of it.
    pub policies: Vec<(Vec<IpAddr>, Announced)>,
}

/// What these records of `_mta-sts.DOMAIN` announce, to who knows the policy
/// `id` (RFC 8461, section 3.1).
fn announced(records: &[Record], id: &str) -> Announced {
    let mut policies = records.iter().filter_map(|record| match record {
        Record::Text(text) => {
            let mut fields = text.split(|byte| *byte == b';').map(<[u8]>::trim_ascii);
            (fields.next() == Some(b"v=STSv1")).then_some(fields)
        }
        _ => None,
    });
    let Some(mut fields) = policies.next() else {
        return Announced::None;
    };
    let this = fields.any(|field| field.strip_prefix(b"id=") == Some(id.as_bytes()));
    if this && policies.next().is_none() {
        Announced::This
    } else {
        Announced::Another
    }
}

/// Ask the machine's DNS servers, for at most `time` in all.
pub fn records(
    machine: &Machine,
    host: &str,
    domains: &[String],
    policies: &[Policy],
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
    let addresses = |records: Vec<Record>| {
        let mut addresses = Vec::new();
        for record in records {
            if let Record::Address(address) = record {
                td_alloc::push_in(&admission, &mut addresses, address)
                    .map_err(|_| Error::Capacity)?;
            }
        }
        Ok::<_, Error>(addresses)
    };
    let own = addresses(ask(host, Query::A)?)?;
    let mut announcing = Vec::new();
    for policy in policies {
        let name = |prefix: &str| {
            td_alloc::format_in(&admission, format_args!("{prefix}{}", policy.domain))
                .map_err(|_| Error::Capacity)
        };
        let there = addresses(ask(&name(HOST)?, Query::A)?)?;
        let says = announced(&ask(&name("_mta-sts.")?, Query::Txt)?, &policy.id);
        td_alloc::push_in(&admission, &mut announcing, (there, says))
            .map_err(|_| Error::Capacity)?;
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
        addresses: own,
        domains: found,
        policies: announcing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_domain_announces_one_policy_by_its_id_or_none() {
        let said = |texts: &[&str]| {
            let records: Vec<_> = texts
                .iter()
                .map(|text| Record::Text(text.as_bytes().to_vec()))
                .collect();
            announced(&records, "ab12")
        };
        for (texts, expected) in [
            (&[][..], Announced::None),
            (&["v=spf1 -all", "v=STSv12; id=ab12;"], Announced::None),
            (&["v=STSv1; id=ab12;"], Announced::This),
            (&["v=spf1 -all", "v=STSv1;id=ab12"], Announced::This),
            (&["v=STSv1; id=ab1;"], Announced::Another),
            (&["v=STSv1; id=ab123;"], Announced::Another),
            (&["v=STSv1"], Announced::Another),
            (
                &["v=STSv1; id=ab12;", "v=STSv1; id=cd;"],
                Announced::Another,
            ),
        ] {
            assert_eq!(said(texts), expected, "{texts:?}");
        }
    }
}
