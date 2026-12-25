//! One mail server in one Azure resource group (MAIL.md).
mod api;
mod budget;
mod live;
mod login;
mod resource;

use crate::profile::{dns, exact, field, name, network, Result};
use crate::signin::{self, syntax::guid, Browser};
use api::{Api, Bearer};
use resource::{Step, Storage};
use std::io::Write;
use td_json::arena::Value;

const OUTPUT: &str = "output failed";
const USER: &str = "expected the daily account's object identifier";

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
        return Err(USER);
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

/// What a registered context adds to its profile.
pub struct Session<'a> {
    pub dir: &'a str,
    pub id: &'a str,
    /// The operator named this context rather than selecting it earlier.
    pub explicit: bool,
    pub browser: Browser,
}

const TOKEN: &str = "azure.token";

/// Commands on a registered context.
pub fn run(p: &Profile<'_>, words: &[&str], s: &Session<'_>, out: &mut impl Write) -> Result<()> {
    if !s.explicit && !matches!(words, ["plan" | "status", "mail", ..]) {
        return Err("this command requires --context NAME");
    }
    match words {
        ["plan", "mail", rest @ ..] => return offline(p, "plan", rest, out),
        ["plan", "bootstrap", user] => return plan_bootstrap(p, user, out),
        _ => (),
    }
    if *words == ["logout"] {
        signin::store(s.dir, TOKEN, None::<fn(&mut [u8]) -> Result<usize>>)?;
        return signed(s, false, out);
    }
    if [p.subscription, p.tenant, p.client]
        .iter()
        .any(|id| id.bytes().all(|b| matches!(b, b'0' | b'-')))
    {
        return Err("the profile still holds a placeholder identifier");
    }
    let mut net = [0; 4096];
    let helper = crate::context::helper(&mut net)?;
    match words {
        ["login"] => {
            let login = |token: &mut [u8]| login::daily(helper, p, s.browser, token);
            signin::store(s.dir, TOKEN, Some(login))?;
            return signed(s, true, out);
        }
        ["apply", "bootstrap", user] => {
            if !guid(user) {
                return Err(USER);
            }
            return login::with_owner(helper, p, s.browser, |api| {
                live::bootstrap(p, user, api, out)
            });
        }
        _ => (),
    }
    let mut token = [0; 4096];
    let token = crate::context::credential(s.dir, TOKEN, &mut token)?;
    let api = &mut Api::new(helper, Bearer::File(token));
    match words {
        ["status", "mail"] => live::status(p, api, out),
        ["status", "mail", "records", domain] => live::records(p, domain, api, out),
        ["apply", "mail"] => live::provision(p, api, out),
        ["apply", "mail", "upload", file] => {
            // The token must outlive the transfer and what follows it.
            if !crate::context::younger(token, 15 * 60) {
                return Err("sign in again first, an upload needs a login under 15 minutes old");
            }
            live::upload(p, file, api, out)
        }
        ["apply", "mail", "replace", machine] => live::replace(p, machine, api, out),
        _ => Err("invalid mail operation, see --help"),
    }
}

fn signed(s: &Session<'_>, login: bool, out: &mut impl Write) -> Result<()> {
    writeln!(
        out,
        r#"{{"context":"{}","provider":"azure","login":{login}}}"#,
        s.id
    )
    .map_err(|_| OUTPUT)
}
