//! Strict, offline selection of a hosting provider, optional DNS and deployment.
use crate::providers::{cloudflare, gcp};
use core::net::Ipv4Addr;
use td_json::arena::Value;

pub type Result<T> = core::result::Result<T, &'static str>;

pub enum Provider<'a> {
    Gcp(gcp::Settings<'a>),
}

pub struct Profile<'a> {
    pub provider: Provider<'a>,
    pub namespace: &'a str,
    pub environment: &'a str,
    pub dns: Option<cloudflare::Zone<'a>>,
    pub forge: Forge<'a>,
}

pub struct Forge<'a> {
    pub machine: &'a str,
    pub image: &'a str,
    pub disk: u16,
    pub ssh: &'a str,
    pub domain: &'a str,
    pub review: &'a str,
}

pub fn field<'a>(value: Value<'a>, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .ok_or("missing or non-string field")
}

pub fn exact(value: Value<'_>, count: usize) -> Result<()> {
    if value.as_object().map(|o| o.len()) == Some(count) {
        Ok(())
    } else {
        Err("unexpected configuration field")
    }
}

pub fn label(s: &str, max: usize) -> bool {
    s.len() <= max
        && !s.is_empty()
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

pub fn name(s: &str, max: usize) -> bool {
    label(s, max) && s.starts_with(|c: char| c.is_ascii_lowercase())
}

pub(crate) fn dns(s: &str) -> bool {
    // The routing name shares td-http's 243-byte ACME enrollment ceiling.
    s.len() <= 243
        && s.contains('.')
        && s.split('.').all(|part| label(part, 63))
        && s.rsplit('.').next().is_some_and(|s| name(s, 63))
}

fn network(cidr: &str) -> Option<()> {
    let (ip, size) = cidr.split_once('/')?;
    let ip = ip.parse::<Ipv4Addr>().ok()?;
    let bits = size.parse::<u32>().ok()?;
    if !size.bytes().all(|c| c.is_ascii_digit())
        || size.starts_with('0')
        || !(1..=32).contains(&bits)
        || ip.to_bits().trailing_zeros() < 32 - bits
    {
        return None;
    }
    Some(())
}

impl<'a> Profile<'a> {
    pub fn parse(value: Value<'a>) -> Result<Self> {
        let namespace = field(value, "namespace")?;
        let environment = field(value, "environment")?;
        if !name(namespace, 36) || !matches!(environment, "production" | "rehearsal") {
            return Err("invalid namespace or environment");
        }
        let forge = Forge::parse(value.get("forge").ok_or("missing deployment")?, namespace)?;
        let provider = match field(value, "provider")? {
            "gcp" => Provider::Gcp(gcp::Settings::parse(
                value.get("gcp").ok_or("missing gcp settings")?,
            )?),
            _ => return Err("unsupported hosting provider"),
        };
        let dns = value.get("dns").map(cloudflare::Zone::parse).transpose()?;
        exact(value, 5 + usize::from(dns.is_some()))?;
        if environment == "rehearsal" && (dns.is_some() || !forge.domain.ends_with(".invalid")) {
            return Err("rehearsal requires a .invalid domain and no DNS provider");
        }
        Ok(Self {
            provider,
            namespace,
            environment,
            dns,
            forge,
        })
    }

    pub fn disk_gib(&self) -> u16 {
        self.forge.disk
    }
    pub fn name(&self) -> &str {
        self.namespace
    }
    pub fn image(&self) -> &str {
        self.forge.image
    }
    pub fn review(&self) -> &str {
        self.forge.review
    }
}

/// A profile registered while the forge served a public origin.
pub const RETIRED_PUBLIC: &str =
    "the forge has no public origin: remove the field, for a registered context with td-infra context set-review NAME HOST";

impl<'a> Forge<'a> {
    fn parse(value: Value<'a>, namespace: &str) -> Result<Self> {
        if value.get("public").is_some() {
            return Err(RETIRED_PUBLIC);
        }
        exact(value, 6)?;
        let machine = field(value, "machine")?;
        let image = field(value, "image")?;
        let ssh = field(value, "ssh_source")?;
        let domain = field(value, "domain")?;
        let review = field(value, "review")?;
        if !name(machine, 63)
            || !name(image, 63)
            || !image
                .strip_prefix(namespace)
                .is_some_and(|s| s.starts_with('-'))
        {
            return Err("invalid machine or image outside namespace");
        }
        let disk = value
            .get("disk_gib")
            .and_then(|n| n.as_number())
            .and_then(|s| s.parse::<u16>().ok())
            .filter(|n| (10..=2048).contains(n))
            .ok_or("disk_gib must be an integer from 10 to 2048")?;

        network(ssh).ok_or("ssh_source must be an aligned IPv4 CIDR narrower than /0")?;
        if !dns(domain)
            || !dns(review)
            || !review
                .strip_suffix(domain)
                .is_some_and(|p| p.ends_with('.'))
        {
            return Err("review must be a lowercase child of domain");
        }

        Ok(Self {
            machine,
            image,
            disk,
            ssh,
            domain,
            review,
        })
    }
}
