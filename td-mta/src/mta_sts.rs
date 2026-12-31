//! The MTA-STS policy that a domain announces to the servers that send to it
//! (RFC 8461; SCHEMA.md, "Domains and mail exchangers").
use crate::{
    config::{endpoint::Origin, graph, policy::Mode},
    ports::Error,
};
use td_alloc::{format_in, push_in, string_in, write_fmt_in, Budget};
use td_crypto::{Crypto, Digest, Provider};

/// Where a server that sends looks for a policy.
pub const PATH: &str = "/.well-known/mta-sts.txt";
/// What the name of the host begins with that serves a domain's policy.
pub const HOST: &str = "mta-sts.";

pub struct Policy {
    pub domain: String,
    pub mode: Mode,
    /// What the server answers.
    pub body: String,
    /// Names this body in DNS, and no other.
    pub id: String,
    origin: String,
}

impl Policy {
    pub fn new(
        budget: &Budget,
        domain: &str,
        mode: Mode,
        mx: &str,
        max_age_seconds: u32,
    ) -> Result<Self, Error> {
        let body = format_in(
            budget,
            format_args!(
                "version: STSv1\nmode: {}\nmx: {mx}\nmax_age: {max_age_seconds}\n",
                mode.name()
            ),
        )
        .map_err(|_| Error::Capacity)?;
        let mut hash = Provider.sha256()?;
        hash.update(body.as_bytes())?;
        let mut id = String::new();
        for byte in hash.finish()?.iter().take(16) {
            write_fmt_in(budget, &mut id, format_args!("{byte:02x}"))
                .map_err(|_| Error::Capacity)?;
        }
        Ok(Self {
            domain: string_in(budget, domain).map_err(|_| Error::Capacity)?,
            mode,
            body,
            id,
            origin: format_in(budget, format_args!("https://{HOST}{domain}"))
                .map_err(|_| Error::Capacity)?,
        })
    }

    /// Where the policy is served.
    pub fn origin(&self) -> Option<Origin<'_>> {
        Origin::parse_jmap(&self.origin).ok()
    }
}

/// The policies that a configuration announces.
pub fn policies(budget: &Budget, view: graph::View<'_, '_>) -> Result<Vec<Policy>, Error> {
    let domains = view.domains().map_err(|_| Error::Corrupt)?;
    let mut policies = Vec::new();
    for index in 0..domains.len() {
        let domain = domains.domain(index).map_err(|_| Error::Corrupt)?;
        let domain = domain.ok_or(Error::Corrupt)?;
        if domain.mode != Mode::Off {
            let (mx, age) = (domain.mx_host, domain.max_age_seconds);
            let policy = Policy::new(budget, domain.name, domain.mode, mx, age)?;
            push_in(budget, &mut policies, policy).map_err(|_| Error::Capacity)?;
        }
    }
    Ok(policies)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn policy(mode: Mode, mx: &str, age: u32) -> Policy {
        let budget = Budget::new(1 << 20).unwrap();
        Policy::new(&budget, "example.test", mode, mx, age).unwrap()
    }

    #[test]
    fn a_policy_has_the_bytes_and_the_id_that_the_document_gives() {
        let one = policy(Mode::Testing, "mx.example.test", 86400);
        assert_eq!(
            one.body,
            "version: STSv1\nmode: testing\nmx: mx.example.test\nmax_age: 86400\n"
        );
        assert_eq!(one.id, "6119af465d45f083c78a1115cd0f3a13");
        assert_eq!(one.origin().unwrap().host(), "mta-sts.example.test");
        assert_eq!(one.origin().unwrap().port(), 443);
    }

    #[test]
    fn the_id_changes_exactly_when_the_policy_does() {
        let id = |mode, mx, age| policy(mode, mx, age).id;
        let one = id(Mode::Testing, "mx.example.test", 86400);
        assert_eq!(one, id(Mode::Testing, "mx.example.test", 86400));
        for other in [
            id(Mode::Enforce, "mx.example.test", 86400),
            id(Mode::None, "mx.example.test", 86400),
            id(Mode::Testing, "mail.example.test", 86400),
            id(Mode::Testing, "mx.example.test", 86401),
        ] {
            assert_ne!(one, other);
            assert!(other.len() == 32 && other.bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }
}
