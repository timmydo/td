//! Install one daily policy and observe its copies. Never remove or replace
//! a schedule, a disk or a snapshot.
use super::super::resource::{Step, DAILY_COPIES};
use super::{field, id, observed, Intent, Reply, Session, CONFLICT, IO};
use crate::profile::{name, Profile, Result};
use crate::providers::{Resource, Storage};
use std::fmt;
use std::io::{BufRead, Write};
use std::time::{SystemTime, UNIX_EPOCH};
use td_json::arena::Value;

/// Past this age the newest copy means that the schedule missed a day.
const STALE_SECONDS: i64 = 2 * 24 * 3600;
/// How far ahead of this computer a provider timestamp may be.
const SKEW_SECONDS: i64 = 300;
const OTHER: &str = "another policy is attached to this disk";
const MALFORMED: &str = "malformed snapshot record";
const CLOCK: &str = "snapshot time is in the future, check this clock";
/// td-net admits exactly this query.
const NEWEST: &str = "orderBy=creationTimestamp%20desc&maxResults=100&fields=nextPageToken,items(name,id,status,creationTimestamp,sourceDiskId,sourceSnapshotSchedulePolicyId,autoCreated)";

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
            return Err(OTHER);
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

    /// Create the daily policy when it is absent and attach it. An existing
    /// policy or attachment is only compared, never changed.
    pub(super) fn schedule(&mut self, buf: &mut Reply, p: &Profile<'_>) -> Result<()> {
        let mut d = Storage::EMPTY;
        let mut s = Storage::EMPTY;
        let mut a = Storage::EMPTY;
        let disk = Step::Disk.resource(p, None, &mut d)?;
        let policy = Step::Schedule.resource(p, None, &mut s)?;
        self.ensure(buf, p, Step::Image, Intent::Read)?;
        let already = self.attached(buf, &disk, policy.read)?;
        self.ensure(
            buf,
            p,
            Step::Schedule,
            if already {
                Intent::Read
            } else {
                Intent::Reconcile
            },
        )?;
        if !already && !self.attached(buf, &disk, policy.read)? {
            let action = Step::AttachSchedule.resource(p, None, &mut a)?;
            self.create(buf, Step::Disk, &action)?;
        }
        if !self.attached(buf, &disk, policy.read)? {
            return Err("snapshot schedule not attached");
        }
        self.ensure(buf, p, Step::Schedule, Intent::Read)?;
        let disk_id = self.disk.ok_or(IO)?;
        let policy_id = self.policy.ok_or(IO)?;
        writeln!(self.output,r#"{{"type":"verified","schedule":"daily","start_utc":"04:00","retention_days":{DAILY_COPIES},"disk_id":"{disk_id}","policy_id":"{policy_id}"}}"#).map_err(|_|IO)
    }

    pub(super) fn schedule_status(&mut self, buf: &mut Reply, p: &Profile<'_>) -> Result<()> {
        self.ensure(buf, p, Step::Image, Intent::Read)?;
        let backup = self.backup(buf, p)?;
        let healthy = backup.warning.is_none();
        let kind = if healthy { "verified" } else { "alert" };
        writeln!(self.output, r#"{{"type":"{kind}","backup":{backup}}}"#).map_err(|_| IO)?;
        if healthy {
            Ok(())
        } else {
            Err("daily backup alert")
        }
    }

    /// What the provider holds of the planned backup. A refused, malformed
    /// or different answer is a finding here, so that `status` can still
    /// report the machine. Over td-net that covers every failed request,
    /// since it does not tell a refusal from a lost reply. Only a broken
    /// pipe exchange, which can carry no further line, is an error.
    pub(super) fn backup<'b>(&mut self, buf: &'b mut Reply, p: &Profile<'_>) -> Result<Backup<'b>> {
        match self.newest(buf, p) {
            Err(IO) => Err(IO),
            Err(why) => Ok(Backup {
                state: if matches!(why, CONFLICT | OTHER) {
                    "drift"
                } else {
                    "unknown"
                },
                warning: Some(why),
                disk: self.disk,
                policy: self.policy,
                newest: None,
            }),
            found => found,
        }
    }

    fn newest<'b>(&mut self, buf: &'b mut Reply, p: &Profile<'_>) -> Result<Backup<'b>> {
        let mut storage = Storage::EMPTY;
        let mut s = Storage::EMPTY;
        let disk = Step::Disk.resource(p, None, &mut storage)?;
        let policy = Step::Schedule.resource(p, None, &mut s)?;
        if !self.attached(buf, &disk, policy.read)? {
            return Ok(Backup {
                state: "missing",
                warning: Some("no daily snapshot schedule on this disk, see apply forge schedule"),
                disk: self.disk,
                policy: None,
                newest: None,
            });
        }
        let v =
            observed(Step::Schedule, self.get(buf, policy.kind, policy.read)?)?.ok_or(CONFLICT)?;
        self.verify(Step::Schedule, &policy, v)?;
        let since = created(v)?;
        let disk_id = self.disk.ok_or(MALFORMED)?;
        let policy_id = self.policy.ok_or(MALFORMED)?;
        let mut path = [0; 512];
        let url = td_alloc::format_into(
            &mut path,
            format_args!(
                "https://compute.googleapis.com/compute/v1/projects/{}/global/snapshots?{NEWEST}",
                p.project()
            ),
        )
        .map_err(|_| "snapshot list URL too long")?;
        let list = observed(Step::Schedule, self.get(buf, "daily-snapshots", url)?)?
            .ok_or("snapshot list unavailable")?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_secs()).ok())
            .ok_or(CLOCK)?;
        let newest = latest(list, disk_id, policy_id)?
            .map(|(name, id, at)| Ok((name, id, age(now, at)?)))
            .transpose()?;
        let (state, warning) = match newest {
            Some((_, _, age)) if age <= STALE_SECONDS => ("current", None),
            Some(_) => (
                "stale",
                Some("newest daily snapshot is older than two days"),
            ),
            None if age(now, since)? <= STALE_SECONDS => ("pending", None),
            None => (
                "stale",
                Some("no daily snapshot two days after the schedule was made"),
            ),
        };
        Ok(Backup {
            state,
            warning,
            disk: Some(disk_id),
            policy: Some(policy_id),
            newest,
        })
    }
}

