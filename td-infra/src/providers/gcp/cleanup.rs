//! Explicitly approved teardown of one stopped rehearsal. Resource names
//! come from the context. Provider replies only contribute observations.
use super::{
    bootstrap, exchange,
    operator::{Api, IO},
    resource::{self, Step, PROVISION},
};
use crate::{
    parse,
    profile::{field, Profile, Result},
    providers::{Resource, Storage},
};
use std::{fmt, time::Instant};
use td_json::arena::{Token, Value};
use td_primitives::sha::{Digest, Sha256};

mod residual;

const DRIFT: &str = "resource changed or foreign, inspect before cleanup";
const BLOCKED: &str = "rehearsal still active or has unexpected resources";
const GCE: &str = "https://compute.googleapis.com/compute/v1/projects";
const GCS: &str = "https://storage.googleapis.com/storage/v1/b";

pub(super) fn allowed(p: &Profile<'_>, confirm: Option<&str>) -> Result<()> {
    if p.environment != "rehearsal" || p.dns.is_some() {
        return Err("cleanup requires a rehearsal context without DNS");
    }
    if confirm.is_some_and(|s| {
        s.len() != 64
            || !s
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    }) {
        return Err("expected inventory SHA-256");
    }
    Ok(())
}

fn render<'a>(buf: &'a mut [u8], args: fmt::Arguments<'_>) -> Result<&'a str> {
    td_alloc::format_into(buf, args).map_err(|_| "cleanup buffer full")
}

fn number(v: Value<'_>, key: &str) -> Result<u64> {
    let s = field(v, key)?;
    if s.starts_with('0') || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(DRIFT);
    }
    s.parse().map_err(|_| DRIFT)
}

