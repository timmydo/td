//! What a configuration takes from the machine and not from its operator:
//! the server's name, how it gets its certificate, the ports it listens on
//! and the DNS servers it asks (SERVER.md, "Configuration").
use crate::{
    acme::order::Settings,
    config::{
        endpoint::Origin,
        outbound::{resolver_address, MAX_RESOLVERS},
        values,
    },
    mta_sts,
    ports::Error,
};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use td_alloc::{format_in, format_into, push_in, string_in, write_fmt_in, Budget};

/// Where the two listening services listen.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Listening {
    pub smtp: SocketAddr,
    pub https: SocketAddr,
}
impl Default for Listening {
    fn default() -> Self {
        let every = |port| SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
        Self {
            smtp: every(25),
            https: every(443),
        }
    }
}

/// A string of the configuration: without its quotes, and with the
/// characters escaped that would end it.
struct Quoted<'a>(&'a str);
impl std::fmt::Display for Quoted<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use std::fmt::Write;
        for character in self.0.chars() {
            if matches!(character, '"' | '\\') {
                out.write_char('\\')?;
            }
            out.write_char(character)?;
        }
        Ok(())
    }
}

pub struct Machine {
    /// Names the certificate that these settings ask for, so that another
    /// name or authority gets another one.
    pub certificate: String,
    pub acme: Settings,
    /// The DNS servers.
    pub resolvers: Vec<SocketAddr>,
    text: String,
}

/// A certificate for one host of its own, and what it is asked for.
pub struct Asked {
    pub certificate: String,
    pub acme: Settings,
}

impl Asked {
    /// Ask for `host` whom these settings ask, and in the same name.
    pub fn new(budget: &Budget, settings: &Settings, host: &str) -> Result<Self, Error> {
        let own = |text| string_in(budget, text).map_err(|_| Error::Capacity);
        let mut host = own(host)?;
        host.make_ascii_lowercase();
        let mut names = Vec::new();
        push_in(budget, &mut names, host).map_err(|_| Error::Capacity)?;
        let acme = Settings {
            directory: own(&settings.directory)?,
            contact: own(&settings.contact)?,
            names,
        };
        Ok(Self {
            certificate: certificate(budget, &acme)?,
            acme,
        })
    }
}

/// The name in the store of the certificate that these settings ask for.
fn certificate(budget: &Budget, acme: &Settings) -> Result<String, Error> {
    let identity = acme.identity().map_err(|_| Error::Invalid)?;
    let mut name = string_in(budget, "c").map_err(|_| Error::Capacity)?;
    for byte in identity.iter().take(16) {
        write_fmt_in(budget, &mut name, format_args!("{byte:02x}")).map_err(|_| Error::Capacity)?;
    }
    Ok(name)
}

impl Machine {
    /// `line` holds the host name, the contact address and the directory
    /// URL of the certificate authority. `resolvers` is a resolv.conf.
    pub fn new(
        budget: &Budget,
        line: &str,
        resolvers: &str,
        listening: Listening,
    ) -> Result<Self, Error> {
        let mut words = line.split_ascii_whitespace();
        let (Some(host), Some(contact), Some(directory), None) =
            (words.next(), words.next(), words.next(), words.next())
        else {
            return Err(Error::Invalid);
        };
        values::certificate_name(host).map_err(|_| Error::Invalid)?;
        let own = |text| string_in(budget, text).map_err(|_| Error::Capacity);
        let mut names = Vec::new();
        push_in(budget, &mut names, own(host)?).map_err(|_| Error::Capacity)?;
        let acme = Settings {
            directory: own(directory)?,
            contact: own(contact)?,
            names,
        };
        let certificate = certificate(budget, &acme)?;
        let mut text = String::new();
        let write = |text: &mut String, part: std::fmt::Arguments<'_>| {
            write_fmt_in(budget, text, part).map_err(|_| Error::Capacity)
        };
        let mut add = |part: std::fmt::Arguments<'_>| write(&mut text, part);
        let Listening { smtp, https } = listening;
        let (directory, contact) = (Quoted(directory), Quoted(contact));
        add(format_args!(
            "[acme]\ndirectory = \"{directory}\"\ncontact = \"{contact}\"\n\
             terms_accepted = true\n[certificate \"{certificate}\"]\nmode = \"acme\"\n\
             [listener \"http01\"]\nkind = \"http01\"\nbind = \"0.0.0.0:80\"\n\
             [listener \"smtp\"]\nkind = \"direct_smtp\"\nbind = \"{smtp}\"\n\
             session_limit = 32\nper_peer_limit = 6\n\
             server_name = \"{host}\"\ncertificate = \"{certificate}\"\n\
             [listener \"https\"]\nkind = \"https\"\nbind = \"{https}\"\n\
             certificate = \"{certificate}\"\n"
        ))?;
        let mut servers = [None; MAX_RESOLVERS];
        for server in resolvers.lines().filter_map(nameserver) {
            if servers.contains(&Some(server)) {
                continue;
            }
            let free = servers
                .iter_mut()
                .enumerate()
                .find(|(_, old)| old.is_none());
            let Some((index, free)) = free else { break };
            *free = Some(server);
            add(format_args!(
                "[resolver \"dns{index}\"]\naddress = \"{server}\"\n"
            ))?;
        }
        if servers == [None; MAX_RESOLVERS] {
            return Err(Error::NotFound);
        }
        let mut resolvers = Vec::new();
        for server in servers.into_iter().flatten() {
            push_in(budget, &mut resolvers, server).map_err(|_| Error::Capacity)?;
        }
        // Last, since the accounts complete it.
        add(format_args!(
            "[server]\nhostname = \"{host}\"\njmap_origin = \"https://{host}"
        ))?;
        if https.port() != 443 {
            add(format_args!(":{}", https.port()))?;
        }
        add(format_args!("\"\n"))?;
        Ok(Self {
            certificate,
            acme,
            resolvers,
            text,
        })
    }

    /// The certificate for the host that serves the policy of `domain`. It is
    /// one of its own, so that a name that DNS does not have here stops no
    /// other. A host that no client could ask for is invalid.
    pub fn policy(&self, budget: &Budget, domain: &str) -> Result<Asked, Error> {
        let url = format_in(budget, format_args!("https://{}{domain}", mta_sts::HOST));
        let url = url.map_err(|_| Error::Capacity)?;
        let origin = Origin::parse_jmap(&url).map_err(|_| Error::Invalid)?;
        Asked::new(budget, &self.acme, origin.host())
    }

    /// The part of a configuration that this is.
    pub fn text(&self) -> &str {
        &self.text
    }
}

