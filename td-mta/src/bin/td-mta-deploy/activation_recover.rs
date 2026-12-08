//! `--recover`: a job whose controller died, or failed, inside its writer
//! fence, finished or rolled back from what the host and the job's
//! directory hold, as its controller would have. Once writer admission
//! began it recovers forward on the selected release. Before that it
//! restores what the job replaced: a switch's source PostgreSQL, an
//! activation's original primary (the data directory the migration kept
//! whole beside the candidate) and previous release; a shared-service
//! restore, which changes no data, it completes.
use super::*;
use crate::common::{child_in, fmt_in, owned_in, set_in};
use fence::{open_socket, LiveSocket, PG_FENCE};

pub(super) const OPENING: &str = "opening writers";
const SEALED: &str = "exact recovery point verified";
const FAILED: &str = "deployment failed";
const FENCING: &str = "fencing";
const VERIFIED: &str = "verified deployment";
/// The record of a shared-service restore run by hand in its cutover's
/// directory, before restores were jobs of their own.
const SHARED: &str = "shared-rollback.json";
const RECEIPT_BOUND: u64 = 1024 * 1024;
/// In the fenced job's directory once a recovery chose to roll it back:
/// a later recovery never goes forward on what that one half restored.
const DECIDED: &str = "recover-rollback";

/// What the fenced job left.
#[derive(Debug, PartialEq)]
pub(super) enum Interrupted {
    /// Writer admission began: recover forward on what is selected.
    Admitting,
    /// A PostgreSQL switch or return before admission.
    Switch,
    /// An activation before admission; `stopped` once its migration may
    /// have stopped the primary or swapped its data directory.
    Activation { stopped: bool },
    /// A shared-service restore before admission.
    Shared,
}

/// The messages of a receipt's `events`, in order.
pub(super) fn messages<'a>(admission: &td_alloc::Alloc, receipt: &'a Json) -> R<Vec<&'a str>> {
    let mut out = Vec::new();
    for event in receipt
        .get("events")
        .and_then(Json::as_arr)
        .ok_or("receipt events missing")?
    {
        let message = event
            .as_arr()
            .and_then(|row| row.get(1))
            .and_then(Json::as_str)
            .ok_or("receipt event")?;
        td_alloc::push_in(admission, &mut out, message)?;
    }
    Ok(out)
}

/// The last step a job took: its failure is not one.
pub(super) fn last_step<'a>(events: &[&'a str]) -> Option<&'a str> {
    events.iter().rev().find(|e| **e != FAILED).copied()
}

/// The fenced job's state, from its operation (`mode`; a shared-service
/// restore is `restore-shared-services`), its events, whether it closed
/// the database socket fence and whether that fence's file is still there.
/// As in `open_writer_fences`, admission began once `opening writers` was
/// the last step and the first fence it removes, the socket's, is gone;
/// the deployment fence is there, or recovery would not be classifying.
/// Once a recovery decided to roll the job back (`decided`) it stays so.
pub(super) fn classify(
    mode: &str,
    events: &[&str],
    socket_fence: bool,
    pg_fence: bool,
    decided: bool,
) -> R<Interrupted> {
    if !decided && last_step(events) == Some(OPENING) && socket_fence && !pg_fence {
        return Ok(Interrupted::Admitting);
    }
    Ok(match mode {
        "restore-shared-services" => Interrupted::Shared,
        "activate" | "rollback" => Interrupted::Activation {
            stopped: events.contains(&SEALED),
        },
        "postgres-binaries" | "postgres-to-debian" => Interrupted::Switch,
        _ => return Err(crate::activate::NO_FENCE.into()),
    })
}