fn link(url: &str, read: &str) -> bool {
    url == read
        || read.strip_prefix("https://compute.googleapis.com/compute/v1/") == Some(url)
        || url
            .strip_prefix("https://www.googleapis.com/compute/v1/")
            .is_some_and(|path| {
                Some(path) == read.strip_prefix("https://compute.googleapis.com/compute/v1/")
            })
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Object {
    id: u64,
    protected: bool,
    attached: bool,
    active: bool,
}

fn observed(p: &Profile<'_>, step: Step<'_>, r: &Resource<'_>, v: Value<'_>) -> Result<Object> {
    let mut bytes = [0; 2048];
    let data = bytes.get_mut(..r.body.len()).ok_or(DRIFT)?;
    data.copy_from_slice(r.body.as_bytes());
    let mut tokens = [Token::EMPTY; 256];
    let expected = parse(data, &mut tokens)?;
    for key in ["name", "description"] {
        if field(expected, key)? != field(v, key)? {
            return Err(DRIFT);
        }
    }
    let mut obj = Object {
        id: number(v, "id")?,
        ..Object::default()
    };
    match step {
        Step::Instance => {
            obj.active = field(v, "status")? != "TERMINATED";
            obj.protected = match v.get("deletionProtection") {
                None => false,
                Some(b) => b.as_bool().ok_or(DRIFT)?,
            };
            // In particular, refuse any additional or auto-deleted disk.
            for key in ["disks", "serviceAccounts", "machineType"] {
                let want = expected.get(key).ok_or(DRIFT)?;
                match v.get(key) {
                    Some(actual) if resource::matches(want, actual) => (),
                    None if key == "serviceAccounts" => (),
                    _ => return Err(DRIFT),
                }
            }
        }
        Step::Disk | Step::Address => {
            if let Some(users) = v.get("users") {
                let mut users = users.as_array().ok_or(DRIFT)?;
                let mut tmp = Storage::EMPTY;
                let vm = Step::Instance.resource(p, None, &mut tmp)?;
                if let Some(user) = users.next() {
                    if users.next().is_some() || !link(user.as_str().ok_or(DRIFT)?, vm.read) {
                        return Err(DRIFT);
                    }
                    obj.attached = true;
                }
            }
            if step == Step::Disk
                && v.get("resourcePolicies")
                    .is_some_and(|a| a.as_array().map(|a| a.len()) != Some(0))
            {
                return Err("disk still has resource policies");
            }
        }
        _ => (),
    }
    Ok(obj)
}

fn read(api: &mut Api<'_>, p: &Profile<'_>, step: Step<'_>, r: &Resource<'_>) -> Result<Object> {
    match api.send("GET", r.read, None)? {
        Some(v) => observed(p, step, r, v),
        None => Ok(Object::default()),
    }
}

fn archive(api: &mut Api<'_>, p: &Profile<'_>) -> Result<u64> {
    let mut file = [0; 128];
    let file = render(&mut file, format_args!("{}.tar.gz", p.image()))?;
    let mut url = [0; 512];
    let url = render(
        &mut url,
        format_args!(
            "{GCS}/{}/o/{file}?fields=bucket,name,generation,size,crc32c,contentEncoding",
            p.bucket()
        ),
    )?;
    let Some(v) = api.send("GET", url, None)? else {
        return Ok(0);
    };
    if field(v, "bucket")? != p.bucket() || field(v, "name")? != file {
        return Err(DRIFT);
    }
    number(v, "generation")
}

struct Inventory {
    project: u64,
    entries: [Object; PROVISION.len()],
    generation: u64,
    soft_delete_seconds: u64,
    retained: residual::Report,
}

impl Inventory {
    fn scan(p: &Profile<'_>, api: &mut Api<'_>) -> Result<Self> {
        let mut tmp = [0; 512];
        let project_url = render(&mut tmp, format_args!("{}/{}", bootstrap::CRM, p.project()))?;
        let project = bootstrap::project(api, project_url, p.project())?;
        let bucket = render(&mut tmp, format_args!("{GCS}/{}", p.bucket()))?;
        let v = api.require("GET", bucket, None)?;
        bootstrap::verify_bucket(v, p, project)?;
        if v.get("versioning")
            .is_some_and(|c| c.get("enabled").and_then(|b| b.as_bool()) != Some(false))
            || v.get("retentionPolicy").is_some()
        {
            return Err("versioned or retention-locked staging bucket, inspect separately");
        }
        let soft_delete_seconds = match v.get("softDeletePolicy") {
            None => 0,
            Some(policy) => field(policy, "retentionDurationSeconds")?
                .parse()
                .map_err(|_| DRIFT)?,
        };
        let generation = archive(api, p)?;
        let mut entries = [Object::default(); PROVISION.len()];
        let mut buf = Storage::EMPTY;
        let mut disk = 0;
        for (&step, slot) in PROVISION.iter().zip(&mut entries) {
            let r = step.resource(p, None, &mut buf)?;
            *slot = read(api, p, step, &r)?;
            if step == Step::Disk {
                disk = slot.id;
            }
        }
        let retained = residual::scan(p, api, disk, generation)?;
        Ok(Self {
            project,
            entries,
            generation,
            soft_delete_seconds,
            retained,
        })
    }

    fn empty(&self) -> bool {
        self.generation == 0 && self.entries.iter().all(|e| e.id == 0)
    }
    fn eligible(&self) -> bool {
        let have_vm = self
            .rows()
            .any(|(step, e)| step == Step::Instance && e.id != 0);
        self.retained.clear()
            && (!have_vm
                || self
                    .rows()
                    .any(|(step, e)| step == Step::Disk && e.id != 0 && e.attached))
            && self
                .entries
                .iter()
                .all(|e| !e.active && (!e.attached || have_vm))
    }
    fn rows(&self) -> impl DoubleEndedIterator<Item = (Step<'static>, Object)> + '_ {
        PROVISION.iter().copied().zip(self.entries.iter().copied())
    }
    fn describe<'a>(&self, p: &Profile<'_>, bytes: &'a mut [u8]) -> Result<&'a str> {
        let detail = fmt::from_fn(|out| {
            write!(
                out,
                r#"{{"project":"{}","number":"{}","zone":"{}","namespace":"{}","image":"{}","bucket":"{}","generation":"{}","soft_delete_seconds":"{}","resources":["#,
                p.project(),
                self.project,
                p.zone(),
                p.namespace,
                p.image(),
                p.bucket(),
                self.generation,
                self.soft_delete_seconds
            )?;
            for (i, (step, e)) in self.rows().enumerate() {
                let mut buf = Storage::EMPTY;
                let r = step.resource(p, None, &mut buf).map_err(|_| fmt::Error)?;
                let name = r.read.rsplit_once('/').ok_or(fmt::Error)?.1;
                if i > 0 {
                    out.write_str(",")?;
                }
                write!(
                    out,
                    r#"{{"kind":"{}","name":"{name}","id":"{}","attached":{},"active":{},"protected":{}}}"#,
                    step.kind(),
                    e.id,
                    e.attached,
                    e.active,
                    e.protected
                )?;
            }
            write!(out, r#"],"other":{}}}"#, self.retained)
        });
        render(bytes, format_args!("{detail}"))
    }
}

fn completed(v: Value<'_>, read: &str, id: u64) -> Result<bool> {
    if number(v, "targetId")? != id || !link(field(v, "targetLink")?, read) {
        return Err("operation target mismatch");
    }
    exchange::completed(v)
}

fn mutate(api: &mut Api<'_>, r: &Resource<'_>, id: u64, clear: bool) -> Result<()> {
    let mut path = [0; 512];
    let (method, url) = if clear {
        (
            "POST",
            render(
                &mut path,
                format_args!("{}/setDeletionProtection?deletionProtection=false", r.read),
            )?,
        )
    } else {
        ("DELETE", r.read)
    };
    let v = api.require(method, url, None)?;
    if completed(v, r.read, id)? {
        return Ok(());
    }
    let mut name = [0; 128];
    let name = render(&mut name, format_args!("{}", field(v, "name")?))?;
    let scope = r.create.rsplit_once('/').ok_or(DRIFT)?.0;
    let url = exchange::operation_url(scope, name, &mut path)?;
    let start = Instant::now();
    for _ in 0..450 {
        api.pause();
        if start.elapsed().as_secs() >= 900 {
            break;
        }
        let reply = api.require("GET", url, None)?;
        if field(reply, "name")? != name {
            return Err("unexpected cleanup operation");
        }
        if completed(reply, r.read, id)? {
            return Ok(());
        }
    }
    Err("cleanup operation pending, inspect before retry")
}

fn remove(p: &Profile<'_>, api: &mut Api<'_>, approved: &Inventory) -> Result<()> {
    let mut buf = Storage::EMPTY;
    for (step, mut target) in approved.rows().rev() {
        let r = step.resource(p, None, &mut buf)?;
        // The VM is already gone when we reach its disk and address.
        target.attached = false;
        if read(api, p, step, &r)? != target {
            return Err(DRIFT);
        }
        if target.id == 0 {
            continue;
        }
        if target.protected {
            mutate(api, &r, target.id, true)?;
            target.protected = false;
            if read(api, p, step, &r)? != target {
                return Err(DRIFT);
            }
        }
        if step == Step::Disk && residual::instant(api, p, target.id)? != 0 {
            return Err("instant snapshots depend on this disk");
        }
        mutate(api, &r, target.id, false)?;
        if api.send("GET", r.read, None)?.is_some() {
            return Err("deletion not confirmed");
        }
    }
    if approved.generation != 0 {
        if archive(api, p)? != approved.generation {
            return Err(DRIFT);
        }
        let mut path = [0; 512];
        let url = render(
            &mut path,
            format_args!(
                "{GCS}/{}/o/{}.tar.gz?ifGenerationMatch={}",
                p.bucket(),
                p.image(),
                approved.generation
            ),
        )?;
        api.require("DELETE", url, None)?;
    }
    Ok(())
}

pub(super) fn run(p: &Profile<'_>, confirm: Option<&str>, api: &mut Api<'_>) -> Result<()> {
    allowed(p, confirm)?;
    let inventory = Inventory::scan(p, api)?;
    let mut buf = [0; 4096];
    let detail = inventory.describe(p, &mut buf)?;
    let mut hex = [0; 64];
    td_encoding::hex_into(&Sha256::digest(detail.as_bytes()), &mut hex).ok_or(IO)?;
    let digest = std::str::from_utf8(&hex).map_err(|_| IO)?;
    if let Some(expected) = confirm {
        if digest != expected {
            return Err("inventory changed, review a fresh inventory");
        }
        if !inventory.eligible() || inventory.empty() {
            return Err(BLOCKED);
        }
        remove(p, api, &inventory)?;
        let after = Inventory::scan(p, api)?;
        if !after.empty() || !after.eligible() {
            return Err("teardown incomplete, inspect inventory");
        }
        writeln!(api.out,r#"{{"type":"verified","teardown":"{}","inventory":"{digest}","bootstrap_retained":true}}"#,p.namespace).map_err(|_|IO)
    } else {
        let state = if !inventory.eligible() {
            "blocked"
        } else if inventory.empty() {
            "empty"
        } else {
            "review"
        };
        write!(
            api.out,
            r#"{{"type":"inventory","state":"{state}","observed":{detail}"#
        )
        .map_err(|_| IO)?;
        if state == "review" {
            write!(api.out, r#","confirm":"{digest}""#).map_err(|_| IO)?;
        }
        writeln!(api.out, "}}").map_err(|_| IO)
    }
}
