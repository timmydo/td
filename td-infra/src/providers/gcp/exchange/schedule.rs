//! Install one opt-in daily policy. Never remove or replace another schedule.
use super::super::resource::Step;
use super::{id, observed, Intent, Reply, Session, CONFLICT, IO};
use crate::profile::{Profile, Result};
use crate::providers::{Resource, Storage};
use std::io::{BufRead, Write};

impl<R: BufRead, W: Write> Session<'_, R, W> {
    fn attached(&mut self, buf: &mut Reply, disk: &Resource<'_>, policy: &str) -> Result<bool> {
        let prior = self.disk;
        let v =
            observed(Step::Disk, self.get(buf, disk.kind, disk.read)?)?.ok_or("disk missing")?;
        if let Some(previous) = prior {
            if previous != id(v, "id")? {
                return Err("disk changed during schedule check");
            }
        }
        self.verify(Step::Disk, disk, v)?;
        let Some(policies) = v.get("resourcePolicies") else {
            return Ok(false);
        };
        let mut a = policies.as_array().ok_or(CONFLICT)?;
        if a.len() == 0 {
            return Ok(false);
        }
        let link = a.next().and_then(|s| s.as_str()).ok_or(CONFLICT)?;
        if a.len() != 0
            || !(link == policy
                || link
                    .strip_prefix("https://www.googleapis.com/")
                    .is_some_and(|path| {
                        Some(path) == policy.strip_prefix("https://compute.googleapis.com/")
                    }))
        {
            return Err("another policy is attached to this disk");
        }
        Ok(true)
    }

    pub(super) fn recover_daily(
        &mut self,
        buf: &mut Reply,
        p: &Profile<'_>,
        name: &str,
        ids: [&str; 3],
    ) -> Result<()> {
        let [snapshot, disk, policy] = ids.map(|s| {
            s.parse::<u64>()
                .ok()
                .filter(|v| *v != 0)
                .ok_or("invalid backup identity")
        });
        let (snapshot, disk, policy) = (snapshot?, disk?, policy?);
        let step = Step::DailyDisk(name, snapshot);
        let mut tmp = Storage::EMPTY;
        step.resource(p, None, &mut tmp)?;
        let mut path = [0; 512];
        let url = td_alloc::format_into(
            &mut path,
            format_args!(
                "https://compute.googleapis.com/compute/v1/projects/{}/global/snapshots/{name}",
                p.project()
            ),
        )
        .map_err(|_| IO)?;
        let v = observed(step, self.get(buf, "daily-snapshot", url)?)?
            .ok_or("scheduled snapshot missing")?;
        if super::field(v, "name")? != name
            || super::field(v, "status")? != "READY"
            || id(v, "id")? != snapshot
            || id(v, "sourceDiskId")? != disk
            || id(v, "sourceSnapshotSchedulePolicyId")? != policy
            || v.get("autoCreated").and_then(|v| v.as_bool()) != Some(true)
        {
            return Err(CONFLICT);
        }
        self.snapshot = Some(snapshot);
        self.ensure(buf, p, step, Intent::Reconcile)?;
        writeln!(
            self.output,
            r#"{{"type":"verified","snapshot":"{snapshot}","recovery_disk":"{}-r-{snapshot}"}}"#,
            p.name()
        )
        .map_err(|_| IO)
    }

    pub(super) fn schedule(
        &mut self,
        buf: &mut Reply,
        p: &Profile<'_>,
        days: &str,
        create: bool,
    ) -> Result<()> {
        let days = days.parse::<u16>().map_err(|_| "invalid retention")?;
        let step = Step::Schedule(days);
        let mut d = Storage::EMPTY;
        let mut s = Storage::EMPTY;
        let disk = Step::Disk.resource(p, None, &mut d)?;
        let policy = step.resource(p, None, &mut s)?;
        self.ensure(buf, p, Step::Image, Intent::Read)?;
        let already = self.attached(buf, &disk, policy.read)?;
        self.ensure(
            buf,
            p,
            step,
            if create && !already {
                Intent::Reconcile
            } else {
                Intent::Read
            },
        )?;
        if !already && create && !self.attached(buf, &disk, policy.read)? {
            let mut url = [0; 512];
            let mut data = [0; 512];
            let action = Resource {
                kind: "attach-schedule",
                read: disk.read,
                create: td_alloc::format_into(
                    &mut url,
                    format_args!("{}/addResourcePolicies", disk.read),
                )
                .map_err(|_| IO)?,
                body: td_alloc::format_into(
                    &mut data,
                    format_args!(r#"{{"resourcePolicies":["{}"]}}"#, policy.read),
                )
                .map_err(|_| IO)?,
            };
            self.create(buf, Step::Disk, &action)?;
        }
        if !self.attached(buf, &disk, policy.read)? {
            return Err("snapshot schedule not attached");
        }
        self.ensure(buf, p, step, Intent::Read)?;
        let disk_id = self.disk.ok_or(IO)?;
        let policy_id = self.policy.ok_or(IO)?;
        writeln!(self.output,r#"{{"type":"verified","schedule":"daily","start_utc":"04:00","retention_days":{days},"disk_id":"{disk_id}","policy_id":"{policy_id}"}}"#).map_err(|_|IO)
    }
}
