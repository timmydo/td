//! Report resources outside the fixed deletion set. Never take a URL
//! or delete target from a list or follow a continuation supplied by it.
use super::*;

#[derive(Default)]
pub(super) struct Report {
    web: bool,
    schedule: bool,
    snapshots: usize,
    instant: usize,
    disks: usize,
    versions: usize,
}
impl Report {
    pub(super) fn clear(&self) -> bool {
        !self.web
            && !self.schedule
            && self.snapshots == 0
            && self.instant == 0
            && self.disks == 0
            && self.versions == 0
    }
}
impl fmt::Display for Report {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            r#"{{"web":{},"schedule":{},"snapshots":{},"instant_snapshots":{},"restored_disks":{},"extra_object_versions":{}}}"#,
            self.web, self.schedule, self.snapshots, self.instant, self.disks, self.versions
        )
    }
}

fn list(
    api: &mut Api<'_>,
    url: &str,
    mut visit: impl FnMut(Value<'_>) -> Result<()>,
) -> Result<()> {
    let v = api.require("GET", url, None)?;
    if v.get("nextPageToken").is_some() {
        return Err("incomplete inventory, inspect remaining pages");
    }
    if let Some(items) = v.get("items") {
        let rows = items.as_array().ok_or(DRIFT)?;
        if rows.len() > 100 {
            return Err(DRIFT);
        }
        for item in rows {
            visit(item)?;
        }
    }
    Ok(())
}

// Instant snapshots disappear with their source. The disk ID is
// authoritative even when the provider uses a partial source URL.
pub(super) fn instant(api: &mut Api<'_>, p: &Profile<'_>, disk: u64) -> Result<usize> {
    let mut path = [0; 512];
    let url=render(&mut path,format_args!("{GCE}/{}/zones/{}/instantSnapshots?maxResults=100&fields=nextPageToken,items(name,id,sourceDisk,sourceDiskId)",p.project(),p.zone()))?;
    let mut count = 0;
    list(api, url, |v| {
        let id = number(v, "sourceDiskId")?;
        let name = field(v, "sourceDisk")?.rsplit('/').next().ok_or(DRIFT)?;
        if id == disk || name == p.namespace {
            count += 1;
        }
        Ok(())
    })?;
    Ok(count)
}

pub(super) fn scan(
    p: &Profile<'_>,
    api: &mut Api<'_>,
    disk: u64,
    generation: u64,
) -> Result<Report> {
    let mut buf = Storage::EMPTY;
    let mut present = |step: Step<'_>| -> Result<bool> {
        let r = step.resource(p, None, &mut buf)?;
        Ok(api.send("GET", r.read, None)?.is_some())
    };
    let mut report = Report {
        web: present(Step::Web)?,
        schedule: present(Step::Schedule(1))?,
        instant: instant(api, p, disk)?,
        ..Report::default()
    };
    let mut tmp = [0; 512];
    let project = p.project();
    let zone = p.zone();
    let backup = |name: &str| {
        name.strip_prefix(p.namespace)
            .is_some_and(|tail| tail.starts_with("-backup-"))
    };
    let disk_url = Step::Disk.resource(p, None, &mut buf)?.read;
    let url=render(&mut tmp,format_args!("{GCE}/{project}/global/snapshots?maxResults=100&fields=nextPageToken,items(name,id,sourceDisk,sourceDiskId)"))?;
    list(api, url, |v| {
        if backup(field(v, "name")?)
            || v.get("sourceDisk")
                .and_then(|x| x.as_str())
                .is_some_and(|s| link(s, disk_url))
            || (disk != 0 && v.get("sourceDiskId").is_some() && number(v, "sourceDiskId")? == disk)
        {
            report.snapshots += 1;
        }
        Ok(())
    })?;
    let url=render(&mut tmp,format_args!("{GCE}/{project}/zones/{zone}/disks?maxResults=100&fields=nextPageToken,items(name,id,sourceSnapshot)"))?;
    let mut found = false;
    list(api, url, |v| {
        let name = field(v, "name")?;
        if name == p.namespace {
            if found || number(v, "id")? != disk {
                return Err(DRIFT);
            }
            found = true;
        } else if backup(name)
            || name
                .strip_prefix(p.namespace)
                .is_some_and(|tail| tail.starts_with("-r-"))
            || v.get("sourceSnapshot")
                .and_then(|s| s.as_str())
                .and_then(|s| s.rsplit('/').next())
                .is_some_and(backup)
        {
            report.disks += 1;
        }
        Ok(())
    })?;
    if found != (disk != 0) {
        return Err(DRIFT);
    }
    let url = render(
        &mut tmp,
        format_args!(
            "{GCS}/{}/o?versions=true&maxResults=100&fields=nextPageToken,items(name,generation)",
            p.bucket()
        ),
    )?;
    let mut live = false;
    list(api, url, |v| {
        if field(v, "name")?.strip_suffix(".tar.gz") == Some(p.image())
            && number(v, "generation")? == generation
            && !live
        {
            live = true;
        } else {
            report.versions += 1;
        }
        Ok(())
    })?;
    if live != (generation != 0) {
        return Err(DRIFT);
    }
    Ok(report)
}