/// A job directory's record: a shared-service restore's when there is
/// one, since it can run only after its deployment ended; else the job's.
fn record_of(admission: &td_alloc::Alloc, dir: &Path) -> R<Option<(Json, bool)>> {
    let shared = child_in(admission, dir, SHARED)?;
    if shared.try_exists()? {
        return Ok(Some((read_json(admission, &shared, RECEIPT_BOUND)?, true)));
    }
    let receipt = child_in(admission, dir, "receipt.json")?;
    if !receipt.try_exists()? {
        return Ok(None);
    }
    Ok(Some((
        read_json(admission, &receipt, RECEIPT_BOUND)?,
        false,
    )))
}

/// A recovery records the job it adopted. Follow older recoveries to the
/// original owner of the decision, candidate directory and recovery copy.
fn cleanup_owner(
    admission: &td_alloc::Alloc,
    op: &Path,
    work: &Path,
    mut job: PathBuf,
    mut receipt: Json,
) -> R<(PathBuf, Json)> {
    let mut visited = Vec::new();
    while let Some(owner) = receipt.get("recovered_job") {
        let path = Path::new(owner.as_str().ok_or("invalid recovered job")?);
        require(
            path.parent() == Some(op)
                && name(path).is_ok_and(|n| numbered_name(n, "deploy-"))
                && path != work
                && path != job
                && !visited.iter().any(|previous: &PathBuf| previous == path),
            "invalid recovered job",
        )?;
        require(
            fs::symlink_metadata(path)?.is_dir(),
            "invalid recovered job",
        )?;
        let owner = PathBuf::from(owned_in(admission, path.to_str().ok_or("job path")?)?);
        let (record, _) =
            record_of(admission, &owner)?.ok_or("the recovered job has no receipt")?;
        td_alloc::push_in(admission, &mut visited, job)?;
        job = owner;
        receipt = record;
    }
    Ok((job, receipt))
}

/// The most recently started job, other than `exclude`, whose record
/// `want` accepts; unless `strict`, unreadable records are passed over.
fn latest(
    admission: &td_alloc::Alloc,
    op: &Path,
    exclude: &Path,
    strict: bool,
    want: impl Fn(&Json) -> R<bool>,
) -> R<Option<(PathBuf, Json, bool)>> {
    let mut found: Option<(PathBuf, Json, bool, f64)> = None;
    for entry in fs::read_dir(op)? {
        let dir = entry?.path();
        if dir == exclude || !name(&dir).is_ok_and(|n| numbered_name(n, "deploy-")) {
            continue;
        }
        let record = match record_of(admission, &dir) {
            Ok(Some(record)) => record,
            Ok(None) => continue,
            Err(e) if strict || crate::common::allocation_error(&*e) => return Err(e),
            Err(_) => continue,
        };
        let (record, shared) = record;
        // A record without a start time predates these controllers.
        let Some(started) = record.get("started").and_then(Json::as_f64) else {
            continue;
        };
        let wanted = match want(&record) {
            Ok(wanted) => wanted,
            Err(e) if strict || crate::common::allocation_error(&*e) => return Err(e),
            Err(_) => false,
        };
        if wanted && found.as_ref().is_none_or(|f| started > f.3) {
            found = Some((dir, record, shared, started));
        }
    }
    Ok(found.map(|(dir, record, shared, _)| (dir, record, shared)))
}

