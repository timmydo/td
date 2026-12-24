//! Read-only checks for a new deployment. IAM's POST tests the caller.
use super::super::resource::{Step, PROVISION};
use super::{field, observed, Reply, Session, IO};
use crate::profile::{Profile, Result};
use crate::providers::{Resource, Storage};
use std::io::{BufRead, Write};
use td_alloc::format_into;
use td_json::arena::Value;

pub(in crate::providers::gcp) const COMPUTE: &[&str] = &[
    "compute.zones.get",
    "compute.machineTypes.get",
    "compute.globalOperations.get",
    "compute.regionOperations.get",
    "compute.zoneOperations.get",
    "compute.images.create",
    "compute.images.get",
    "compute.images.useReadOnly",
    "compute.networks.create",
    "compute.networks.get",
    "compute.networks.use",
    "compute.networks.updatePolicy",
    "compute.subnetworks.create",
    "compute.subnetworks.get",
    "compute.subnetworks.use",
    "compute.subnetworks.useExternalIp",
    "compute.addresses.create",
    "compute.addresses.get",
    "compute.addresses.use",
    "compute.firewalls.create",
    "compute.firewalls.get",
    "compute.disks.create",
    "compute.disks.get",
    "compute.disks.use",
    "compute.instances.create",
    "compute.instances.get",
    "compute.instances.setTags",
    "compute.instances.setDeletionProtection",
];
/// The daily snapshot schedule and the age of its newest copy. A role of
/// its own, so that repeating bootstrap adds it to an older deployment.
/// It can neither read a snapshot's contents nor delete one.
pub(in crate::providers::gcp) const BACKUP: &[&str] = &[
    "compute.disks.addResourcePolicies",
    "compute.resourcePolicies.create",
    "compute.resourcePolicies.get",
    "compute.resourcePolicies.use",
    "compute.snapshots.list",
];
pub(in crate::providers::gcp) const BUCKET: &[&str] =
    &["storage.objects.create", "storage.objects.get"];

fn checked(reply: Value<'_>) -> Result<Value<'_>> {
    if reply.get("status").and_then(|v| v.as_number()) != Some("200") {
        return Err("preflight lookup failed");
    }
    reply
        .get("body")
        .filter(|b| b.get("error").is_none())
        .ok_or(IO)
}

fn granted(v: Value<'_>, required: &[&[&str]]) -> bool {
    let Some(perms) = v.get("permissions").and_then(|v| v.as_array()) else {
        return false;
    };
    perms.len() == required.iter().map(|group| group.len()).sum::<usize>()
        && required.iter().copied().flatten().all(|p| {
            v.get("permissions")
                .and_then(|v| v.as_array())
                .is_some_and(|mut a| a.any(|item| item.as_str() == Some(*p)))
        })
}

impl<R: BufRead, W: Write> Session<'_, R, W> {
    pub(super) fn preflight(&mut self, buf: &mut Reply, p: &Profile<'_>, dns: bool) -> Result<()> {
        let mut path = [0; 512];
        let mut body = [0; 2048];
        let project = p.project();
        let create=format_into(&mut path,format_args!("https://cloudresourcemanager.googleapis.com/v1/projects/{project}:testIamPermissions")).map_err(|_|IO)?;
        let mut writer = std::io::Cursor::new(body.as_mut_slice());
        writer.write_all(br#"{"permissions":["#).map_err(|_| IO)?;
        for (i, permission) in COMPUTE.iter().chain(BACKUP).enumerate() {
            let separator = if i == 0 { "" } else { "," };
            write!(writer, r#"{separator}"{permission}""#).map_err(|_| IO)?;
        }
        writer.write_all(b"]}").map_err(|_| IO)?;
        let n = writer.position() as usize;
        let request = Resource {
            kind: "project-permissions",
            create,
            read: create,
            body: std::str::from_utf8(body.get(..n).ok_or(IO)?).map_err(|_| IO)?,
        };
        if !granted(checked(self.post(buf, &request)?)?, &[COMPUTE, BACKUP]) {
            return Err("missing project permissions");
        }

        let url=format_into(&mut path,format_args!("https://storage.googleapis.com/storage/v1/b/{}/iam/testPermissions?permissions=storage.objects.create&permissions=storage.objects.get",p.bucket())).map_err(|_|IO)?;
        if !granted(
            checked(self.get(buf, "bucket-permissions", url)?)?,
            &[BUCKET],
        ) {
            return Err("missing bucket permissions");
        }
        let zone = p.zone();
        let machine = p.machine();
        let mut base = [0; 256];
        let zone_url = format_into(
            &mut base,
            format_args!(
                "https://compute.googleapis.com/compute/v1/projects/{project}/zones/{zone}"
            ),
        )
        .map_err(|_| IO)?;
        let info = checked(self.get(buf, "compute-zone", zone_url)?)?;
        if field(info, "name")? != zone || field(info, "status")? != "UP" {
            return Err("zone unavailable");
        }
        let url = format_into(&mut path, format_args!("{zone_url}/machineTypes/{machine}"))
            .map_err(|_| IO)?;
        let info = checked(self.get(buf, "machine-type", url)?)?;
        if field(info, "name")? != machine
            || field(info, "zone")? != zone
            || info.get("deprecated").is_some()
        {
            return Err("machine type unavailable");
        }
        let mut storage = Storage::EMPTY;
        for &step in PROVISION.iter().chain(&[Step::Schedule, Step::Web]) {
            let r = step.resource(p, None, &mut storage)?;
            if observed(step, self.get(buf, r.kind, r.read)?)?.is_some() {
                return Err("deployment name already in use");
            }
        }
        if dns {
            self.zone(buf, p)?;
            let r = Step::Review.resource(p, None, &mut storage)?;
            if observed(Step::Review, self.get(buf, r.kind, r.read)?)?.is_some() {
                return Err("DNS name already in use");
            }
        }
        writeln!(self.output,r#"{{"type":"verified","preflight":"fresh","project":"{project}","zone":"{zone}","machine":"{}","dns_checked":{dns}}}"#,p.name()).map_err(|_|IO)
    }
}
