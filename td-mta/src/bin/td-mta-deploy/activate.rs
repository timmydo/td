//! Production cutover. A positively closed writer fence is required to rewind
//! the database. Once writers might have been admitted, recover forward.
#[cfg(test)]
use crate::common::set;
use crate::common::{child_in, fmt_in, owned_in, require_in, set_in};
use crate::{
    common::{durable, require, Host},
    isolation,
    physical::{Recovery, MAIL, PGDATA, SYSTEM},
    probes::Probes,
    service_database::{self, Passwords, ROLES},
    space,
    target::HostConfig,
    R,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use td_json::Json;

#[path = "activation_binaries.rs"]
pub(crate) mod binaries;
#[path = "activation_config.rs"]
mod config;
#[path = "activation_database.rs"]
mod database;
#[path = "activation_fence.rs"]
mod fence;
#[path = "activation_recover.rs"]
mod recover;
#[path = "activation_release.rs"]
mod release;
#[path = "activation_retire.rs"]
mod retire;
#[path = "activation_transport.rs"]
mod transport;

pub(crate) use binaries::{discard_nars, selected_store, BACKUP_DROPIN, BINARIES_DROPIN};
pub(crate) use config::RESULTS as CONVERGE_RESULTS;

const OP: &str = "/var/lib/td-mta-operator";
const RELEASES: &str = "/opt/td-mta/lib/td-mta/releases";
const ACTIVE: &str = "/opt/td-mta/bin/td-mta";
pub(crate) const FENCE: &str = "/var/lib/td-mta-operator/deployment-fence";
const PERMIT: &str = "/run/td-mta-deployment-primary.permit";
const UNIT_DIR: &str = "/etc/systemd/system";
const PG: &str = "td-mta-postgres.service";
pub(crate) const PROFILES: &[&str] = &["frontend", "receive", "relay", "migadu"];
const ACME: &str = "td-mta-acme-production.service";
const UNITS: &[&str] = &[
    "td-mta-frontend.service",
    "td-mta-receive.service",
    "td-mta-relay.service",
    "td-mta-migadu.service",
    ACME,
];
const SHARED_RESTORED: &str = "shared release verified against current primary";
/// The fence --recover refuses by its kind: no rerun finishes it.
pub(crate) const NO_FENCE: &str = "the fenced job's operation never holds a deployment fence";
/// The refusals whose outcome names the command that follows.
pub(crate) const MIGRATES: &str = "this release migrates the database, which cannot be rolled back";
pub(crate) const INSIDE_WINDOW: &str = "all rollback material is inside its 7-day window: run td-mta/deploy --retire-rollback --irreversible after rollback_retire_not_before";
/// How every refusal of early retirement for want of a backup begins.
pub(crate) const NO_BACKUP: &str = "no ready scheduled backup newer than";
/// The job key that asks for early retirement, and the receipt's record
/// of the mode a retirement ran in.
pub(crate) const RETIRE_ALL: &str = "retire_all";
pub(crate) const RETIRE_MODE: &str = "rollback_retire_mode";
const SELECTED: &str = "SELECT encode(version_id,'hex') FROM td_mta.config_selection";

fn now() -> R<f64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64())
}

fn field<'a>(json: &'a Json, key: &str) -> R<&'a str> {
    json.get(key)
        .and_then(Json::as_str)
        .ok_or_else(|| "missing or invalid text field".into())
}
fn uint(json: &Json, key: &str) -> R<u64> {
    json.get(key)
        .and_then(Json::as_u64)
        .ok_or_else(|| "missing or invalid integer field".into())
}
fn lower_hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}
fn numbered_name(s: &str, prefix: &str) -> bool {
    s.strip_prefix(prefix)
        .is_some_and(|n| n.len() == 8 && n.bytes().all(|b| b.is_ascii_alphanumeric()))
}
fn read_bytes(admission: &td_alloc::Alloc, mut file: File, bound: u64) -> R<Vec<u8>> {
    use std::io::Read;
    let size = file.metadata()?.len();
    require(size <= bound, "file exceeds deployment size limit")?;
    let mut bytes = td_alloc::with_capacity_in(admission, usize::try_from(size)?)?;
    let mut chunk = [0; 8192];
    loop {
        let used = match file.read(&mut chunk) {
            Ok(0) => return Ok(bytes),
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        let length = bytes
            .len()
            .checked_add(used)
            .ok_or("deployment file size")?;
        require(
            u64::try_from(length)? <= bound,
            "file exceeds deployment size limit",
        )?;
        td_alloc::extend_from_slice_in(
            admission,
            &mut bytes,
            chunk.get(..used).ok_or("read count")?,
        )?;
    }
}
fn read_json(admission: &td_alloc::Alloc, path: &Path, bound: u64) -> R<Json> {
    crate::parse_json_mut(
        admission,
        &mut read_bytes(admission, File::open(path)?, bound)?,
    )
}
fn remove_file(path: &Path) -> R<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}
fn sync_dir(path: &Path) -> R<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}
fn create_file(path: &Path, mode: u32) -> R<File> {
    Ok(OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)?)
}
fn name(path: &Path) -> R<&str> {
    path.file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "invalid filename".into())
}
fn parent(path: &Path) -> R<&Path> {
    path.parent()
        .ok_or_else(|| "missing parent directory".into())
}
/// Whether the job authorised the migration of its revision to schema
/// `target`: it is irreversible and names that target and revision.
pub(crate) fn authorised(job: &Json, target: u64) -> bool {
    job.get("irreversible").and_then(Json::as_bool) == Some(true)
        && job.get("schema_target").and_then(Json::as_u64) == Some(target)
        && job.get("revision").and_then(Json::as_str).is_some()
        && job.get("authorised_revision").and_then(Json::as_str)
            == job.get("revision").and_then(Json::as_str)
}