/// `--rollback`: `job` (live release in `previous`) becomes the activation
/// of the release replaced by the latest activation or rollback in `op`
/// that installed the live one, verified or kept once writers returned,
/// which must have migrated nothing.
pub(super) fn rollback_job(
    admission: &td_alloc::Alloc,
    mut job: Json,
    op: &Path,
    work: &Path,
    releases: &Path,
) -> R<Json> {
    let live = owned_in(admission, field(&job, "previous")?)?;
    let (dir, last) = installed(admission, op, work, &live)?
        .ok_or("no retained activation installed the live release: nothing to roll back")?;
    require(
        last.get("isolation_change").and_then(Json::as_bool) != Some(true),
        "the latest activation isolated the service identities: run td-mta/deploy --restore-shared-services",
    )?;
    require(
        last.get("recovery").is_none() && uint(&last, "schema_before")? == uint(&last, "schema_after")?,
        "the latest activation migrated the database, which a binary rollback cannot undo: deploy a forward fix",
    )?;
    let target = owned_in(admission, field(&last, "previous")?)?;
    require(lower_hex(&target, 40), "invalid recorded previous release")?;
    let stamp = child_in(
        admission,
        releases,
        &fmt_in(
            admission,
            format_args!("git-{target}/deployment-inputs.json"),
        )?,
    )?;
    require(
        stamp.try_exists()?,
        "the release rolled back to is no longer retained",
    )?;
    let stamp = read_json(admission, &stamp, RECEIPT_BOUND)?;
    require(
        field(&stamp, "revision")? == target,
        "retained release provenance",
    )?;
    let tree = owned_in(admission, field(&stamp, "tree")?)?;
    set_in(admission, &mut job, "revision", Json::Str(target))?;
    set_in(admission, &mut job, "tree", Json::Str(tree))?;
    set_in(
        admission,
        &mut job,
        "rollback_of",
        Json::Str(owned_in(admission, dir.to_str().ok_or("job path")?)?),
    )?;
    Ok(job)
}

/// `--restore-shared-services`: `job` (live release in `revision`) returns
/// from the identity cutover, the latest activation or rollback in `op`
/// that installed the live release, which must be the one that isolated
/// the identities and one no restore has returned from yet. Its
/// receipt's `previous` becomes the job's, as `restore_of` names it.
pub(super) fn restore_job(
    admission: &td_alloc::Alloc,
    mut job: Json,
    op: &Path,
    work: &Path,
) -> R<Json> {
    let live = owned_in(admission, field(&job, "revision")?)?;
    let (dir, last) = installed(admission, op, work, &live)?
        .ok_or("no retained activation installed the live release: nothing to restore")?;
    require(
        last.get("isolation_change").and_then(Json::as_bool) == Some(true),
        "the activation that installed the live release did not isolate the service identities: the shared identities return only from the identity cutover while its release is live",
    )?;
    require(
        !restored(admission, op, work, &dir)?,
        "a restore already returned from this identity cutover",
    )?;
    let previous = owned_in(admission, field(&last, "previous")?)?;
    require(
        lower_hex(&previous, 40),
        "invalid recorded previous release",
    )?;
    set_in(admission, &mut job, "previous", Json::Str(previous))?;
    set_in(
        admission,
        &mut job,
        "restore_of",
        Json::Str(owned_in(admission, dir.to_str().ok_or("job path")?)?),
    )?;
    Ok(job)
}

/// Whether a restore verified the shared identities from `cutover`: a
/// restore run by hand in its directory, or a restore or recovery job
/// naming it.
fn restored(admission: &td_alloc::Alloc, op: &Path, exclude: &Path, cutover: &Path) -> R<bool> {
    let verified =
        |record: &Json| -> R<bool> { Ok(messages(admission, record)?.contains(&SHARED_RESTORED)) };
    let beside = child_in(admission, cutover, SHARED)?;
    if beside.try_exists()? && verified(&read_json(admission, &beside, RECEIPT_BOUND)?)? {
        return Ok(true);
    }
    let named = cutover.to_str().ok_or("job path")?;
    Ok(latest(admission, op, exclude, false, |record| {
        Ok(record.get("restore_of").and_then(Json::as_str) == Some(named) && verified(record)?)
    })?
    .is_some())
}

