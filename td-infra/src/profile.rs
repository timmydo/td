//! Offline, bounded forge deployment description and provider requests.

use core::net::Ipv4Addr;
use td_json::arena::Value;
pub mod provider;

pub type Result<T> = core::result::Result<T, &'static str>;

/// Values are validated once, including every URL and JSON interpolation.
pub struct Profile<'a> {
    project: &'a str,
    name: &'a str,
    region: &'a str,
    zone: &'a str,
    machine: &'a str,
    image: &'a str,
    bucket: &'a str,
    disk: u16,
    ssh: &'a str,
    domain: &'a str,
    public: &'a str,
    review: &'a str,
    cf: &'a str,
}

fn label(s: &str, max: usize) -> bool {
    s.len() <= max
        && !s.is_empty()
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn name(s: &str, max: usize) -> bool {
    label(s, max) && s.starts_with(|c: char| c.is_ascii_lowercase())
}

fn dns(s: &str) -> bool {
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
        let field = |key| {
            value
                .get(key)
                .and_then(|v| v.as_str())
                .ok_or("missing or non-string profile field")
        };
        let project = field("project")?;
        let instance = field("name")?;
        let zone = field("zone")?;
        let machine = field("machine")?;
        let image = field("image")?;
        let bucket = field("bucket")?;
        let ssh = field("ssh_source")?;
        let domain = field("domain")?;
        let public = field("public")?;
        let review = field("review")?;
        let cf = field("cloudflare_zone")?;
        let disk = value
            .get("disk_gib")
            .and_then(|n| n.as_number())
            .and_then(|s| s.parse::<u16>().ok())
            .filter(|n| (10..=2048).contains(n))
            .ok_or("disk_gib must be an integer from 10 to 2048")?;
        if value.as_object().map(|o| o.len()) != Some(12) {
            return Err("unexpected profile field");
        }
        if !name(project, 30) || project.len() < 6 {
            return Err("invalid project");
        }
        if !name(instance, 36) || !name(machine, 63) || !name(image, 63) {
            return Err("invalid machine, name or image");
        }
        let (region, suffix) = zone.rsplit_once('-').ok_or("invalid zone")?;
        if !name(zone, 63)
            || !name(suffix, 1)
            || !region.contains('-')
            || !region.ends_with(|c: char| c.is_ascii_digit())
        {
            return Err("invalid zone");
        }
        if bucket.len() < 3 || !label(bucket, 63) || bucket.starts_with("goog") {
            return Err("invalid bucket");
        }
        network(ssh).ok_or("ssh_source must be an aligned IPv4 CIDR narrower than /0")?;
        if !dns(domain)
            || public == review
            || ![public, review]
                .iter()
                .all(|s| dns(s) && s.strip_suffix(domain).is_some_and(|p| p.ends_with('.')))
        {
            return Err("public and review must be distinct, lowercase children of domain");
        }
        if cf.len() != 32
            || !cf
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return Err("invalid cloudflare_zone");
        }
        Ok(Self {
            project,
            name: instance,
            zone,
            region,
            machine,
            image,
            bucket,
            disk,
            ssh,
            domain,
            public,
            review,
            cf,
        })
    }
    pub fn disk_gib(&self) -> u16 {
        self.disk
    }
    pub fn name(&self) -> &str {
        self.name
    }
    pub fn image(&self) -> &str {
        self.image
    }
    pub fn bucket(&self) -> &str {
        self.bucket
    }
    pub fn public(&self) -> &str {
        self.public
    }
    pub fn review(&self) -> &str {
        self.review
    }
    pub fn domain(&self) -> &str {
        self.domain
    }
    pub fn project(&self) -> &str {
        self.project
    }
    pub fn zone(&self) -> &str {
        self.zone
    }
    pub fn machine(&self) -> &str {
        self.machine
    }
    pub fn zone_id(&self) -> &str {
        self.cf
    }
}