/// The migration refusal: what migrates, and the command that
/// authorises exactly it, which the launcher's `migration` reads.
pub(crate) fn migrates(
    admission: &td_alloc::Alloc,
    before: u64,
    target: u64,
    identities: bool,
    revision: &str,
) -> R<String> {
    let identities = if identities {
        ", isolating the service identities"
    } else {
        ""
    };
    let what = match (target == before, identities.is_empty()) {
        (true, true) => fmt_in(
            admission,
            format_args!("schema {before} unchanged; grants change"),
        )?,
        (true, false) => fmt_in(
            admission,
            format_args!("schema {before} unchanged{identities}"),
        )?,
        (false, _) => fmt_in(
            admission,
            format_args!("schema {before} to {target}{identities}"),
        )?,
    };
    fmt_in(admission, format_args!(
        "{MIGRATES} ({what}): run td-mta/deploy --irreversible --schema-target {target} --revision {revision}"
    ))
}

fn start_receipt(admission: &td_alloc::Alloc, path: &Path, record: &Json) -> R<()> {
    // The per-host activation lock serializes the existence check and publish.
    require_in(
        admission,
        !path.try_exists()?,
        "job already has an activation receipt",
    )?;
    durable(admission, path, record)
}

fn parse_output(admission: &td_alloc::Alloc, out: &std::process::Output) -> R<Json> {
    crate::parse_json(admission, &out.stdout)
}

pub(super) struct Deployment<'host> {
    pub(super) host: &'host Host,
    pub(super) work: PathBuf,
    pub(super) previous: PathBuf,
    pub(super) isolated: bool,
    pub(super) isolation_change: bool,
    pub(super) plan: Option<Json>,
    candidate: PathBuf,
    record: Json,
    receipt: PathBuf,
    budget: Duration,
    old_version: u64,
    epoch: String,
    selected: String,
    passwords: Option<Passwords>,
    builder: release::Builder,
    probes: Probes,
    timers: Vec<String>,
    drops: Vec<PathBuf>,
    record_listeners: bool,
    window: Option<Instant>,
    fence_owned: bool,
    admitting: bool,
    pg_stopped: bool,
    socket_fence: bool,
    dropins_started: bool,
    cold: PathBuf,
    original: PathBuf,
    /// The job whose deployment fence `--recover` finishes; else this one.
    fence_owner: Option<PathBuf>,
}