/// The latest activation or rollback whose `revision` is `live` and that
/// left it selected: verified, or kept once its writers returned. Its
/// deployment's own receipt, not a later shared-service restore's record.
fn installed(
    admission: &td_alloc::Alloc,
    op: &Path,
    exclude: &Path,
    live: &str,
) -> R<Option<(PathBuf, Json)>> {
    let mut found: Option<(PathBuf, Json, f64)> = None;
    for entry in fs::read_dir(op)? {
        let dir = entry?.path();
        if dir == exclude || !name(&dir).is_ok_and(|n| numbered_name(n, "deploy-")) {
            continue;
        }
        let path = child_in(admission, &dir, "receipt.json")?;
        // Unreadable or legacy records install nothing this can verify.
        let Some(record) = crate::common::optional(read_json(admission, &path, RECEIPT_BOUND))?
        else {
            continue;
        };
        let Some(started) = record.get("started").and_then(Json::as_f64) else {
            continue;
        };
        let Some(events) = crate::common::optional(messages(admission, &record))? else {
            continue;
        };
        let kept = events.contains(&VERIFIED)
            || (events.contains(&OPENING) && record.get("rollback").is_none());
        if matches!(
            record.get("mode").and_then(Json::as_str),
            None | Some("rollback")
        ) && record.get("revision").and_then(Json::as_str) == Some(live)
            && kept
            && found.as_ref().is_none_or(|f| started > f.2)
        {
            found = Some((dir, record, started));
        }
    }
    Ok(found.map(|(dir, record, _)| (dir, record)))
}

/// Whether a record could still hold the deployment fence: it recorded
/// `fencing` and, since, neither began admission nor recorded an end.
pub(super) fn holds_fence(admission: &td_alloc::Alloc, record: &Json) -> R<bool> {
    let events = messages(admission, record)?;
    let Some(fenced) = events.iter().rposition(|e| *e == FENCING) else {
        return Ok(false);
    };
    let admitted = events.iter().skip(fenced).any(|e| *e == OPENING);
    let ended = ["rollback", "recovery_status", "listeners_up_utc"]
        .iter()
        .any(|key| record.get(key).is_some());
    Ok(!admitted && !ended)
}

/// The job directory the deployment fence names, and whether it was
/// inferred. A fence that names no job directory (its controller died
/// while writing it) belongs to the most recent job that still holds a
/// fence; a job that began admission wrote its fence long before. None
/// such: no controller left this fence, and recovery stops.
pub(super) fn owner(
    admission: &td_alloc::Alloc,
    fence: &str,
    op: &Path,
    exclude: &Path,
) -> R<(PathBuf, bool)> {
    let named = fence.trim();
    if !named.is_empty() {
        let path = PathBuf::from(owned_in(admission, named)?);
        if path.parent() == Some(op)
            && name(&path).is_ok_and(|n| numbered_name(n, "deploy-"))
            && path.is_dir()
        {
            return Ok((path, false));
        }
    }
    latest(admission, op, exclude, true, |record| {
        holds_fence(admission, record)
    })?
    .map(|(dir, _, _)| (dir, true))
    .ok_or_else(|| "the deployment fence names no job, and no job still holds one".into())
}

/// Whether a record's last step left an admission unfinished: a finished
/// rollback, admission recovery or admission records its end.
pub(super) fn unfinished_admission(admission: &td_alloc::Alloc, record: &Json) -> R<bool> {
    let ended = ["rollback", "recovery_status", "listeners_up_utc"]
        .iter()
        .any(|key| record.get(key).is_some());
    Ok(!ended && last_step(&messages(admission, record)?) == Some(OPENING))
}

/// The original primary back in place of a migrated or half-swapped one,
/// as `rollback` puts it; whether it moved anything.
pub(super) fn swap_back(pgdata: &Path, original: &Path, unreleased: &Path) -> R<bool> {
    if !original.try_exists()? {
        // Never swapped, or already swapped back.
        return Ok(false);
    }
    if pgdata.try_exists()? {
        require(
            !unreleased.try_exists()?,
            "a migrated and an unreleased primary both exist beside the original",
        )?;
        fs::rename(pgdata, unreleased)?;
    }
    fs::rename(original, pgdata)?;
    sync_dir(parent(pgdata)?)?;
    sync_dir(parent(original)?)?;
    Ok(true)
}

