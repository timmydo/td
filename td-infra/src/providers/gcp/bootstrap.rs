//! Additive, single-context project setup with explicit ownership checks.
use super::{
    exchange::preflight::{BACKUP, BUCKET, COMPUTE},
    operator::{Api, IO},
};
use crate::google::syntax::{activation_name, ACTIVATION_FIELDS};
use crate::profile::{field, Profile, Result};
use std::{fmt, io::Write};
use td_json::arena::Value;

mod policy;

pub(super) const CRM: &str = "https://cloudresourcemanager.googleapis.com/v1/projects";
const IAM: &str = "https://iam.googleapis.com/v1/projects";
const STORAGE: &str = "https://storage.googleapis.com/storage/v1/b";
const USAGE: &str = "https://serviceusage.googleapis.com/v1";
const SERVICES: &[&str] = &[
    "iam.googleapis.com",
    "iamcredentials.googleapis.com",
    "storage.googleapis.com",
    "compute.googleapis.com",
];
const LOGIN: &[&str] = &["iam.serviceAccounts.getAccessToken"];
const MISMATCH: &str = "existing bootstrap resource differs from plan";
const ROLES: &[(&str, &[&str])] = &[
    ("compute", COMPUTE),
    ("upload", BUCKET),
    ("backup", BACKUP),
    ("login", LOGIN),
];

struct List<'a>(&'a [&'a str]);
impl fmt::Display for List<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("[")?;
        for (i, item) in self.0.iter().enumerate() {
            if i != 0 {
                out.write_str(",")?;
            }
            write!(out, r#""{item}""#)?;
        }
        out.write_str("]")
    }
}

pub(super) fn check(p: &Profile<'_>, user: &str) -> Result<()> {
    let mut id = [0; 64];
    for &(kind, _) in ROLES {
        if role_id(p, kind, &mut id)?.contains("_withcond_") {
            return Err("service account produces reserved IAM role IDs");
        }
    }
    let bad = "expected one lowercase Google user email";
    let (local, domain) = user.split_once('@').ok_or(bad)?;
    if user.len() > 254
        || !(1..=64).contains(&local.len())
        || !local
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._+-".contains(&b))
        || local.split('.').any(str::is_empty)
        || !crate::profile::dns(domain)
        || domain.ends_with(".gserviceaccount.com")
    {
        return Err(bad);
    }
    Ok(())
}

fn render<'a>(buf: &'a mut [u8], args: fmt::Arguments<'_>) -> Result<&'a str> {
    td_alloc::format_into(buf, args).map_err(|_| "bootstrap request too large")
}

fn role_id<'a>(p: &Profile<'_>, kind: &str, buf: &'a mut [u8]) -> Result<&'a str> {
    let (local, _) = p.gcp().service_account.split_once('@').ok_or(MISMATCH)?;
    let len = render(buf, format_args!("td_forge_{kind}_{local}"))?.len();
    let bytes = buf.get_mut(..len).ok_or(MISMATCH)?;
    for b in bytes.iter_mut() {
        if *b == b'-' {
            *b = b'_';
        }
    }
    std::str::from_utf8(bytes).map_err(|_| MISMATCH)
}

