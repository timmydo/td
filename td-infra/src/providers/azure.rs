//! One mail server in one Azure resource group (MAIL.md).
mod budget;
mod resource;

use crate::profile::{dns, exact, field, name, network, Result};
use resource::{Step, Storage};
use std::io::Write;
use td_json::arena::Value;

const OUTPUT: &str = "output failed";

pub struct Profile<'a> {
    pub namespace: &'a str,
    pub environment: &'a str,
    subscription: &'a str,
    tenant: &'a str,
    client: &'a str,
    location: &'a str,
    machine: &'a str,
    image: &'a str,
    disk_gib: u16,
    host: &'a str,
    /// Validated: one to eight distinct aligned IPv4 ranges.
    ssh: Value<'a>,
    login_key: &'a str,
}

/// A lowercase identifier as Azure writes subscriptions and accounts.
fn guid(s: &str) -> bool {
    let shape = b"########-####-####-####-############";
    s.len() == shape.len()
        && s.bytes().zip(shape).all(|(b, &c)| match c {
            b'#' => matches!(b, b'0'..=b'9' | b'a'..=b'f'),
            _ => b == c,
        })
}

fn ssh_sources(value: Value<'_>) -> Option<()> {
    let list = || value.as_array();
    if !(1..=8).contains(&list()?.len()) {
        return None;
    }
    for (index, range) in list()?.enumerate() {
        let range = range.as_str()?;
        network(range)?;
        if list()?
            .take(index)
            .any(|other| other.as_str() == Some(range))
        {
            return None;
        }
    }
    Some(())
}

impl<'a> Profile<'a> {
    pub fn parse(value: Value<'a>) -> Result<Self> {
        exact(value, 5)?;
        let namespace = field(value, "namespace")?;
        let environment = field(value, "environment")?;
        if !name(namespace, 36) || !matches!(environment, "production" | "rehearsal") {
            return Err("invalid namespace or environment");
        }
        let azure = value.get("azure").ok_or("missing azure settings")?;
        exact(azure, 4)?;
        let id = |key| {
            field(azure, key).and_then(|s| {
                guid(s)
                    .then_some(s)
                    .ok_or("subscription, tenant and client must be lowercase identifiers")
            })
        };
        let location = field(azure, "location")?;
        if location.len() > 32
            || !location.starts_with(|c: char| c.is_ascii_lowercase())
            || !location
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        {
            return Err("invalid location");
        }
        let mail = value.get("mail").ok_or("missing deployment")?;
        exact(mail, 6)?;
        let machine = field(mail, "machine")?;
        if machine.len() > 64
            || !machine.strip_prefix("Standard_").is_some_and(|s| {
                !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
        {
            return Err("machine must be a Standard_ size");
        }
        let image = field(mail, "image")?;
        if !name(image, 63)
            || !image
                .strip_prefix(namespace)
                .is_some_and(|s| s.starts_with('-'))
        {
            return Err("invalid image or image outside namespace");
        }
        let disk_gib = mail
            .get("disk_gib")
            .and_then(|n| n.as_number())
            .and_then(|s| s.parse::<u16>().ok())
            .filter(|n| (32..=4095).contains(n))
            .ok_or("disk_gib must be an integer from 32 to 4095")?;
        let host = field(mail, "host")?;
        if !dns(host) {
            return Err("host must be a lowercase DNS name");
        }
        if environment == "rehearsal" && !host.ends_with(".invalid") {
            return Err("rehearsal requires a .invalid host");
        }
        let ssh = mail.get("ssh_sources").ok_or("missing ssh_sources")?;
        ssh_sources(ssh)
            .ok_or("ssh_sources must list one to eight aligned IPv4 CIDRs narrower than /0")?;
        let login_key = field(mail, "login_key")?;
        login_key
            .strip_prefix("ssh-ed25519 ")
            .and_then(crate::enroll::decode)
            .ok_or("login_key must be ssh-ed25519 KEY without a comment")?;
        Ok(Self {
            namespace,
            environment,
            subscription: id("subscription")?,
            tenant: id("tenant")?,
            client: id("client")?,
            location,
            machine,
            image,
            disk_gib,
            host,
            ssh,
            login_key,
        })
    }
}

/// The host name comes from the MX records, so two deployments cannot both
/// have it even in different subscriptions.
pub(super) fn conflict(a: &Profile<'_>, b: &Profile<'_>) -> bool {
    a.host == b.host || (a.subscription == b.subscription && a.namespace == b.namespace)
}

pub fn describe(out: &mut impl Write, id: &str, p: &Profile<'_>) -> Result<()> {
    writeln!(
        out,
        r#"{{"context":"{id}","provider":"azure","subscription":"{}","tenant":"{}","client":"{}","location":"{}","namespace":"{}","environment":"{}","host":"{}","image":"{}"}}"#,
        p.subscription, p.tenant, p.client, p.location, p.namespace, p.environment, p.host, p.image
    )
    .map_err(|_| OUTPUT)
}

fn row(p: &Profile<'_>, phase: &str, step: Step<'_>, out: &mut impl Write) -> Result<()> {
    let mut buf = Storage::EMPTY;
    let r = step.resource(p, &mut buf)?;
    writeln!(
        out,
        r#"{{"type":"resource","phase":"{phase}","kind":"{}","read":"{}","create":"{}","body":{}}}"#,
        r.kind, r.read, r.create, r.body
    )
    .map_err(|_| OUTPUT)
}

fn plan(p: &Profile<'_>, out: &mut impl Write) -> Result<()> {
    writeln!(
        out,
        r#"{{"type":"plan","version":1,"provider":"azure","subscription":"{}","location":"{}","group":"{}{}","environment":"{}","host":"{}","requires":"{}.vhd"}}"#,
        p.subscription, p.location, resource::GROUP, p.namespace, p.environment, p.host, p.image
    )
    .map_err(|_| OUTPUT)?;
    for (phase, steps) in [
        ("upload", resource::UPLOAD),
        ("provision", resource::PROVISION),
    ] {
        for &step in steps {
            row(p, phase, step, out)?;
        }
    }
    Ok(())
}

/// The rows of bootstrap for the daily account `user`.
fn plan_bootstrap(p: &Profile<'_>, user: &str, out: &mut impl Write) -> Result<()> {
    if !guid(user) {
        return Err("expected the daily account's object identifier");
    }
    for step in resource::bootstrap(user) {
        row(p, "bootstrap", step, out)?;
    }
    Ok(())
}

/// Commands that read files only.
pub fn offline(p: &Profile<'_>, op: &str, rest: &[&str], out: &mut impl Write) -> Result<()> {
    match (op, rest) {
        ("plan", []) => plan(p, out),
        ("plan", ["budget", file]) => budget::estimate(p, file, out),
        _ => Err("invalid mail operation, see --help"),
    }
}

/// Commands on a registered context.
pub fn run(p: &Profile<'_>, words: &[&str], explicit: bool, out: &mut impl Write) -> Result<()> {
    match words {
        ["plan", "mail", rest @ ..] => offline(p, "plan", rest, out),
        ["plan", "bootstrap", _] if !explicit => Err("bootstrap requires --context NAME"),
        ["plan", "bootstrap", user] => plan_bootstrap(p, user, out),
        _ => Err("invalid mail operation, see --help"),
    }
}