/// The server a line names, which may have a port other than 53. None if a
/// configuration cannot name it.
fn nameserver(line: &str) -> Option<SocketAddr> {
    let mut words = line.split_ascii_whitespace();
    if words.next() != Some("nameserver") {
        return None;
    }
    let word = words.next()?;
    let usual = word.parse().map(|server| SocketAddr::new(server, 53));
    let server: SocketAddr = usual.or_else(|_| word.parse()).ok()?;
    let mut text = [0; 64];
    resolver_address(format_into(&mut text, format_args!("{server}")).ok()?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const LINE: &str = "mail.example.test me@example.test https://ca.example.test/directory\n";

    fn machine(line: &str, resolvers: &str) -> Result<Machine, Error> {
        let budget = Budget::new(1 << 20).unwrap();
        Machine::new(&budget, line, resolvers, Listening::default())
    }

    #[test]
    fn a_certificate_is_named_after_what_it_is_asked_for() {
        let resolvers = "nameserver 192.0.2.1\n";
        let name = |line: &str| machine(line, resolvers).unwrap().certificate;
        assert_eq!(name(LINE), name(LINE.trim()));
        assert_ne!(name(LINE), name(&LINE.replace("mail.", "mx.")));
        assert_ne!(name(LINE), name(&LINE.replace("ca.", "staging.")));
        for line in [
            "",
            "mail.example.test me@example.test",
            "mail.example.test me@example.test http://ca.example.test/directory",
            "mail_example me@example.test https://ca.example.test/directory",
            "mail.example.test me https://ca.example.test/directory",
            &format!("{} more", LINE.trim()),
        ] {
            assert!(machine(line, resolvers).is_err(), "{line}");
        }
    }

    #[test]
    fn a_policy_host_has_a_certificate_of_its_own() {
        let budget = Budget::new(1 << 20).unwrap();
        let machine = machine(LINE, "nameserver 192.0.2.1\n").unwrap();
        let own = |domain| machine.policy(&budget, domain).unwrap();
        let one = own("Example.test");
        assert_eq!(one.acme.names, ["mta-sts.example.test"]);
        assert_eq!(one.certificate, own("example.test").certificate);
        assert_ne!(one.certificate, machine.certificate);
        assert_ne!(one.certificate, own("other.test").certificate);
        let again = Asked::new(&budget, &machine.acme, "mail.example.test").unwrap();
        assert_eq!(again.certificate, machine.certificate);
        // What the server would not answer for gets no certificate either.
        let long = format!("{}.test", ["a"; 116].join("."));
        assert_eq!(long.len(), 236);
        for domain in ["example.0x1f", &long] {
            assert_eq!(values::dns_name(domain), Ok(()));
            let refused = machine
                .policy(&budget, domain)
                .map(|asked| asked.acme.names);
            assert_eq!(refused, Err(Error::Invalid), "{domain}");
        }
    }

    #[test]
    fn the_machines_dns_servers_are_asked_once_each() {
        let count = |resolvers: &str| {
            let machine = machine(LINE, resolvers).unwrap();
            machine.text().matches("[resolver ").count()
        };
        assert_eq!(count("search test\nnameserver 192.0.2.1 # first\n"), 1);
        assert_eq!(count("nameserver 192.0.2.1\nnameserver 192.0.2.1\n"), 1);
        assert_eq!(count("nameserver 192.0.2.1\nnameserver 192.0.2.1:54\n"), 2);
        let many: String = (1..9)
            .map(|n| format!("nameserver 2001:db8::{n}\n"))
            .collect();
        assert_eq!(count(&many), MAX_RESOLVERS);
        for unusable in [
            "# nameserver 192.0.2.1",
            "nameserver",
            "nameserver dns.example.test",
            "nameserver fe80::1%eth0",
            "nameserver 192.0.2.1:0",
            "nameserver [fe80::1%2]:53",
            "nameserver 0.0.0.0",
            "nameserver 255.255.255.255",
            "nameserver ff02::fb",
            "nameserver ::192.0.2.1",
            "nameserver ::ffff:192.0.2.1",
            "nameserver [::ffff:192.0.2.1]:53",
        ] {
            let none = machine(LINE, unusable).err();
            assert_eq!(none, Some(Error::NotFound), "{unusable}");
            assert_eq!(count(&format!("{unusable}\nnameserver 192.0.2.1\n")), 1);
        }
    }
}