pub(super) fn run(host: &Host, work: &Path, job: Json, mode: &str) -> R<()> {
    let admission = host.admission();
    let config = HostConfig::load(admission)?;
    let mut bytes = [0; 66];
    let mut input = File::open("/proc/sys/kernel/hostname")?;
    let mut used = 0;
    while let Some(rest) = bytes.get_mut(used..).filter(|rest| !rest.is_empty()) {
        match std::io::Read::read(&mut input, rest) {
            Ok(0) => break,
            Ok(n) => used += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    require_in(
        admission,
        used < bytes.len()
            && std::str::from_utf8(bytes.get(..used).ok_or("hostname length")?)?.trim()
                == config.host_name
            && host.out(host.cmd("id").arg("-u"))? == "0",
        "the controller must run as root on the host host.json's host_name names",
    )?;

    host.select_tools(binaries::selected(admission)?);
    let job = match mode {
        "rollback" => {
            recover::rollback_job(admission, job, Path::new(OP), work, Path::new(RELEASES))?
        }
        "restore-shared-services" => recover::restore_job(admission, job, Path::new(OP), work)?,
        _ => job,
    };
    let mut deployment = Deployment::new(
        host,
        child_in(
            admission,
            Path::new(""),
            work.to_str().ok_or("invalid operator workspace")?,
        )?,
        job,
        &config,
        mode == "recover",
    )?;
    // Reserve the job's receipt under the host lock. A repeated invocation
    // must leave the original event and recovery evidence intact.
    start_receipt(admission, &deployment.receipt, &deployment.record)?;
    let result = match mode {
        "refresh-notifications" => deployment.refresh_notifications(),
        "restore-shared-services" => deployment.restore_shared_services(),
        "activate" | "rollback" => deployment.execute(),
        "postgres-binaries" => deployment.postgres_binaries(),
        "postgres-to-debian" => deployment.postgres_to_debian(),
        "retire-rollback" => deployment.retire_rollback(),
        "recover" => deployment.recover(),
        "converge-config" => deployment.converge_config(),
        _ => Err("unknown deployment operation".into()),
    };
    if let Err(ref error) = result {
        let report = record_failure(host, &deployment.receipt, &mut deployment.record, &**error);
        if let Err(report) = report {
            eprintln!("td-mta-deploy: could not record the failed deployment: {report}");
        }
    }
    result
}

fn record_failure(
    host: &Host,
    receipt: &Path,
    record: &mut Json,
    error: &dyn std::error::Error,
) -> R<()> {
    host.begin_compensation();
    let admission = host.admission();
    update_receipt(admission, receipt, record, |candidate| {
        set_in(
            admission,
            candidate,
            "error",
            Json::Str(fmt_in(admission, format_args!("{error}"))?),
        )?;
        append_event(admission, candidate, now()?, "deployment failed")?;
        Ok(())
    })?;
    writeln!(io::stdout().lock(), "deployment failed")?;
    Ok(())
}

pub(crate) fn after_recovery(
    admission: &td_alloc::Alloc,
    primary: R<()>,
    cleanup: R<()>,
    context: &str,
) -> R<()> {
    match (primary, cleanup) {
        (Err(first), Err(second)) => {
            match fmt_in(admission, format_args!("{first}; {context}: {second}")) {
                Ok(both) => Err(both.into()),
                Err(_) => {
                    eprintln!("td-mta-deploy: {context}: {second}");
                    Err(first)
                }
            }
        }
        (result, later) => result.and(later),
    }
}

pub(crate) fn integer(admission: &td_alloc::Alloc, value: impl std::fmt::Display) -> R<Json> {
    Ok(Json::Num(fmt_in(admission, format_args!("{value}"))?))
}

pub(crate) fn timestamp(admission: &td_alloc::Alloc, stamp: f64) -> R<Json> {
    if !stamp.is_finite() {
        return Ok(Json::Null);
    }
    let suffix = if stamp.fract() == 0.0 { ".0" } else { "" };
    Ok(Json::Num(td_alloc::format_in(
        admission,
        format_args!("{stamp}{suffix}"),
    )?))
}

fn update_receipt(
    admission: &td_alloc::Alloc,
    receipt: &Path,
    record: &mut Json,
    change: impl FnOnce(&mut Json) -> R<()>,
) -> R<()> {
    let mut candidate = crate::common::copy_json_in(admission, record)?;
    change(&mut candidate)?;
    let mut published = false;
    let result = crate::common::write_durable_state(admission, receipt, &mut published, |file| {
        Ok(writeln!(file, "{candidate}")?)
    });
    if published {
        *record = candidate;
    }
    result
}

fn append_event(
    admission: &td_alloc::Alloc,
    record: &mut Json,
    stamp: f64,
    message: &str,
) -> R<Json> {
    if record.get("status").is_none() {
        return Err("receipt status missing".into());
    }
    let Some(Json::Arr(events)) = record.get_mut("events") else {
        return Err("receipt events missing".into());
    };
    td_alloc::reserve_vec(admission, events, 1)?;
    let status = Json::Str(td_alloc::string_in(admission, message)?);
    let mut entry = td_alloc::with_capacity_in(admission, 2)?;
    td_alloc::push_in(admission, &mut entry, timestamp(admission, stamp)?)?;
    td_alloc::push_in(
        admission,
        &mut entry,
        Json::Str(td_alloc::string_in(admission, message)?),
    )?;
    td_alloc::push_in(admission, events, Json::Arr(entry))?;
    Ok(std::mem::replace(
        record.get_mut("status").ok_or("receipt status missing")?,
        status,
    ))
}

fn record_event(
    admission: &td_alloc::Alloc,
    receipt: &Path,
    record: &mut Json,
    stamp: f64,
    message: &str,
) -> R<()> {
    let previous = append_event(admission, record, stamp, message)?;
    let mut published = false;
    let result = crate::common::write_durable_state(admission, receipt, &mut published, |file| {
        Ok(writeln!(file, "{record}")?)
    });
    if !published {
        *record.get_mut("status").ok_or("receipt status missing")? = previous;
        if let Some(Json::Arr(events)) = record.get_mut("events") {
            events.pop();
        }
    }
    result
}

impl<'host> Deployment<'host> {
    fn new(
        host: &'host Host,
        work: PathBuf,
        mut job: Json,
        config: &HostConfig,
        recover: bool,
    ) -> R<Self> {
        let admission = host.admission();
        let basename = name(&work)?;
        require_in(
            admission,
            work.parent() == Some(Path::new(OP)) && numbered_name(basename, "deploy-"),
            "operator workspace",
        )?;
        for key in ["revision", "previous", "tree", "main", "controller"] {
            require_in(
                admission,
                lower_hex(field(&job, key)?, 40),
                "invalid pinned revision",
            )?;
        }
        let release = |key| -> R<PathBuf> {
            child_in(
                admission,
                Path::new(RELEASES),
                &td_alloc::format_in(admission, format_args!("git-{}/td-mta", field(&job, key)?))?,
            )
        };
        let previous = release("previous")?;
        let candidate = release("revision")?;
        let seconds = uint(&job, "budget")?;
        require_in(admission, (1..=3600).contains(&seconds), "invalid window")?;
        set_in(
            admission,
            &mut job,
            "status",
            Json::Str(td_alloc::string_in(admission, "preflight")?),
        )?;
        set_in(
            admission,
            &mut job,
            "started",
            timestamp(admission, now()?)?,
        )?;
        set_in(admission, &mut job, "events", Json::Arr(Vec::new()))?;
        // A recovery removes the partial install its job left.
        let isolated = !(recover && isolation::partial(host.admission())?)
            && isolation::installed(host.admission())?;
        let builder = release::Builder::new(host.admission(), config)?;
        Ok(Self {
            host,
            previous,
            candidate,
            budget: Duration::from_secs(seconds),
            record: job,
            cold: child_in(admission, &work, "candidate-pgdata")?,
            original: child_in(admission, &work, "original-pgdata")?,
            receipt: child_in(admission, &work, "receipt.json")?,
            work,
            isolated,
            isolation_change: false,
            plan: None,
            old_version: 0,
            epoch: String::new(),
            selected: String::new(),
            passwords: None,
            builder,
            probes: Probes::new(
                admission,
                &td_alloc::Budget::root_in(
                    admission,
                    crate::probes::SAMPLE_BYTES,
                    crate::probes::SAMPLE_ALLOCATIONS,
                )?,
                &config.public_name,
            )?,
            timers: Vec::new(),
            drops: Vec::new(),
            record_listeners: false,
            window: None,
            fence_owned: false,
            admitting: false,
            pg_stopped: false,
            socket_fence: false,
            dropins_started: false,
            fence_owner: None,
        })
    }

    fn retain<const N: usize>(&mut self, fields: [(&str, Json); N]) -> R<()> {
        let admission = self.host.admission();
        update_receipt(admission, &self.receipt, &mut self.record, |candidate| {
            for (key, value) in fields {
                set_in(admission, candidate, key, value)?;
            }
            Ok(())
        })
    }

    fn event(&mut self, message: &str) -> R<f64> {
        let stamp = now()?;
        record_event(
            self.host.admission(),
            &self.receipt,
            &mut self.record,
            stamp,
            message,
        )?;
        writeln!(io::stdout().lock(), "{message}")?;
        Ok(stamp)
    }

    fn wait(&self, seconds: u64, reason: &str, mut predicate: impl FnMut() -> R<bool>) -> R<()> {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(seconds) {
            self.host.remaining()?;
            if predicate()? {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(200));
        }
        Err(fmt_in(self.host.admission(), format_args!("{reason} timeout"))?.into())
    }

    /// The permanent host settings every activation and PostgreSQL switch
    /// ensures: the readiness jobs and the journal's size bound.
    fn host_settings(&mut self) -> R<()> {
        let admission = self.host.admission();
        crate::readiness::prepare(self.host)?;
        let cap = crate::journald::ensure(self.host)?;
        self.retain([("journal_cap", Json::Str(owned_in(admission, cap.name())?))])?;
        if cap != crate::journald::Cap::Unchanged {
            self.event(&fmt_in(
                admission,
                format_args!("journal bound {}: {}", cap.name(), crate::journald::DROPIN),
            )?)?;
        }
        Ok(())
    }

    fn rolling_back(&self) -> bool {
        field(&self.record, "mode").ok() == Some("rollback")
    }

    fn journal_identity(&mut self) -> R<()> {
        let old = self.native(&self.previous, "schema-inspect", &[], &[], Login::Owner)?;
        self.epoch = owned_in(self.host.admission(), field(&old, "store_epoch")?)?;
        self.old_version = uint(&old, "schema_version")?;
        self.selected = self.sql("owner", SELECTED, &[], false)?;
        require(lower_hex(&self.selected, 32), "selected configuration")
    }

    fn execute(&mut self) -> R<()> {
        require(
            !Path::new(FENCE).try_exists()?,
            "unfinished deployment fence: run td-mta/deploy --recover",
        )?;
        require(
            fs::canonicalize(ACTIVE)? == self.previous,
            "production release changed",
        )?;
        self.check_source()?;
        self.socket_preflight()?;
        self.host_settings()?;
        self.journal_identity()?;
        self.config(&self.previous, &[], self.isolated)?;
        // Before the build: host.json's public_name must verify now. A
        // rollback leaves a release that may be failing: it records that.
        let live = self
            .healthy(&self.previous)
            .and_then(|()| self.probes.probe(self.host.admission(), "smtp"))
            .and_then(|()| self.probes.probe(self.host.admission(), "jmap"));
        match live {
            Err(e) if self.rolling_back() => set_in(
                self.host.admission(),
                &mut self.record,
                "live_unhealthy",
                Json::Str(fmt_in(self.host.admission(), format_args!("{e}"))?),
            )?,
            other => other?,
        }
        if self.previous == self.candidate {
            self.event("already deployed and healthy")?;
            return Ok(());
        }
        self.event("building pinned revision")?;
        self.build()?;
        self.plan = self.classify()?;
        let scoped = self.has_service_grants();
        require(
            scoped || !self.isolated,
            "candidate does not support isolated services",
        )?;
        self.isolation_change = scoped && !self.isolated;
        set_in(
            self.host.admission(),
            &mut self.record,
            "isolation_change",
            self.isolation_change.into(),
        )?;
        set_in(
            self.host.admission(),
            &mut self.record,
            "store_epoch",
            Json::Str(owned_in(self.host.admission(), &self.epoch)?),
        )?;
        if scoped {
            service_database::grant_sql(self.service_grants()?)?;
            let passwords = service_database::passwords(self.isolation_change)?;
            isolation::provision(self.host, &passwords)?;
            self.passwords = Some(passwords);
            self.hba_file()?;
        }
        let migrate = self.needs_migration()?;
        let target = self
            .plan
            .as_ref()
            .map(|plan| uint(plan, "target"))
            .transpose()?
            .unwrap_or(self.old_version);
        self.retain([
            (
                "schema_before",
                integer(self.host.admission(), self.old_version)?,
            ),
            ("schema_after", integer(self.host.admission(), target)?),
            (
                "epoch",
                Json::Str(owned_in(self.host.admission(), &self.epoch)?),
            ),
            (
                "config",
                Json::Str(owned_in(self.host.admission(), &self.selected)?),
            ),
        ])?;
        // A migration (schema, service identities or grants) is undone only
        // by restoring the recovery copy it takes first, losing later mail:
        // the job must say so. The receipt names the schema change.
        require(
            !migrate || !self.rolling_back(),
            "the release rolled back to would migrate the database: deploy a forward fix",
        )?;
        // Measured before the authorisation is judged, so the run that
        // names the migration records in free_space whether it fits.
        let fits = if migrate {
            self.free_space(space::Job::Migration, space::Sizes::default())
        } else {
            Ok(())
        };
        if migrate && !authorised(&self.record, target) {
            // A shortage is in free_space already; a failed measure is not.
            if let Err(error) = &fits {
                if self.record.get("free_space").is_none() {
                    set_in(
                        self.host.admission(),
                        &mut self.record,
                        "free_space_error",
                        Json::Str(td_alloc::format_in(
                            self.host.admission(),
                            format_args!("{error}"),
                        )?),
                    )?;
                }
            }
            return Err(migrates(
                self.host.admission(),
                self.old_version,
                target,
                self.isolation_change,
                field(&self.record, "revision")?,
            )?
            .into());
        }
        fits?;
        let mut recovery = None;
        let result = self.cutover(migrate, &mut recovery);
        let result = if result.is_err() {
            self.host.begin_compensation();
            let rollback = if self.admitting {
                Ok(())
            } else {
                self.rollback()
            };
            let admission = if self.admitting {
                self.finish_admission()
            } else {
                Ok(())
            };
            after_recovery(
                self.host.admission(),
                result,
                admission.and(rollback),
                "cutover recovery",
            )
        } else {
            result
        };
        self.host.deadline(None);
        let logs = self.finish_probes("listener-samples.json");
        if logs.is_err() {
            self.host.begin_compensation();
        }
        let close = if let Some(recovery) = recovery.as_mut() {
            recovery.close(self)
        } else {
            Ok(())
        };
        if close.is_err() {
            self.host.begin_compensation();
        }
        let cleanup = self.cleanup(true);
        result.and(logs).and(close).and(cleanup)
    }

    /// Run a fenced operation that keeps the live release. A failure before
    /// writer admission runs `restore`; once admission began it recovers
    /// forward on whatever is selected.
    fn guarded<S>(
        &mut self,
        state: &mut S,
        operation: impl FnOnce(&mut Self, &mut S) -> R<()>,
        restore: impl FnOnce(&mut Self, &mut S) -> R<()>,
    ) -> R<()> {
        let result = operation(self, state);
        let result = if result.is_err() {
            self.host.begin_compensation();
            let restore = if self.admitting {
                Ok(())
            } else {
                restore(self, state)
            };
            let admission = if self.admitting {
                self.finish_admission()
            } else {
                Ok(())
            };
            after_recovery(
                self.host.admission(),
                result,
                admission.and(restore),
                "fenced-operation recovery",
            )
        } else {
            result
        };
        self.host.deadline(None);
        let logs = self.finish_probes("listener-samples.json");
        if logs.is_err() {
            self.host.begin_compensation();
        }
        let cleanup = self.cleanup(true);
        result.and(logs).and(cleanup)
    }

    /// The free space `job` needs, measured as root on this host and
    /// recorded in the receipt; a short filesystem refuses before the job
    /// writes anything ("Free space for copies").
    fn free_space(&mut self, job: space::Job, sizes: space::Sizes) -> R<()> {
        let host = self.host;
        let admission = self.host.admission();
        let run = |args: &[&str]| -> R<(Option<i32>, String)> {
            let (program, rest) = args.split_first().ok_or("empty command")?;
            let output = host.exec(
                host.cmd(program).args(rest),
                &[],
                Duration::from_secs(40),
                false,
            )?;
            Ok((
                output.status.code(),
                td_alloc::string_in(admission, std::str::from_utf8(&output.stdout)?.trim())?,
            ))
        };
        let verdicts = space::measure(admission, job, sizes, &run)?;
        set_in(
            admission,
            &mut self.record,
            "free_space",
            space::json(admission, &verdicts)?,
        )?;
        match space::refusal(admission, job, &verdicts)? {
            Some(message) => Err(message.into()),
            None => Ok(()),
        }
    }

    /// A fresh verified base backup on the recovery volume for `trial`,
    /// removed afterwards whatever happens.
    fn rehearsal(&mut self, trial: impl FnOnce(&mut Self, &mut Recovery) -> R<()>) -> R<()> {
        let admission = self.host.admission();
        let mut copy = Recovery::new(self)?;
        let result = (|| -> R<()> {
            self.retain([(
                "recovery",
                Json::Str(owned_in(
                    admission,
                    copy.work.to_str().ok_or("recovery path")?,
                )?),
            )])?;
            copy.base_backup(self)?;
            trial(self, &mut copy)
        })();
        if result.is_err() {
            self.host.begin_compensation();
        }
        let close = copy.close(self);
        if close.is_err() {
            self.host.begin_compensation();
        }
        // Unlike an activation's, a rehearsal's base backup is evidence of
        // nothing later.
        let base = child_in(self.host.admission(), &copy.work, "base").and_then(|base| {
            if base.try_exists()? {
                fs::remove_dir_all(base)?;
            }
            Ok(())
        });
        result.and(close).and(base)
    }

    /// Root, replication, marker and every login of the live release reach
    /// the writable trial behind the holder `ns`.
    fn qualify_trial(&self, ns: &[String]) -> R<()> {
        self.wait(40, "rehearsal startup", || self.ready_db(ns))?;
        require(
            self.sql("owner", "SELECT pg_is_in_recovery()", ns, false)? == "f",
            "writable rehearsal",
        )?;
        let identity = self.sql("replication", "IDENTIFY_SYSTEM", ns, false)?;
        require(
            identity.split('|').next() == Some(SYSTEM),
            "rehearsal replication identity",
        )?;
        require(
            self.sql("marker", "SELECT 1", ns, false)? == "1",
            "rehearsal marker login",
        )?;
        self.config(&self.previous, ns, self.isolated)
    }

    fn cutover(&mut self, migration: bool, recovery: &mut Option<Recovery>) -> R<()> {
        let admission = self.host.admission();
        if migration {
            *recovery = Some(Recovery::new(self)?);
            let path = recovery
                .as_ref()
                .ok_or("missing recovery")?
                .work
                .to_str()
                .ok_or("recovery path")?;
            self.retain([("recovery", Json::Str(owned_in(admission, path)?))])?;
            self.event("online backup and migration rehearsal")?;
            recovery.as_mut().ok_or("missing recovery")?.prepare(self)?;
            self.copy_cold(true)?;
        } else {
            self.config(&self.candidate, &[], self.isolated)?;
        }
        // A rollback may start from listeners that are down.
        self.prepare_fence(!self.rolling_back(), migration)?;
        self.fence(false, migration)?;
        if let Some(copy) = recovery.as_mut() {
            self.migrate(copy)?;
        } else {
            self.config(&self.candidate, &[], self.isolated)?;
        }
        if self.isolation_change {
            isolation::transfer_clocks(self.host, true)?;
            self.dropins_started = true;
            isolation::install(self.host)?;
            self.isolated = true;
            isolation::verify(self.host, false)?;
        }
        self.switch(&self.candidate)?;
        self.admit()?;
        self.wait(240, "ACME lease recovery", || self.acme_online())?;
        self.config(&self.candidate, &[], self.isolated)?;
        self.healthy(&self.candidate)?;
        require(self.active_timers()? == self.timers, "timer set changed")?;
        self.event("verified deployment")?;
        Ok(())
    }

    fn refresh_notifications(&mut self) -> R<()> {
        require(
            self.isolated && !Path::new(FENCE).try_exists()?,
            "refreshing notifications needs the isolated service identities and no deployment fence",
        )?;
        require(
            self.previous == self.candidate && fs::canonicalize(ACTIVE)? == self.previous,
            "refreshing notifications keeps the live release",
        )?;
        isolation::prepare_notifications(self.host)?;
        self.event("notifications refreshed")?;
        Ok(())
    }

    /// The identity cutover `restore_of` names, which `restore_job` chose
    /// and checked, back to the shared identities on the same primary.
    fn restore_shared_services(&mut self) -> R<()> {
        let admission = self.host.admission();
        let cutover = PathBuf::from(owned_in(admission, field(&self.record, "restore_of")?)?);
        let original = read_json(
            admission,
            &child_in(admission, &cutover, "receipt.json")?,
            1024 * 1024,
        )?;
        require(
            original.get("isolation_change").and_then(Json::as_bool) == Some(true)
                && field(&original, "revision")? == field(&self.record, "revision")?
                && field(&original, "previous")? == field(&self.record, "previous")?,
            "incorrect cutover receipt",
        )?;
        require(
            self.isolated,
            "shared service identities are already selected",
        )?;
        require(
            !Path::new(FENCE).try_exists()? && fs::canonicalize(ACTIVE)? == self.candidate,
            "active release or identity state changed",
        )?;
        self.check_source()?;
        self.journal_identity()?;
        require(
            self.epoch == field(&original, "store_epoch")?,
            "rollback database identity",
        )?;
        let result = reverse_identities(self);
        if result.is_err() {
            self.host.begin_compensation();
        }
        self.host.deadline(None);
        let logs = self.finish_probes("shared-rollback-listeners.json");
        if logs.is_err() {
            self.host.begin_compensation();
        }
        let cleanup = self.cleanup(false);
        result.and(logs).and(cleanup)
    }

    fn cleanup(&self, primary: bool) -> R<()> {
        if Path::new(FENCE).try_exists()? {
            return Ok(());
        }
        if primary {
            if self.cold.try_exists()? {
                fs::remove_dir_all(&self.cold)?;
            }
            remove_file(Path::new(PERMIT))?;
        }
        for path in &self.drops {
            remove_file(path)?;
        }
        if !self.drops.is_empty() {
            self.host
                .run(self.host.cmd("systemctl").arg("daemon-reload"))?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Login<'a> {
    Owner,
    Runtime,
    Service(&'a str),
}

// Reversing identity isolation selects binaries and service logins on the
// current database. No operation in this interface can replace the primary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Writers {
    Unfenced,
    Fenced,
    Opening,
}

trait SharedRollback {
    fn qualify_previous(&mut self) -> R<()>;
    fn close_writers(&mut self) -> R<()>;
    fn select_shared(&mut self) -> R<()>;
    fn restore_isolated(&mut self) -> R<()>;
    fn finish_opening(&mut self) -> R<()>;
    fn recovery_state(&mut self) -> Writers;
}

fn reverse_identities(host: &mut impl SharedRollback) -> R<()> {
    host.qualify_previous()?;
    let result = host.close_writers().and_then(|()| host.select_shared());
    if result.is_err() {
        match host.recovery_state() {
            Writers::Unfenced => (),
            Writers::Opening => host.finish_opening()?,
            Writers::Fenced => {
                if let Err(error) = host.restore_isolated() {
                    if host.recovery_state() == Writers::Opening {
                        host.finish_opening()?;
                    }
                    return Err(error);
                }
            }
        }
    }
    result
}

impl SharedRollback for Deployment<'_> {
    fn qualify_previous(&mut self) -> R<()> {
        self.config(&self.previous, &[], false)
    }
    fn close_writers(&mut self) -> R<()> {
        self.prepare_fence(false, false)?;
        self.fence(true, false)
    }
    fn select_shared(&mut self) -> R<()> {
        isolation::transfer_clocks(self.host, false)?;
        isolation::rollback(self.host)?;
        self.isolated = false;
        self.config(&self.previous, &[], false)?;
        self.switch(&self.previous)?;
        self.admit()?;
        self.wait(240, "restored ACME lease", || self.acme_online())?;
        self.healthy(&self.previous)?;
        require(self.active_timers()? == self.timers, "rollback timer set")?;
        self.event(SHARED_RESTORED)?;
        Ok(())
    }
    fn restore_isolated(&mut self) -> R<()> {
        isolation::install(self.host)?;
        self.isolated = true;
        self.config(&self.candidate, &[], true)?;
        self.switch(&self.candidate)?;
        self.admit()?;
        self.wait(240, "isolated ACME lease", || self.acme_online())?;
        self.healthy(&self.candidate)
    }
    fn finish_opening(&mut self) -> R<()> {
        self.finish_admission()
    }
    fn recovery_state(&mut self) -> Writers {
        self.host.begin_compensation();
        if self.admitting {
            Writers::Opening
        } else if self.fence_owned {
            Writers::Fenced
        } else {
            Writers::Unfenced
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_migration_runs_only_with_its_own_schema_target_and_revision() {
        let job = |text: &str| td_json::parse(text).unwrap();
        assert!(authorised(
            &job(
                r#"{"revision":"a","authorised_revision":"a","irreversible":true,"schema_target":7}"#
            ),
            7
        ));
        for refused in [
            r#"{"revision":"a","authorised_revision":"a","irreversible":true,"schema_target":6}"#,
            r#"{"revision":"a","authorised_revision":"b","irreversible":true,"schema_target":7}"#,
            r#"{"revision":"a","irreversible":true,"schema_target":7}"#,
            r#"{"irreversible":true,"schema_target":7}"#,
            r#"{"revision":"a","authorised_revision":"a","irreversible":true}"#,
            r#"{"revision":"a","authorised_revision":"a","irreversible":false,"schema_target":7}"#,
            r#"{"revision":"a","authorised_revision":"a","schema_target":7}"#,
            r#"{"revision":"a","authorised_revision":"a","irreversible":true,"schema_target":"7"}"#,
        ] {
            assert!(!authorised(&job(refused), 7), "{refused}");
        }
    }

    struct Reversal {
        transitions: Vec<&'static str>,
        fault: Option<&'static str>,
        writers: Writers,
    }
    impl Reversal {
        fn new(fault: Option<&'static str>) -> Self {
            Self {
                transitions: Vec::new(),
                fault,
                writers: Writers::Unfenced,
            }
        }
        fn step(&mut self, step: &'static str) -> R<()> {
            self.transitions.push(step);
            if self.fault == Some(step) {
                return Err("injected fault".into());
            }
            Ok(())
        }
    }
    impl SharedRollback for Reversal {
        fn qualify_previous(&mut self) -> R<()> {
            self.step("qualify shared on current data")
        }
        fn close_writers(&mut self) -> R<()> {
            self.step("install fence")?;
            self.writers = Writers::Fenced;
            self.step("stop services")
        }
        fn select_shared(&mut self) -> R<()> {
            self.step("select shared")?;
            self.writers = Writers::Opening;
            self.step("start and verify shared")
        }
        fn restore_isolated(&mut self) -> R<()> {
            self.step("select and verify isolated")
        }
        fn finish_opening(&mut self) -> R<()> {
            self.step("finish admission on selected release")
        }
        fn recovery_state(&mut self) -> Writers {
            self.writers
        }
    }

    #[test]
    fn failures_report_the_forward_and_recovery_errors_with_the_cleanup_allowance() -> R<()> {
        let tmp = td_fs::TempDir::new("deploy-compensation-receipt")?;
        let path = tmp.path().join("receipt.json");
        let host = Host::new(td_alloc::Alloc::new(0));
        let primary = fmt_in(host.admission(), format_args!("forward work")).map(drop);
        assert!(primary
            .as_ref()
            .is_err_and(|e| crate::common::allocation_error(&**e)));
        host.begin_compensation();
        let error = after_recovery(
            host.admission(),
            primary,
            Err("writer restart failed".into()),
            "restore",
        )
        .unwrap_err();
        let mut record = td_json::parse(r#"{"status":"fenced","events":[]}"#)?;
        start_receipt(host.admission(), &path, &record)?;
        record_failure(&host, &path, &mut record, &*error)?;
        assert_eq!(read_json(host.admission(), &path, 4096)?, record);
        let message = field(&record, "error")?;
        assert!(
            message.ends_with("; restore: writer restart failed"),
            "{message}"
        );
        assert_eq!(field(&record, "status")?, "deployment failed");
        Ok(())
    }

    #[test]
    fn retry_keeps_cutover_evidence() -> R<()> {
        let temp = td_fs::TempDir::new("deployment-retry")?;
        let path = temp.path().join("receipt.json");
        let initial = td_json::parse(
            r#"{"isolation_change":true,"store_epoch":"old","events":[],"status":"ready"}"#,
        )?;
        crate::tests::admitted(|admission| {
            start_receipt(admission, &path, &initial).inspect_err(|_| assert!(!path.exists()))
        });
        assert!(start_receipt(&crate::tests::UNLIMITED, &path, &Json::Null).is_err());
        assert_eq!(read_json(&crate::tests::UNLIMITED, &path, 4096)?, initial);
        let mut record = initial.clone();
        crate::tests::admitted(|admission| {
            record_event(admission, &path, &mut record, 3.0, "opened")
                .inspect_err(|_| assert_eq!(record, initial))
        });
        assert_eq!(record.get("status").and_then(Json::as_str), Some("opened"));
        assert_eq!(
            record
                .get("events")
                .and_then(Json::as_arr)
                .map(<[Json]>::len),
            Some(1)
        );
        assert_eq!(read_json(&crate::tests::UNLIMITED, &path, 4096)?, record);
        let blocked = temp.path().join("blocked");
        fs::create_dir(&blocked)?;
        let prior = record.clone();
        assert!(record_event(
            &crate::tests::UNLIMITED,
            &blocked,
            &mut record,
            4.0,
            "unpublished"
        )
        .is_err());
        assert_eq!(record, prior);
        assert_eq!(std::fs::read_dir(temp.path())?.count(), 2);
        for nonfinite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(timestamp(&td_alloc::Alloc::new(0), nonfinite)?, Json::Null);
        }
        assert!(update_receipt(
            &crate::tests::UNLIMITED,
            &blocked,
            &mut record,
            |candidate| {
                set_in(
                    &crate::tests::UNLIMITED,
                    candidate,
                    "staged",
                    Json::Bool(true),
                )
            }
        )
        .is_err());
        assert_eq!(record, prior);
        crate::tests::admitted(|admission| {
            update_receipt(admission, &path, &mut record, |candidate| {
                set_in(admission, candidate, "staged", Json::Bool(true))
            })
            .inspect_err(|_| assert_eq!(record, prior))
        });
        assert_eq!(record.get("staged"), Some(&Json::Bool(true)));
        assert_eq!(read_json(&crate::tests::UNLIMITED, &path, 4096)?, record);
        Ok(())
    }

    #[test]
    fn shared_rollback_qualifies_and_reopens_current_primary() {
        let mut host = Reversal::new(None);
        reverse_identities(&mut host).unwrap();
        assert_eq!(
            host.transitions,
            [
                "qualify shared on current data",
                "install fence",
                "stop services",
                "select shared",
                "start and verify shared"
            ]
        );
        assert_eq!(host.writers, Writers::Opening);
    }

    #[test]
    fn incompatible_previous_release_leaves_writers_open() {
        let mut host = Reversal::new(Some("qualify shared on current data"));
        assert!(reverse_identities(&mut host).is_err());
        assert_eq!(host.transitions, ["qualify shared on current data"]);
        assert_eq!(host.writers, Writers::Unfenced);
    }

    #[test]
    fn partial_shared_rollback_reinstalls_scoped_release_before_admission() {
        for fault in ["stop services", "select shared"] {
            let mut host = Reversal::new(Some(fault));
            assert!(reverse_identities(&mut host).is_err());
            assert_eq!(host.transitions.last(), Some(&"select and verify isolated"));
        }
        let mut host = Reversal::new(Some("start and verify shared"));
        assert!(reverse_identities(&mut host).is_err());
        assert_eq!(
            host.transitions.last(),
            Some(&"finish admission on selected release")
        );
        assert!(!host.transitions.contains(&"select and verify isolated"));
    }
}
