//! Google Compute Engine and Cloud Storage. The provider owns operation
//! polling, resource dependencies, and its own request grammar.
mod bootstrap;
mod budget;
mod cleanup;
pub mod cloud;
pub mod exchange;
pub(crate) mod operator;
mod resource;

use super::Storage;
use crate::profile::{exact, field, label, name, Profile, Provider, Result};
use resource::{PROVISION, PUBLISH, SCHEDULE};
use std::io::Write;
use td_json::arena::Value;

pub struct Settings<'a> {
    project: &'a str,
    zone: &'a str,
    region: &'a str,
    bucket: &'a str,
    pub service_account: &'a str,
}

impl<'a> Settings<'a> {
    pub fn parse(value: Value<'a>) -> Result<Self> {
        exact(value, 4)?;
        let project = field(value, "project")?;
        let zone = field(value, "zone")?;
        let bucket = field(value, "bucket")?;
        let service_account = field(value, "service_account")?;
        let account = service_account
            .strip_suffix(".iam.gserviceaccount.com")
            .and_then(|v| v.split_once('@'))
            .filter(|(_, owner)| *owner == project)
            .ok_or("expected a service account in the selected project")?
            .0;
        if !name(account, 30) || account.len() < 6 || !name(project, 30) || project.len() < 6 {
            return Err("invalid project or service account");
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

        Ok(Self {
            project,
            zone,
            region,
            bucket,
            service_account,
        })
    }
}

impl<'a> Profile<'a> {
    pub fn gcp(&self) -> &Settings<'a> {
        let Provider::Gcp(settings) = &self.provider;
        settings
    }
    pub fn project(&self) -> &str {
        self.gcp().project
    }
    pub fn zone(&self) -> &str {
        self.gcp().zone
    }
    pub fn bucket(&self) -> &str {
        self.gcp().bucket
    }
    pub fn machine(&self) -> &str {
        self.forge.machine
    }
}

pub fn plan(p: &Profile<'_>, out: &mut impl Write) -> Result<()> {
    let mut buf = Storage::EMPTY;
    let mut url = [0; 512];
    let upload = cloud::upload_url(p, &mut url)?;
    let (bucket, image) = (p.bucket(), p.image());
    writeln!(out,r#"{{"type":"plan","version":2,"provider":"gcp","project":"{}","environment":"{}","service_account":"{}","machine":"{}","requires":"gs://{bucket}/{image}.tar.gz","upload":"{upload}"}}"#,p.project(),p.environment,p.gcp().service_account,p.name()).map_err(|_|"output failed")?;
    for (phase, steps) in [
        ("provision", PROVISION),
        ("schedule", SCHEDULE),
        ("publish", PUBLISH),
    ] {
        if phase == "publish" && p.dns.is_none() {
            continue;
        }
        for step in steps {
            let r = step.resource(p, None, &mut buf)?;
            writeln!(out,r#"{{"type":"resource","phase":"{phase}","kind":"{}","read":"{}","create":"{}","body":{}}}"#,r.kind,r.read,r.create,r.body).map_err(|_|"output failed")?;
        }
    }
    Ok(())
}

pub fn run(p: &Profile<'_>, op: &str, rest: &[&str], out: &mut impl Write) -> Result<()> {
    match (op, rest) {
        ("plan", []) => plan(p, out),
        ("plan", ["budget", file]) => budget::estimate(p, file, out),
        ("certificates", ["--apply", net, days]) => cloud::certificates(p, net, days, out),
        ("exchange", ["bootstrap", user]) => {
            operator::run(p, None, operator::Task::Bootstrap(user), out)
        }
        ("exchange", ["inventory"]) => operator::run(p, None, operator::Task::Cleanup(None), out),
        ("exchange", ["teardown", confirm]) => {
            operator::run(p, None, operator::Task::Cleanup(Some(confirm)), out)
        }
        ("exchange", _) => exchange::run(p, rest, std::io::stdin().lock(), out, None),
        _ => Err("invalid arguments, see --help"),
    }
}

pub(super) fn conflict(a: &Profile<'_>, b: &Profile<'_>) -> bool {
    // Restores and backups append generated suffixes to the disk name.
    let overlaps = |left: &str, right: &str| {
        left.strip_prefix(right).is_some_and(|tail| {
            matches!(tail, "" | "-backup")
                || tail.starts_with("-backup-")
                || tail.starts_with("-r-")
        })
    };
    a.bucket() == b.bucket()
        || (a.project() == b.project()
            && (a.gcp().service_account == b.gcp().service_account
                || a.image() == b.image()
                || overlaps(a.namespace, b.namespace)
                || overlaps(b.namespace, a.namespace)))
}