/// `newest` is the snapshot's name, its ID and its age in seconds.
pub(super) struct Backup<'a> {
    pub(super) state: &'static str,
    pub(super) warning: Option<&'static str>,
    disk: Option<u64>,
    policy: Option<u64>,
    newest: Option<(&'a str, u64, i64)>,
}

impl fmt::Display for Backup<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            r#"{{"state":"{}","retention_days":{DAILY_COPIES}"#,
            self.state
        )?;
        for (key, id) in [("disk_id", self.disk), ("policy_id", self.policy)] {
            if let Some(id) = id {
                write!(out, r#","{key}":"{id}""#)?;
            }
        }
        if let Some((name, id, age)) = self.newest {
            write!(
                out,
                r#","newest":{{"name":"{name}","id":"{id}","age_hours":{}}}"#,
                age / 3600
            )?;
        }
        if let Some(why) = self.warning {
            write!(out, r#","warning":"{why}""#)?;
        }
        out.write_str("}")
    }
}

/// Google writes seconds, an optional fraction and a zone.
fn created(v: Value<'_>) -> Result<i64> {
    let text = field(v, "creationTimestamp")?;
    let bytes = text.as_bytes();
    if !(20..=35).contains(&bytes.len())
        || bytes.get(10) != Some(&b'T')
        || bytes.get(16) != Some(&b':')
        || !bytes
            .iter()
            .all(|b| b.is_ascii_digit() || b"-:.+TZ".contains(b))
    {
        return Err(MALFORMED);
    }
    td_civil::parse_rfc3339(text).ok_or(MALFORMED)
}

fn age(now: i64, at: i64) -> Result<i64> {
    let age = now.checked_sub(at).ok_or(MALFORMED)?;
    if age < -SKEW_SECONDS {
        return Err(CLOCK);
    }
    Ok(age.max(0))
}

/// The newest finished copy this policy made of this disk. The order asked
/// for only matters past one page: a list in another order could make a
/// copy look older or missing, never newer than it is.
fn latest(list: Value<'_>, disk: u64, policy: u64) -> Result<Option<(&str, u64, i64)>> {
    let mut best: Option<(&str, u64, i64)> = None;
    let mut rows = 0;
    // A lookup in anything but an object finds nothing, which is no answer.
    list.as_object().ok_or(MALFORMED)?;
    if let Some(items) = list.get("items") {
        for v in items.as_array().ok_or(MALFORMED)? {
            rows += 1;
            if rows > 100 {
                return Err(MALFORMED);
            }
            v.as_object().ok_or(MALFORMED)?;
            let auto = match v.get("autoCreated") {
                None => false,
                Some(b) => b.as_bool().ok_or(MALFORMED)?,
            };
            if !auto
                || id(v, "sourceDiskId")? != disk
                || id(v, "sourceSnapshotSchedulePolicyId")? != policy
            {
                continue;
            }
            match field(v, "status")? {
                "READY" => (),
                "CREATING" | "UPLOADING" | "DELETING" | "FAILED" => continue,
                _ => return Err(MALFORMED),
            }
            let label = field(v, "name")?;
            if !name(label, 63) {
                return Err(MALFORMED);
            }
            let (snapshot, at) = (id(v, "id")?, created(v)?);
            if best.is_none_or(|(_, _, prior)| at > prior) {
                best = Some((label, snapshot, at));
            }
        }
    }
    if best.is_none() && list.get("nextPageToken").is_some() {
        return Err("no daily snapshot among the project's newest 100");
    }
    Ok(best)
}