/// A job's recorded timer set.
fn timers(admission: &td_alloc::Alloc, record: &Json) -> R<Vec<String>> {
    let mut out = Vec::new();
    for timer in record
        .get("timers")
        .and_then(Json::as_arr)
        .ok_or("the fenced job recorded no timers")?
    {
        td_alloc::push_in(
            admission,
            &mut out,
            owned_in(admission, timer.as_str().ok_or("timer")?)?,
        )?;
    }
    Ok(out)
}

// An existing fence keeps the decision for the next rollback. Once writers are
// open, an earlier failure must still release the original job's resources.
fn finish_recovery(
    host: &Host,
    fence: &Path,
    decided: &Path,
    primary: R<()>,
    mut clear: impl FnMut() -> R<()>,
) -> R<()> {
    let mut clean = || -> R<()> {
        if fence.try_exists()? {
            return Ok(());
        }
        clear()?;
        remove_file(decided)
    };
    if primary.is_err() {
        host.begin_compensation();
    }
    let admission = host.admission();
    let mut cleanup = clean();
    if cleanup
        .as_ref()
        .is_err_and(|e| crate::common::allocation_error(&**e))
    {
        host.begin_compensation();
        if !std::ptr::eq(admission, host.admission()) {
            cleanup = after_recovery(
                host.admission(),
                cleanup,
                clean(),
                "retrying recovery cleanup",
            );
        }
    }
    after_recovery(
        host.admission(),
        primary,
        cleanup,
        "clearing recovery artifacts",
    )
}

fn clear_conditions(
    admission: &td_alloc::Alloc,
    units: &Path,
    reload: impl FnOnce() -> R<()>,
) -> R<()> {
    for entry in fs::read_dir(units)? {
        let dir = entry?.path();
        if !name(&dir).is_ok_and(|n| n.starts_with("td-mta-") && n.ends_with(".d")) {
            continue;
        }
        for file in ["98-td-mta-deploy-fence.conf", "98-td-mta-deploy-boot.conf"] {
            let path = child_in(admission, &dir, file)?;
            remove_file(&path)?;
        }
    }

    // An interrupted cleanup may already have removed the last drop-in.
    reload()
}

