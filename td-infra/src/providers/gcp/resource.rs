//! The dependency order is also the restart order. All URLs come from
//! the validated profile, never from provider replies.
use super::{name, Profile, Result};
use crate::providers::{Resource, Storage};
use core::net::Ipv4Addr;
use td_alloc::format_into;
use td_json::arena::Value;

const GCE: &str = "https://compute.googleapis.com/compute/v1";
const SPACE: &str = "resource exceeds buffer";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step<'a> {
    Image,
    Network,
    Subnet,
    Address,
    Ssh,
    Disk,
    Instance,
    Web,
    Review,
    Schedule,
    AttachSchedule,
    DailyDisk(&'a str, u64),
    Snapshot(&'a str),
    RecoveryDisk(&'a str),
}
use Step::*;

pub const PROVISION: &[Step<'static>] = &[Image, Network, Subnet, Address, Ssh, Disk, Instance];
pub const PUBLISH: &[Step<'static>] = &[Web, Review];
pub const SCHEDULE: &[Step<'static>] = &[Schedule, AttachSchedule];

/// Google deletes a daily snapshot once it is this many days old.
pub const DAILY_COPIES: u16 = 14;

impl Step<'_> {
    pub fn dns(self) -> bool {
        self == Review
    }
    pub fn kind(self) -> &'static str {
        match self {
            Image => "image",
            Network => "network",
            Subnet => "subnet",
            Address => "address",
            Ssh => "ssh",
            Disk => "disk",
            Instance => "instance",
            Web => "web",
            Review => "review",
            Schedule => "schedule",
            AttachSchedule => "attach-schedule",
            DailyDisk(..) => "daily-disk",
            Snapshot(_) => "snapshot",
            RecoveryDisk(_) => "recovery-disk",
        }
    }

    pub fn resource<'b>(
        self,
        p: &Profile<'_>,
        ip: Option<Ipv4Addr>,
        buf: &'b mut Storage,
    ) -> Result<Resource<'b>> {
        let super::Settings {
            project,
            region,
            zone,
            bucket,
            ..
        } = p.gcp();
        let crate::profile::Forge {
            machine,
            image,
            disk,
            ssh,
            review,
            ..
        } = &p.forge;
        let n = p.namespace;
        let mut addr = [0; 16];
        let address = if let Some(ip) = ip {
            format_into(&mut addr, format_args!("{ip}")).map_err(|_| SPACE)?
        } else {
            "$ADDRESS"
        };
        let mut key = [0; 128];
        let mut path = [0; 160];
        let (collection, id): (&str, &str) = match self {
            Image => ("global/images", image),
            Network => ("global/networks", n),
            Subnet => (
                format_into(&mut path, format_args!("regions/{region}/subnetworks"))
                    .map_err(|_| SPACE)?,
                n,
            ),
            Address => (
                format_into(&mut path, format_args!("regions/{region}/addresses"))
                    .map_err(|_| SPACE)?,
                n,
            ),
            Ssh | Web => (
                "global/firewalls",
                format_into(&mut key, format_args!("{n}-{}", self.kind())).map_err(|_| SPACE)?,
            ),
            Disk | AttachSchedule => (
                format_into(&mut path, format_args!("zones/{zone}/disks")).map_err(|_| SPACE)?,
                n,
            ),
            Instance => (
                format_into(&mut path, format_args!("zones/{zone}/instances"))
                    .map_err(|_| SPACE)?,
                n,
            ),
            Review => ("", review),
            DailyDisk(snapshot, snapshot_id) => {
                if !name(snapshot, 63) || snapshot_id == 0 {
                    return Err("invalid scheduled snapshot");
                }
                (
                    format_into(&mut path, format_args!("zones/{zone}/disks"))
                        .map_err(|_| SPACE)?,
                    format_into(&mut key, format_args!("{n}-r-{snapshot_id}"))
                        .map_err(|_| SPACE)?,
                )
            }
            Schedule => (
                format_into(&mut path, format_args!("regions/{region}/resourcePolicies"))
                    .map_err(|_| SPACE)?,
                format_into(&mut key, format_args!("{n}-daily")).map_err(|_| SPACE)?,
            ),
            Snapshot(tag) | RecoveryDisk(tag) => {
                if !name(tag, 16) {
                    return Err("invalid backup label");
                }
                let collection = if matches!(self, Snapshot(_)) {
                    "global/snapshots"
                } else {
                    format_into(&mut path, format_args!("zones/{zone}/disks")).map_err(|_| SPACE)?
                };
                (
                    collection,
                    format_into(&mut key, format_args!("{n}-backup-{tag}")).map_err(|_| SPACE)?,
                )
            }
        };
        if self.dns() {
            return p.dns.as_ref().ok_or("no DNS provider")?.record(
                self.kind(),
                id,
                address,
                project,
                n,
                buf,
            );
        }
        if self == AttachSchedule {
            // Adds the policy to the disk. Nothing here can detach one.
            let read = format_into(
                &mut buf.url,
                format_args!("{GCE}/projects/{project}/{collection}/{id}"),
            )
            .map_err(|_| SPACE)?;
            return Ok(Resource {
                kind: self.kind(),
                create: format_into(
                    &mut buf.collection,
                    format_args!("{read}/addResourcePolicies"),
                )
                .map_err(|_| SPACE)?,
                read,
                body: format_into(
                    &mut buf.body,
                    format_args!(
                        r#"{{"resourcePolicies":["{GCE}/projects/{project}/regions/{region}/resourcePolicies/{n}-daily"]}}"#
                    ),
                )
                .map_err(|_| SPACE)?,
            });
        }
        let create = format_into(
            &mut buf.collection,
            format_args!("{GCE}/projects/{project}/{collection}"),
        )
        .map_err(|_| SPACE)?;
        let read = format_into(&mut buf.url, format_args!("{create}/{id}")).map_err(|_| SPACE)?;
        let mut fields = [0; 1536];
        let extra=match self {
            Image=>format_into(&mut fields,format_args!(r#""rawDisk":{{"source":"https://storage.googleapis.com/{bucket}/{image}.tar.gz","containerType":"TAR"}},"guestOsFeatures":[{{"type":"UEFI_COMPATIBLE"}},{{"type":"GVNIC"}}]"#)),
            Network=>Ok(r#""autoCreateSubnetworks":false,"mtu":1500"#),
            Subnet=>format_into(&mut fields,format_args!(r#""network":"projects/{project}/global/networks/{n}","ipCidrRange":"10.42.0.0/24""#)),
            Address=>Ok(r#""addressType":"EXTERNAL","networkTier":"PREMIUM""#),
            Ssh|Web=>{
                let (source,ports)=if self==Ssh {(*ssh,r#""22""#)}else{("0.0.0.0/0",r#""80","443""#)};
                format_into(&mut fields,format_args!(r#""network":"projects/{project}/global/networks/{n}","direction":"INGRESS","sourceRanges":["{source}"],"targetTags":["{n}"],"allowed":[{{"IPProtocol":"tcp","ports":[{ports}]}}]"#))
            },
            Disk=>format_into(&mut fields,format_args!(r#""sourceImage":"projects/{project}/global/images/{image}","sizeGb":"{disk}","type":"projects/{project}/zones/{zone}/diskTypes/pd-balanced""#)),
            Instance=>format_into(&mut fields,format_args!(r#""machineType":"projects/{project}/zones/{zone}/machineTypes/{machine}","tags":{{"items":["{n}"]}},"disks":[{{"boot":true,"autoDelete":false,"source":"projects/{project}/zones/{zone}/disks/{n}"}}],"networkInterfaces":[{{"subnetwork":"projects/{project}/regions/{region}/subnetworks/{n}","nicType":"GVNIC","accessConfigs":[{{"type":"ONE_TO_ONE_NAT","natIP":"{}"}}]}}],"deletionProtection":true,"shieldedInstanceConfig":{{"enableSecureBoot":false}},"serviceAccounts":[]"#,address)),
            Review|AttachSchedule=>return Err("expected a Compute resource"),
            DailyDisk(snapshot,_)=>format_into(&mut fields,format_args!(r#""sourceSnapshot":"projects/{project}/global/snapshots/{snapshot}","type":"projects/{project}/zones/{zone}/diskTypes/pd-balanced""#)),
            Schedule=>format_into(&mut fields,format_args!(r#""snapshotSchedulePolicy":{{"schedule":{{"dailySchedule":{{"daysInCycle":1,"startTime":"04:00"}}}},"retentionPolicy":{{"maxRetentionDays":{DAILY_COPIES},"onSourceDiskDelete":"KEEP_AUTO_SNAPSHOTS"}}}}"#)),
            Snapshot(_)=>format_into(&mut fields,format_args!(r#""sourceDisk":"projects/{project}/zones/{zone}/disks/{n}""#)),
            RecoveryDisk(_)=>format_into(&mut fields,format_args!(r#""sourceSnapshot":"projects/{project}/global/snapshots/{id}","type":"projects/{project}/zones/{zone}/diskTypes/pd-balanced""#)),
        }.map_err(|_|SPACE)?;
        let environment = p.environment;
        let body=format_into(&mut buf.body,format_args!(r#"{{"name":"{id}","description":"td-infra {environment} {project}/{n} {image} {bucket}",{extra}}}"#)).map_err(|_|SPACE)?;
        Ok(Resource {
            kind: self.kind(),
            read,
            create,
            body,
        })
    }
}

pub(super) fn link(url: &str, read: &str) -> bool {
    url == read
        || read.strip_prefix("https://compute.googleapis.com/compute/v1/") == Some(url)
        || url
            .strip_prefix("https://www.googleapis.com/compute/v1/")
            .is_some_and(|path| {
                Some(path) == read.strip_prefix("https://compute.googleapis.com/compute/v1/")
            })
}

pub(super) fn compatible(step: Step<'_>, expected: Value<'_>, actual: Value<'_>) -> bool {
    if step != Step::Image {
        return matches(expected, actual);
    }
    if actual
        .get("sourceType")
        .is_some_and(|v| v.as_str() != Some("RAW"))
        || [
            "sourceDisk",
            "sourceImage",
            "sourceSnapshot",
            "sourceDiskId",
            "sourceImageId",
            "sourceSnapshotId",
        ]
        .iter()
        .any(|key| actual.get(key).is_some())
    {
        return false;
    }
    // GCE can return an explicitly blank import URL. Only the raw
    // disk's source field may be blank, never the deployment marker.
    expected.as_object().is_some_and(|mut fields| {
        fields.all(|(key, want)| {
            actual.get(key).is_some_and(|got| {
                if key == "rawDisk" && got.get("source").and_then(|v| v.as_str()) == Some("") {
                    return want.as_object().is_some_and(|mut disk| {
                        disk.all(|(k, v)| {
                            k == "source" || got.get(k).is_some_and(|a| matches(v, a))
                        })
                    });
                }
                matches(want, got)
            })
        })
    })
}

/// Compare configured fields only. Provider-added links and metadata
/// must not obscure changed authority, input disk, or destination.
pub fn matches(expected: Value<'_>, actual: Value<'_>) -> bool {
    if let Some(mut fields) = expected.as_object() {
        return actual.as_object().is_some()
            && fields.all(|(key, v)| match actual.get(key) {
                None => key == "serviceAccounts" && v.as_array().is_some_and(|a| a.len() == 0),
                Some(a) => matches(v, a),
            });
    }
    if let (Some(a), Some(b)) = (expected.as_array(), actual.as_array()) {
        return a.len() == b.len() && a.zip(b).all(|(x, y)| matches(x, y));
    }
    if let (Some(a), Some(b)) = (expected.as_str(), actual.as_str()) {
        return a == b
            || (a.starts_with("projects/")
                && [
                    "https://www.googleapis.com/compute/v1/",
                    "https://compute.googleapis.com/compute/v1/",
                ]
                .iter()
                .any(|base| b.strip_prefix(base) == Some(a)));
    }
    if let Some(n) = expected.as_number() {
        return Some(n) == actual.as_number();
    }
    expected.as_bool().is_some() && expected.as_bool() == actual.as_bool()
}