pub(super) fn plan(p: &Profile<'_>, user: &str, out: &mut impl Write) -> Result<()> {
    check(p, user)?;
    writeln!(out,r#"{{"type":"bootstrap","provider":"gcp","project":"{}","environment":"{}","namespace":"{}","services":{},"service_account":"{}","bucket":"{}","location":"{}","uniform_access":true,"public_access_prevention":"enforced","operator":"{user}"}}"#,p.project(),p.environment,p.namespace,List(SERVICES),p.gcp().service_account,p.bucket(),p.gcp().region).map_err(|_|IO)?;
    for &(kind, permissions) in ROLES {
        let mut id = [0; 64];
        let id = role_id(p, kind, &mut id)?;
        let (scope, principal, email) = match kind {
            "compute" | "backup" => ("project", "serviceAccount", p.gcp().service_account),
            "upload" => ("bucket", "serviceAccount", p.gcp().service_account),
            _ => ("serviceAccount", "user", user),
        };
        writeln!(out,r#"{{"type":"grant","scope":"{scope}","role":"projects/{}/roles/{id}","member":"{principal}:{email}","permissions":{}}}"#,p.project(),List(permissions)).map_err(|_|IO)?;
    }
    Ok(())
}

pub(super) fn project(api: &mut Api<'_>, url: &str, expected: &str) -> Result<u64> {
    let v = api.require("GET", url, None)?;
    if field(v, "projectId")? != expected || field(v, "lifecycleState")? != "ACTIVE" {
        return Err("wrong or inactive project");
    }
    field(v, "projectNumber")?
        .parse()
        .ok()
        .filter(|id| *id > 0)
        .ok_or("invalid project number")
}

fn enabled(api: &mut Api<'_>, parent: &str, name: &str) -> Result<bool> {
    let mut path = [0; 256];
    let mut url = [0; 512];
    let resource = render(&mut path, format_args!("{parent}/{name}"))?;
    let endpoint = render(
        &mut url,
        format_args!("{USAGE}/{resource}?fields=name,state"),
    )?;
    let v = api.require("GET", endpoint, None)?;
    if field(v, "name")? != resource {
        return Err(MISMATCH);
    }
    match field(v, "state")? {
        "ENABLED" => Ok(true),
        "DISABLED" => Ok(false),
        _ => Err("unrecognized API state"),
    }
}

fn activate(api: &mut Api<'_>, endpoint: &str, body: &str) -> Result<()> {
    let reply = api.require("POST", endpoint, Some(body))?;
    let name = field(reply, "name")?;
    if !activation_name(name) {
        return Err("invalid API activation operation");
    }
    let mut id = [0; 288];
    let expected = render(&mut id, format_args!("{name}"))?;
    let mut storage = [0; 512];
    let url = render(
        &mut storage,
        format_args!("{USAGE}/{expected}{ACTIVATION_FIELDS}"),
    )?;
    for attempt in 0..120 {
        if attempt % 10 == 0 {
            api.progress("Waiting for Google to activate the requested APIs");
        }
        api.pause();
        let v = api.require("GET", url, None)?;
        if field(v, "name")? != expected {
            return Err("wrong API activation operation");
        }
        if let Some(done) = v.get("done") {
            if done.as_bool().ok_or("invalid API activation state")? {
                return Ok(());
            }
        }
    }
    Err("API activation pending, inspect Service Usage before retry")
}

fn services(api: &mut Api<'_>, number: u64) -> Result<()> {
    let mut base = [0; 160];
    let parent = render(&mut base, format_args!("projects/{number}/services"))?;
    let mut url = [0; 512];
    let mut pending = [""; SERVICES.len()];
    let mut count = 0;
    for &name in SERVICES {
        if !enabled(api, parent, name)? {
            *pending.get_mut(count).ok_or(IO)? = name;
            count += 1;
        }
    }
    if count == 0 {
        return Ok(());
    }
    let names = pending.get(..count).ok_or(IO)?;
    let mut body = [0; 512];
    let body = render(
        &mut body,
        format_args!(r#"{{"serviceIds":{}}}"#, List(names)),
    )?;
    let endpoint = render(&mut url, format_args!("{USAGE}/{parent}:batchEnable"))?;
    activate(api, endpoint, body)?;
    for &name in names {
        api.progress(name);
        for attempt in 0..60 {
            if enabled(api, parent, name)? {
                break;
            }
            if attempt == 59 {
                return Err("API enablement pending, inspect before retry");
            }
            if attempt % 10 == 0 {
                api.progress("Waiting for enabled state to propagate");
            }
            api.pause();
        }
    }
    Ok(())
}

fn ensure(
    api: &mut Api<'_>,
    read: &str,
    create: &str,
    body: &str,
    verify: impl Fn(Value<'_>) -> Result<()>,
) -> Result<()> {
    if let Some(v) = api.send("GET", read, None)? {
        return verify(v);
    }
    verify(api.require("POST", create, Some(body))?)?;
    if !read.starts_with(IAM) {
        return verify(api.require("GET", read, None)?);
    }
    // IAM reads can lag creation. Never replay the write.
    for delay in [0, 1, 2, 4, 8, 16, 16, 16, 16] {
        if delay != 0 {
            api.progress("Waiting for the new IAM resource to become visible");
            api.wait_seconds(delay);
        }
        if let Some(v) = api.send("GET", read, None)? {
            return verify(v);
        }
    }
    Err("created IAM resource still missing, check IAM before retrying")
}

fn account(api: &mut Api<'_>, p: &Profile<'_>, url: &str, marker: &str) -> Result<()> {
    let email = p.gcp().service_account;
    let id = email.split_once('@').ok_or(MISMATCH)?.0;
    let create = url.rsplit_once('/').ok_or(IO)?.0;
    let mut buf = [0; 512];
    let body = render(
        &mut buf,
        format_args!(
            r#"{{"accountId":"{id}","serviceAccount":{{"displayName":"td forge {id}","description":"{marker}"}}}}"#
        ),
    )?;
    ensure(api, url, create, body, |v| {
        if v.get("description").and_then(|d| d.as_str()) != Some(marker) {
            return Err("service account description missing or different, verify ownership before granting access");
        }
        if field(v, "projectId")? != p.project()
            || field(v, "email")? != email
            || field(v, "uniqueId")?.is_empty()
            || v.get("disabled")
                .is_some_and(|b| b.as_bool() != Some(false))
        {
            return Err("foreign or disabled service account");
        }
        Ok(())
    })
}

fn bucket(api: &mut Api<'_>, p: &Profile<'_>, url: &str, number: u64) -> Result<()> {
    let mut buf = [0; 256];
    let create = render(&mut buf, format_args!("{STORAGE}?project={}", p.project()))?;
    let mut bytes = [0; 512];
    let body = render(
        &mut bytes,
        format_args!(
            r#"{{"name":"{}","location":"{}","labels":{{"td-forge":"{}","td-environment":"{}"}},"iamConfiguration":{{"uniformBucketLevelAccess":{{"enabled":true}},"publicAccessPrevention":"enforced"}}}}"#,
            p.bucket(),
            p.gcp().region,
            p.namespace,
            p.environment
        ),
    )?;
    ensure(api, url, create, body, |v| verify_bucket(v, p, number))
}

pub(super) fn verify_bucket(v: Value<'_>, p: &Profile<'_>, number: u64) -> Result<()> {
    let labels = v.get("labels").ok_or(MISMATCH)?;
    let config = v.get("iamConfiguration").ok_or(MISMATCH)?;
    if field(v, "name")? != p.bucket()
        || field(v, "projectNumber")?.parse::<u64>().ok() != Some(number)
        || !field(v, "location")?.eq_ignore_ascii_case(p.gcp().region)
        || field(labels, "td-forge")? != p.namespace
        || field(labels, "td-environment")? != p.environment
        || field(config, "publicAccessPrevention")? != "enforced"
        || config
            .get("uniformBucketLevelAccess")
            .and_then(|u| u.get("enabled"))
            .and_then(|b| b.as_bool())
            != Some(true)
    {
        return Err("foreign bucket or staging privacy mismatch");
    }
    Ok(())
}

fn role(api: &mut Api<'_>, name: &str, id: &str, marker: &str, permissions: &[&str]) -> Result<()> {
    let mut buf = [0; 256];
    let url = render(
        &mut buf,
        format_args!("https://iam.googleapis.com/v1/{name}"),
    )?;
    let create = url.rsplit_once('/').ok_or(IO)?.0;
    let mut bytes = [0; 2048];
    let body = render(
        &mut bytes,
        format_args!(
            r#"{{"roleId":"{id}","role":{{"title":"{id}","description":"{marker}","stage":"GA","includedPermissions":{}}}}}"#,
            List(permissions)
        ),
    )?;
    ensure(api, url, create, body, |v| {
        let list = v
            .get("includedPermissions")
            .and_then(|l| l.as_array())
            .ok_or(MISMATCH)?;
        if field(v, "name")? != name
            || field(v, "description")? != marker
            || field(v, "stage")? != "GA"
            || v.get("deleted").is_some_and(|x| x.as_bool() != Some(false))
            || list.len() != permissions.len()
            || !permissions.iter().all(|perm| {
                let mut items = list;
                items.any(|item| item.as_str() == Some(*perm))
            })
        {
            return Err("custom role mismatch");
        }
        Ok(())
    })
}

enum Scope<'a> {
    Project,
    Account,
    Bucket(&'a str),
}

fn grant(
    api: &mut Api<'_>,
    resource: &str,
    scope: Scope<'_>,
    role: &str,
    member: &str,
    apply: bool,
) -> Result<()> {
    let mut a = [0; 512];
    let mut b = [0; 512];
    let (method, path, body, write, dest) = match scope {
        Scope::Project => (
            "POST",
            render(&mut a, format_args!("{resource}:getIamPolicy"))?,
            Some(r#"{"options":{"requestedPolicyVersion":3}}"#),
            "POST",
            render(&mut b, format_args!("{resource}:setIamPolicy"))?,
        ),
        Scope::Account => (
            "POST",
            render(
                &mut a,
                format_args!("{resource}:getIamPolicy?options.requestedPolicyVersion=3"),
            )?,
            None,
            "POST",
            render(&mut b, format_args!("{resource}:setIamPolicy"))?,
        ),
        Scope::Bucket(_) => (
            "GET",
            render(
                &mut a,
                format_args!("{resource}/iam?optionsRequestedPolicyVersion=3"),
            )?,
            None,
            "PUT",
            render(&mut b, format_args!("{resource}/iam"))?,
        ),
    };
    let mut bytes = [0; 49152];
    for attempt in 0..2 {
        let v = api.require(method, path, body)?;
        if let Scope::Bucket(bucket) = scope {
            if field(v, "resourceId")?.strip_prefix("projects/_/buckets/") != Some(bucket) {
                return Err("bucket policy identity mismatch");
            }
        }
        let Some(change) = policy::merge(
            v,
            role,
            member,
            matches!(scope, Scope::Bucket(_)),
            &mut bytes,
        )?
        else {
            return Ok(());
        };
        if !apply {
            return Ok(());
        }
        if attempt != 0 {
            break;
        }
        api.require(write, dest, Some(change))?;
    }
    Err("IAM readback missing expected grant")
}

pub(super) fn run(p: &Profile<'_>, user: &str, api: &mut Api<'_>) -> Result<()> {
    let project_id = p.project();
    let account_email = p.gcp().service_account;
    let mut a = [0; 256];
    let project_url = render(&mut a, format_args!("{CRM}/{project_id}"))?;
    api.progress("Checking Google project access");
    let number = project(api, project_url, project_id)?;
    api.progress("Checking required APIs");
    services(api, number)?;
    let mut b = [0; 256];
    let account_url = render(
        &mut b,
        format_args!("{IAM}/{project_id}/serviceAccounts/{account_email}"),
    )?;
    let mut c = [0; 256];
    let bucket_url = render(&mut c, format_args!("{STORAGE}/{}", p.bucket()))?;
    let mut d = [0; 256];
    let marker = render(
        &mut d,
        format_args!(
            "td-infra {project_id}/{} {} {}",
            p.namespace,
            p.environment,
            p.bucket()
        ),
    )?;
    api.progress("Setting up the deployment service account");
    account(api, p, account_url, marker)?;
    api.progress("Setting up the private staging bucket");
    bucket(api, p, bucket_url, number)?;
    let mut service = [0; 160];
    let service = render(&mut service, format_args!("serviceAccount:{account_email}"))?;
    let mut operator = [0; 272];
    let operator = render(&mut operator, format_args!("user:{user}"))?;
    let mut name = [0; 160];
    let mut id = [0; 64];
    api.progress("Verifying custom roles and access policies");
    // Validate all definitions before granting access. Impersonation is last.
    for &(kind, permissions) in ROLES {
        let id = role_id(p, kind, &mut id)?;
        let name = render(&mut name, format_args!("projects/{project_id}/roles/{id}"))?;
        role(api, name, id, marker, permissions)?;
    }
    // Precheck the complete policy set before the first setIamPolicy.
    for apply in [false, true] {
        if apply {
            api.progress("Applying and verifying IAM grants");
        }
        for &(kind, _) in ROLES {
            let id = role_id(p, kind, &mut id)?;
            let name = render(&mut name, format_args!("projects/{project_id}/roles/{id}"))?;
            let (url, scope, member) = match kind {
                "compute" | "backup" => (project_url, Scope::Project, service),
                "upload" => (bucket_url, Scope::Bucket(p.bucket()), service),
                "login" => (account_url, Scope::Account, operator),
                _ => return Err(MISMATCH),
            };
            grant(api, url, scope, name, member, apply)?;
        }
    }
    writeln!(api.out,r#"{{"type":"verified","bootstrap":"{}","project":"{project_id}","project_number":"{number}","service_account":"{account_email}","bucket":"{}","operator":"{user}"}}"#,p.namespace,p.bucket()).map_err(|_|IO)
}