impl Deployment<'_> {
    pub(super) fn recover(&mut self) -> R<()> {
        let admission = self.host.admission();
        let fence = match File::open(FENCE) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            other => Some(String::from_utf8(read_bytes(admission, other?, 4096)?)?),
        };
        let Some(fence) = fence else {
            return self.recover_unfenced();
        };
        let (job, inferred) = owner(admission, &fence, Path::new(OP), &self.work)?;
        if inferred {
            // Named, so that admission checks the fence as its own.
            let staged = child_in(admission, Path::new(OP), ".deployment-fence.recover")?;
            remove_file(&staged)?;
            let mut file = create_file(&staged, 0o600)?;
            writeln!(file, "{}", job.to_str().ok_or("job path")?)?;
            file.sync_all()?;
            fs::rename(&staged, FENCE)?;
            sync_dir(Path::new(OP))?;
        }
        let (receipt, shared) =
            record_of(admission, &job)?.ok_or("the fenced job has no receipt")?;
        let mode = if shared {
            "restore-shared-services"
        } else {
            receipt
                .get("mode")
                .and_then(Json::as_str)
                .unwrap_or("activate")
        };
        let events = messages(admission, &receipt)?;
        // Every migration and switch closes the socket; nothing else does.
        let socket_fence = match mode {
            "restore-shared-services" => false,
            "activate" | "rollback" => receipt.get("recovery").is_some(),
            _ => true,
        };
        let pg_fence = Path::new(PG_FENCE).try_exists()?;
        let decided = child_in(admission, &job, DECIDED)?;
        let state = classify(mode, &events, socket_fence, pg_fence, decided.try_exists()?)?;
        self.adopt(&job, &receipt)?;
        if state != Interrupted::Admitting && !decided.try_exists()? {
            create_file(&decided, 0o600)?.sync_all()?;
            sync_dir(&job)?;
        }
        self.event(&fmt_in(
            admission,
            format_args!("recovering {} {mode}: {state:?}", job.display()),
        )?)?;
        self.socket_fence = pg_fence;
        self.fence_owned = true;
        // A primary may start inside the fence only with the permit.
        let boot = child_in(
            admission,
            Path::new(UNIT_DIR),
            &fmt_in(admission, format_args!("{PG}.d/98-td-mta-deploy-boot.conf"))?,
        )?;
        if boot.try_exists()? {
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .mode(0o600)
                .open(PERMIT)?
                .sync_all()?;
        }
        // After a reboot the fence kept the primary down; a switch's
        // restore and a migration's swap-back start it themselves.
        if matches!(
            state,
            Interrupted::Admitting
                | Interrupted::Shared
                | Interrupted::Activation { stopped: false }
        ) {
            self.host
                .run(self.host.cmd("systemctl").args(["start", PG]))?;
            self.wait(25, "fenced primary start", || self.ready_db(&[]))?;
            self.fenced_start()?;
        }
        let forward = state == Interrupted::Admitting;
        let result = match state {
            Interrupted::Admitting => self.recover_admission(),
            Interrupted::Switch => self.listen().and_then(|()| self.recover_switch(&receipt)),
            Interrupted::Activation { stopped } => self
                .listen()
                .and_then(|()| self.recover_activation(&job, &receipt, stopped)),
            Interrupted::Shared => self
                .listen()
                .and_then(|()| self.recover_shared(&job, &receipt)),
        };
        // A failure before admission leaves the fence for the next run.
        if result.is_err() {
            self.host.begin_compensation();
        }
        let result = if result.is_err() && self.admitting && !forward {
            let recovered = self.finish_admission();
            after_recovery(
                self.host.admission(),
                result,
                recovered,
                "writer admission recovery",
            )
        } else {
            result
        };
        self.host.deadline(None);
        let logs = self.finish_probes("listener-samples.json");
        if logs.is_err() {
            self.host.begin_compensation();
        }
        let result = after_recovery(
            self.host.admission(),
            result,
            logs,
            "recording listener samples",
        );
        finish_recovery(self.host, Path::new(FENCE), &decided, result, || {
            self.clear_leftovers(&job, &receipt)
        })?;
        self.event("recovered")?;
        Ok(())
    }

    /// No deployment fence: the latest job that fenced its writers, if
    /// its controller stopped inside admission, which removes that fence
    /// before it starts the services.
    fn recover_unfenced(&mut self) -> R<()> {
        let admission = self.host.admission();
        let fenced = latest(admission, Path::new(OP), &self.work, false, |r| {
            let events = messages(admission, r)?;
            Ok(events.contains(&FENCING) || events.contains(&OPENING))
        })?;
        if let Some((job, receipt, _)) = fenced {
            if unfinished_admission(admission, &receipt)? {
                let (job, receipt) =
                    cleanup_owner(admission, Path::new(OP), &self.work, job, receipt)?;
                self.adopt(&job, &receipt)?;
                self.event(&fmt_in(
                    admission,
                    format_args!("recovering {}: its admission", job.display()),
                )?)?;
                let decided = child_in(admission, &job, DECIDED)?;
                let result = self.recover_admission();
                finish_recovery(self.host, Path::new(FENCE), &decided, result, || {
                    self.clear_leftovers(&job, &receipt)
                })?;
                self.event("recovered")?;
                return Ok(());
            }
        }
        // A socket fence alone outlived the admission that removed the
        // deployment fence: reopened only over the production primary.
        if Path::new(PG_FENCE).try_exists()? {
            self.check_source()?;
            open_socket(&mut LiveSocket(self.host))?;
            self.event("database socket reopened")?;
        }
        self.healthy(&fs::canonicalize(ACTIVE)?)?;
        // What a controller that died before fencing left: every
        // candidate copy is dead under the lock without a fence.
        for entry in fs::read_dir(OP)? {
            let dir = entry?.path();
            if name(&dir).is_ok_and(|n| numbered_name(n, "deploy-")) {
                let decided = child_in(admission, &dir, DECIDED)?;
                if decided.try_exists()? {
                    let (receipt, _) = record_of(admission, &dir)?
                        .ok_or("the recovery decision has no job receipt")?;
                    finish_recovery(self.host, Path::new(FENCE), &decided, Ok(()), || {
                        self.clear_leftovers(&dir, &receipt)
                    })?;
                    continue;
                }
                let cold = child_in(admission, &dir, "candidate-pgdata")?;
                if cold.try_exists()? {
                    fs::remove_dir_all(&cold)?;
                }
            }
        }
        if let Some((job, receipt, _)) =
            latest(admission, Path::new(OP), &self.work, false, |_| Ok(true))?
        {
            let (job, receipt) = cleanup_owner(admission, Path::new(OP), &self.work, job, receipt)?;
            self.clear_leftovers(&job, &receipt)?;
        }
        self.event("nothing to recover")?;
        Ok(())
    }

    /// The fenced job's timers and fence become this job's.
    fn adopt(&mut self, job: &Path, receipt: &Json) -> R<()> {
        let admission = self.host.admission();
        self.timers = timers(admission, receipt)?;
        let mut recorded = Vec::new();
        for timer in &self.timers {
            td_alloc::push_in(
                admission,
                &mut recorded,
                Json::Str(owned_in(admission, timer)?),
            )?;
        }
        set_in(admission, &mut self.record, "timers", Json::Arr(recorded))?;
        set_in(
            admission,
            &mut self.record,
            "recovered_job",
            Json::Str(owned_in(admission, job.to_str().ok_or("job path")?)?),
        )?;
        self.fence_owner = Some(PathBuf::from(owned_in(
            admission,
            job.to_str().ok_or("job path")?,
        )?));
        Ok(())
    }

    fn listen(&mut self) -> R<()> {
        self.probes.start(self.host.admission(), false)?;
        self.record_listeners = true;
        Ok(())
    }

    /// Forward, as the controller's own admission recovery does. Recorded
    /// first, so that a recovery dying here is itself recovered forward.
    fn recover_admission(&mut self) -> R<()> {
        self.event(OPENING)?;
        self.admitting = true;
        self.finish_admission()
    }

    /// Before admission: the original primary, swapped back if the
    /// migration had stopped it, the identity settings this job installed
    /// removed, and the previous release selected and admitted.
    fn recover_activation(&mut self, job: &Path, receipt: &Json, stopped: bool) -> R<()> {
        let admission = self.host.admission();
        self.previous = child_in(
            admission,
            Path::new(RELEASES),
            &fmt_in(
                admission,
                format_args!("git-{}/td-mta", field(receipt, "previous")?),
            )?,
        )?;
        if stopped {
            self.host.exec(
                self.host.cmd("systemctl").args(["stop", PG]),
                &[],
                Duration::from_secs(120),
                true,
            )?;
            let original = child_in(admission, job, "original-pgdata")?;
            if original.try_exists()? {
                // Never a damaged directory over the migrated one.
                require(
                    self.control_state(&original)? == "shut down"
                        && self.control_field(&original, "Database system identifier")? == SYSTEM,
                    "the job's original data directory is not the cleanly shut-down primary",
                )?;
            }
            if swap_back(
                Path::new(PGDATA),
                &original,
                &child_in(admission, job, "unreleased-pgdata")?,
            )? {
                self.event("original primary data directory restored")?;
            }
            self.host
                .run(self.host.cmd("systemctl").args(["start", PG]))?;
            self.wait(25, "original primary restart", || self.ready_db(&[]))?;
            self.fenced_start()?;
        }
        self.check_source()?;
        if receipt.get("isolation_change").and_then(Json::as_bool) == Some(true) {
            // The job began on shared identities: what is installed is its.
            isolation::rollback(self.host)?;
            self.isolated = false;
        }
        self.switch(&self.previous)?;
        // Only root reaches a fenced socket; the logins below need it open.
        if self.socket_fence {
            open_socket(&mut LiveSocket(self.host))?;
            self.socket_fence = false;
        }
        self.journal_identity()?;
        require(
            self.epoch == field(receipt, "epoch")?
                && self.old_version == uint(receipt, "schema_before")?,
            "the primary is not the one the job fenced",
        )?;
        self.config(&self.previous, &[], self.isolated)?;
        self.admit()?;
        self.wait(240, "restored ACME lease", || self.acme_online())?;
        self.healthy(&self.previous)?;
        require(self.active_timers()? == self.timers, "timer set changed")?;
        self.retain([(
            "rollback",
            Json::Str(owned_in(
                admission,
                "original release and database verified",
            )?),
        )])
    }

    /// A shared-service restore fenced its writers only to change the
    /// identity settings over the same primary: it is completed.
    fn recover_shared(&mut self, job: &Path, receipt: &Json) -> R<()> {
        let admission = self.host.admission();
        self.previous = child_in(
            admission,
            Path::new(RELEASES),
            &fmt_in(
                admission,
                format_args!("git-{}/td-mta", field(receipt, "previous")?),
            )?,
        )?;
        // The cutover's receipt holds the epoch; the restore's does not. A
        // restore job names it; a restore run by hand wrote its record in it.
        let cutover = receipt
            .get("restore_of")
            .and_then(Json::as_str)
            .map_or(job, Path::new);
        let deployment = read_json(
            admission,
            &child_in(admission, cutover, "receipt.json")?,
            RECEIPT_BOUND,
        )?;
        // A restore this finishes is one restore_job sees.
        set_in(
            admission,
            &mut self.record,
            "restore_of",
            Json::Str(owned_in(admission, cutover.to_str().ok_or("job path")?)?),
        )?;
        self.journal_identity()?;
        require(
            self.epoch == field(&deployment, "store_epoch")?,
            "the primary is not the one the job fenced",
        )?;
        self.config(&self.previous, &[], false)?;
        isolation::transfer_clocks(self.host, false)?;
        isolation::rollback(self.host)?;
        self.isolated = false;
        self.switch(&self.previous)?;
        self.admit()?;
        self.wait(240, "restored ACME lease", || self.acme_online())?;
        self.healthy(&self.previous)?;
        require(self.active_timers()? == self.timers, "rollback timer set")?;
        self.event(SHARED_RESTORED)?;
        Ok(())
    }

    /// What the fenced job would have removed once its fence was gone:
    /// its candidate copy, the start permit, the fence conditions, and the
    /// working parts of a recovery copy.
    fn clear_leftovers(&mut self, job: &Path, receipt: &Json) -> R<()> {
        let admission = self.host.admission();
        if Path::new(FENCE).try_exists()? {
            return Ok(());
        }
        let cold = child_in(admission, job, "candidate-pgdata")?;
        if cold.try_exists()? {
            fs::remove_dir_all(&cold)?;
        }
        clear_conditions(admission, Path::new(UNIT_DIR), || {
            self.host
                .run(self.host.cmd("systemctl").arg("daemon-reload"))
        })?;
        remove_file(Path::new(PERMIT))?;
        let copy = receipt
            .get("recovery")
            .and_then(Json::as_str)
            .map(Path::new);
        crate::physical::close_dead(copy)
    }
}

#[cfg(test)]
#[path = "tests/recover.rs"]
mod tests;
