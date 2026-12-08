//! Converge the selected configuration to the live release's documented
//! defaults plus the reviewed policy its revision carries. It goes through
//! the ordinary immutable version, selection and selection rollback.
use super::*;
use crate::common::{
    child_in, copy_json_in, digest_reader_in, fmt_in, owned_in, random_hex_in, set_in,
};
use std::error::Error;
use td_mta::config::converge::MAX_POLICY_BYTES;

/// The launcher's copy of the live revision's td-mta/production-overrides.conf.
const POLICY: &str = "overrides.conf";
/// Serving polls the selection every 30 seconds, then drains and reloads.
const RELOAD_SECONDS: u64 = 150;
/// POSTGRES.md: an uncertain publication is settled under the same ID.
const INDETERMINATE: &str = "indeterminate-retain-version";

/// The `converge_result` a job records once its outcome is settled.
pub(crate) const RESULTS: &[&str] = &[
    "refused",
    "converged",
    "unchanged",
    "planned",
    "restored",
    "failed",
    "uncertain",
];

type Failure = Box<dyn Error + Send + Sync>;

/// What `config-converge` reported.
pub(super) struct Report {
    pub(super) changed: bool,
    pub(super) published: bool,
    pub(super) version: Option<String>,
    pub(super) digest: String,
    pub(super) generation: u64,
    pub(super) selected: String,
    pub(super) changes: Json,
    pub(super) profiles: Json,
}

/// A refusal `config-converge` printed, or `INDETERMINATE` when its
/// outcome is unknown.
pub(super) struct Refusal {
    pub(super) code: String,
    pub(super) text: String,
}

pub(super) enum Selection {
    /// Recorded at this generation.
    Recorded(u64),
    /// Inspection settled the commit after admission refused its response.
    RecordedAfterRefusal(u64, Failure),
    /// Definitely not applied.
    Refused(Failure),
    /// May or may not have been applied.
    Uncertain(Failure),
}

/// The host operations convergence composes; `Live` runs them, tests fake
/// them to fix the ordering and recovery.
pub(super) trait Steps {
    /// `config-converge` over the selected version; publishes with a version.
    fn converge(&mut self, version: Option<&str>) -> R<Result<Report, Refusal>>;
    /// The digest `config-check` reports for a published version.
    fn check(&mut self, version: &str) -> R<String>;
    /// A selection request for `version` at the observed `generation`.
    fn prepare(&mut self, version: &str, generation: u64) -> R<String>;
    fn select(&mut self, request: &str, version: &str) -> Selection;
    /// Only `Recorded` or `Uncertain`: an unrecorded request is not proof.
    fn inspect(&mut self, request: &str, version: &str) -> Selection;
    /// Every profile serves `generation`.
    fn serving(&mut self, generation: u64) -> R<()>;
    /// `version` is selected at `generation`: every profile serves it, is
    /// ready, and the public listeners answer.
    fn verify(&mut self, version: &str, generation: u64) -> R<()>;
    fn new_version(&mut self) -> R<String>;
    /// Restart serving units that failed, and add them to the receipt's
    /// `config_restarted_units`.
    fn restart_failed(&mut self) -> R<()>;
    /// Record in the receipt durably.
    fn retain_fields<const N: usize>(&mut self, fields: [(&str, Json); N]) -> R<()>;
    fn retain(&mut self, key: &str, value: Json) -> R<()> {
        self.retain_fields([(key, value)])
    }
    fn retain_selection(
        &mut self,
        admission: &td_alloc::Alloc,
        version: &str,
        generation: u64,
    ) -> R<()> {
        self.retain_fields([
            ("config_selected", text(admission, version)?),
            ("config_generation", integer(admission, generation)?),
        ])
    }
    fn event(&mut self, message: &str) -> R<()>;
}

/// Run convergence and record its `converge_result`; an error is returned
/// after the result is durable.
pub(super) fn converge<S: Steps>(
    host: &Host,
    steps: &mut S,
    plan_only: bool,
    expect: Option<&str>,
) -> R<()> {
    let (result, error) = match attempt(host, steps, plan_only, expect) {
        Ok("converged") => return Ok(()),
        Ok(result) => match text(host.admission(), result)
            .and_then(|value| steps.retain("converge_result", value))
        {
            Ok(()) => return Ok(()),
            Err(error) => failed(error),
        },
        Err(stop) => stop,
    };
    host.begin_compensation();
    let admission = host.admission();
    let report = text(admission, result).and_then(|value| steps.retain("converge_result", value));
    after_recovery(admission, Err(error), report, "configuration outcome")
}

type Stop = (&'static str, Failure);
fn failed(error: Failure) -> Stop {
    ("failed", error)
}
fn text(admission: &td_alloc::Alloc, value: &str) -> R<Json> {
    Ok(Json::Str(owned_in(admission, value)?))
}
fn both(admission: &td_alloc::Alloc, first: &Failure, context: &str, second: &Failure) -> Failure {
    match fmt_in(admission, format_args!("{first}; {context}: {second}")) {
        Ok(joined) => joined.into(),
        Err(error) => error,
    }
}

fn attempt<S: Steps>(
    host: &Host,
    steps: &mut S,
    plan_only: bool,
    expect: Option<&str>,
) -> Result<&'static str, Stop> {
    let admission = host.admission();
    let plan = steps
        .converge(None)
        .map_err(failed)?
        .map_err(|refusal| failed(refusal.text.into()))?;
    for (key, value) in [
        ("config_changes", &plan.changes),
        ("config_profiles", &plan.profiles),
    ] {
        steps
            .retain(key, copy_json_in(admission, value).map_err(failed)?)
            .map_err(failed)?;
    }
    steps
        .retain(
            "config_digest",
            text(admission, &plan.digest).map_err(failed)?,
        )
        .map_err(failed)?;
    steps
        .retain_selection(admission, &plan.selected, plan.generation)
        .map_err(failed)?;
    steps
        .retain(
            "config_reload_seconds",
            integer(admission, RELOAD_SECONDS).map_err(failed)?,
        )
        .map_err(failed)?;
    if expect.is_some_and(|expect| expect != plan.digest) {
        return Err(failed(
            "the derived configuration is not the reviewed plan: plan again".into(),
        ));
    }
    if !plan.changed {
        steps.serving(plan.generation).map_err(failed)?;
        return Ok("unchanged");
    }
    if plan_only {
        return Ok("planned");
    }
    // Retained before publication, as the version contract requires.
    let version = steps.new_version().map_err(failed)?;
    steps
        .retain("config_version", text(admission, &version).map_err(failed)?)
        .map_err(failed)?;
    steps
        .event("publishing converged configuration")
        .map_err(failed)?;
    let published = match steps.converge(Some(&version)).map_err(failed)? {
        Ok(report) => report,
        Err(refusal) if refusal.code == INDETERMINATE => steps
            .converge(Some(&version))
            .map_err(failed)?
            .map_err(|refusal| failed(refusal.text.into()))?,
        Err(refusal) => return Err(failed(refusal.text.into())),
    };
    require(
        published.changed
            && published.published
            && published.version.as_deref() == Some(version.as_str())
            && published.digest == plan.digest
            && published.selected == plan.selected
            && published.generation == plan.generation,
        "the published configuration is not the plan",
    )
    .map_err(failed)?;
    require(
        steps.check(&version).map_err(failed)? == plan.digest,
        "published configuration differs",
    )
    .map_err(failed)?;
    steps
        .retain(
            "config_previous_version",
            text(admission, &plan.selected).map_err(failed)?,
        )
        .map_err(failed)?;
    let (generation, acknowledged) = match select(
        host,
        steps,
        &version,
        plan.generation,
        "selection_request",
        &plan.selected,
    ) {
        Selection::Recorded(generation) => (generation, Ok(())),
        Selection::RecordedAfterRefusal(generation, error) => (generation, Err(error)),
        Selection::Refused(error) => return Err(failed(error)),
        Selection::Uncertain(error) => {
            host.begin_compensation();
            return Err(uncertain(host.admission(), steps, error));
        }
    };
    let admission = host.admission();
    // From here every failure goes through the restore.
    let verified = acknowledged
        .and_then(|()| steps.retain_selection(admission, &version, generation))
        .and_then(|()| steps.event("selected converged configuration"))
        .and_then(|()| steps.verify(&version, generation))
        .and_then(|()| steps.retain("converge_result", text(admission, "converged")?));
    let Err(error) = verified else {
        return Ok("converged");
    };
    host.begin_compensation();
    let admission = host.admission();
    // The selection is known even if the forward receipt write was refused.
    let error = match steps.retain_selection(admission, &version, generation) {
        Ok(()) => error,
        Err(lost) => both(admission, &error, "recording confirmed selection", &lost),
    };
    if let Ok(message) = fmt_in(admission, format_args!("{error}")) {
        // Kept even if the restore below loses the receipt's later state.
        let _ = steps.retain("config_verify_error", Json::Str(message));
    }
    Err(restore(
        host,
        steps,
        &plan.selected,
        &version,
        generation,
        error,
    ))
}

/// Select the version the converged one replaced, at the generation the
/// converged selection produced, and verify it serves again.
fn restore<S: Steps>(
    host: &Host,
    steps: &mut S,
    previous: &str,
    converged: &str,
    generation: u64,
    error: Failure,
) -> Stop {
    let admission = host.admission();
    if let Err(event) = steps.event("restoring previous configuration") {
        return ("failed", both(admission, &error, "restore", &event));
    }
    // A profile that could not load a version exits: each exit below
    // first brings failed serving units back on whatever is selected.
    let (generation, error) = match select(
        host,
        steps,
        previous,
        generation,
        "rollback_request",
        converged,
    ) {
        Selection::Recorded(generation) => (generation, error),
        Selection::RecordedAfterRefusal(generation, refusal) => (
            generation,
            both(admission, &error, "restore response", &refusal),
        ),
        Selection::Refused(refused) => {
            let joined = restarted(
                admission,
                steps,
                both(admission, &error, "restore", &refused),
            );
            return ("failed", joined);
        }
        Selection::Uncertain(uncertain_error) => {
            let joined = restarted(
                admission,
                steps,
                both(admission, &error, "restore", &uncertain_error),
            );
            return uncertain(admission, steps, joined);
        }
    };
    let prepared = steps
        .retain_selection(admission, previous, generation)
        .and_then(|()| steps.restart_failed());
    if let Err(second) = prepared {
        return (
            "failed",
            both(admission, &error, "restored selection unverified", &second),
        );
    }
    match steps.verify(previous, generation) {
        Ok(()) => ("restored", error),
        Err(second) => {
            let joined = both(admission, &error, "restored selection unverified", &second);
            ("failed", restarted(admission, steps, joined))
        }
    }
}

/// `error`, with any failure to restart failed serving units added.
fn restarted<S: Steps>(admission: &td_alloc::Alloc, steps: &mut S, error: Failure) -> Failure {
    match steps.restart_failed() {
        Ok(()) => error,
        Err(restart) => both(admission, &error, "restarting failed units", &restart),
    }
}

/// The serving units `systemctl list-units --state=failed --no-legend
/// --plain` lists.
pub(super) fn failed_serving_units(listed: &str) -> impl Iterator<Item = &str> {
    listed
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|unit| UNITS.contains(unit))
}

/// The selection is unknown: the receipt keeps its request.
fn uncertain<S: Steps>(admission: &td_alloc::Alloc, steps: &mut S, error: Failure) -> Stop {
    match steps.retain("config_selected", Json::Null) {
        Ok(()) => ("uncertain", error),
        Err(lost) => ("uncertain", both(admission, &error, "receipt", &lost)),
    }
}

/// Prepare and retain one selection request, then publish it. A failed or
/// uncertain publication is inspected once. While it is in flight the
/// receipt names no selected version; a definite refusal restores
/// `current`.
fn select<S: Steps>(
    host: &Host,
    steps: &mut S,
    version: &str,
    generation: u64,
    key: &str,
    current: &str,
) -> Selection {
    let admission = host.admission();
    let request = match steps.prepare(version, generation) {
        Ok(request) => request,
        Err(error) => return Selection::Refused(error),
    };
    let retained = text(admission, &request)
        .and_then(|value| steps.retain_fields([(key, value), ("config_selected", Json::Null)]));
    let selection = match retained
        .map(|()| steps.select(&request, version))
        .unwrap_or_else(Selection::Refused)
    {
        Selection::Uncertain(error) if crate::common::allocation_error(&*error) => {
            inspect_after_refusal(host, steps, &request, version, error)
        }
        Selection::Uncertain(_) => match steps.inspect(&request, version) {
            Selection::Uncertain(error) if crate::common::allocation_error(&*error) => {
                inspect_after_refusal(host, steps, &request, version, error)
            }
            settled => settled,
        },
        settled => settled,
    };
    if let Selection::Refused(error) = selection {
        host.begin_compensation();
        let admission = host.admission();
        let restored = steps.retain_selection(admission, current, generation);
        return match restored {
            Ok(()) => Selection::Refused(error),
            Err(lost) => Selection::Uncertain(both(admission, &error, "receipt", &lost)),
        };
    }
    selection
}

fn inspect_after_refusal<S: Steps>(
    host: &Host,
    steps: &mut S,
    request: &str,
    version: &str,
    error: Failure,
) -> Selection {
    host.begin_compensation();
    match steps.inspect(request, version) {
        Selection::Recorded(generation) => Selection::RecordedAfterRefusal(generation, error),
        Selection::Uncertain(lost) => {
            Selection::Uncertain(both(host.admission(), &error, "inspect selection", &lost))
        }
        other => other,
    }
}

/// How a `config-select` or `config-selection-inspect` result settles a
/// request for `version`. Only a definite refusal by `config-select`
/// means nothing was applied.
#[derive(Debug, PartialEq)]
pub(super) enum Classified<'a> {
    Recorded(u64),
    Refused(&'a str),
    Uncertain(&'a str),
}
pub(super) fn classify<'a>(
    operation: &str,
    success: bool,
    result: Option<&'a Json>,
    version: &str,
) -> Classified<'a> {
    let Some(result) = result else {
        return Classified::Uncertain("unreadable-output");
    };
    if success
        && result.get("recorded").and_then(Json::as_bool) == Some(true)
        && result.get("version").and_then(Json::as_str) == Some(version)
    {
        if let Some(generation) = result.get("generation").and_then(Json::as_u64) {
            return Classified::Recorded(generation);
        }
    }
    let code = result
        .get("error")
        .and_then(Json::as_str)
        .unwrap_or("not-recorded");
    let definite = operation == "config-select"
        && !success
        && result.get("status").and_then(Json::as_str) == Some("error")
        && !code.contains("indeterminate")
        && !code.contains("unknown");
    if definite {
        Classified::Refused(code)
    } else {
        Classified::Uncertain(code)
    }
}

/// The host side of `Steps`.
struct Live<'a, 'host> {
    deployment: &'a mut Deployment<'host>,
    policy: Vec<u8>,
    restarted: Vec<String>,
}

impl Deployment<'_> {
    pub(super) fn converge_config(&mut self) -> R<()> {
        let (policy, plan_only, expect) = match self.converge_preflight() {
            Ok(prepared) => prepared,
            Err(error) => {
                self.host.begin_compensation();
                let admission = self.host.admission();
                let report = update_receipt(admission, &self.receipt, &mut self.record, |record| {
                    set_in(
                        admission,
                        record,
                        "converge_result",
                        text(admission, "refused")?,
                    )
                });
                return after_recovery(admission, Err(error), report, "configuration refusal");
            }
        };
        let host = self.host;
        let mut live = Live {
            deployment: self,
            policy,
            restarted: Vec::new(),
        };
        converge(host, &mut live, plan_only, expect.as_deref())
    }

    fn converge_preflight(&mut self) -> R<(Vec<u8>, bool, Option<String>)> {
        require(
            !Path::new(FENCE).try_exists()?,
            "unfinished deployment fence: run td-mta/deploy --recover",
        )?;
        require(
            !Path::new(super::fence::PG_FENCE).try_exists()?,
            "unfinished PostgreSQL socket fence: run td-mta/deploy --recover",
        )?;
        require(
            self.previous == self.candidate && fs::canonicalize(ACTIVE)? == self.previous,
            "configuration convergence keeps the live release",
        )?;
        self.check_source()?;
        self.journal_identity()?;
        self.config(&self.previous, &[], self.isolated)?;
        self.healthy(&self.previous)?;
        // A probe that already fails would otherwise force a rollback.
        self.probes.probe(self.host.admission(), "smtp")?;
        self.probes.probe(self.host.admission(), "jmap")?;
        let policy = self.policy()?;
        let plan_only = self
            .record
            .get("plan_only")
            .and_then(Json::as_bool)
            .ok_or("invalid plan flag")?;
        let expect = match self.record.get("expect_digest") {
            None | Some(Json::Null) => None,
            Some(value) => {
                let digest = value.as_str().ok_or("invalid expected digest")?;
                require(
                    lower_hex(digest, 64) && !plan_only,
                    "invalid expected digest",
                )?;
                Some(owned_in(self.host.admission(), digest)?)
            }
        };
        Ok((policy, plan_only, expect))
    }

    /// The job's policy, exactly the bytes the launcher hashed.
    fn policy(&self) -> R<Vec<u8>> {
        let admission = self.host.admission();
        let path = child_in(admission, &self.work, POLICY)?;
        let (file, meta) = td_fs::open_real_file(&path, "configuration policy")?;
        require(
            meta.uid() == 0 && meta.mode() & 0o7777 == 0o600,
            "invalid configuration policy file",
        )?;
        // The job directory is root's alone; the digest binds the bytes.
        let bytes = read_bytes(admission, file, u64::try_from(MAX_POLICY_BYTES)?)?;
        let mut input: &[u8] = &bytes;
        require(
            digest_reader_in(admission, &mut input)? == field(&self.record, "policy_sha256")?,
            "configuration policy digest",
        )?;
        Ok(bytes)
    }

    fn await_generation(&self, generation: u64) -> R<()> {
        for &role in PROFILES {
            let (uid, runtime) = self.profile_runtime(role)?;
            self.wait(RELOAD_SECONDS, "configuration reload", || {
                let out = self.host.exec(
                    self.host
                        .cmd("runuser")
                        .args(["-u", uid, "--"])
                        .arg(&self.previous)
                        .args(["performance-status", "--runtime", &runtime]),
                    &[],
                    Duration::from_secs(20),
                    false,
                )?;
                Ok(out.status.success()
                    && crate::common::optional(parse_output(self.host.admission(), &out))?
                        .and_then(|status| status.get("config_generation").and_then(Json::as_u64))
                        == Some(generation))
            })?;
        }
        Ok(())
    }

    fn selection_command(&self, operation: &str, request: &str, version: &str) -> Selection {
        let out = self
            .native_command(
                &self.previous,
                operation,
                &["--request", request],
                &[],
                Login::Owner,
            )
            .and_then(|mut command| {
                self.host
                    .exec(&mut command, &[], Duration::from_secs(40), false)
            });
        let out = match out {
            Ok(out) => out,
            Err(error) => return Selection::Uncertain(error),
        };
        let parsed = match crate::common::optional(parse_output(self.host.admission(), &out)) {
            Ok(parsed) => parsed,
            Err(error) => return Selection::Uncertain(error),
        };
        let message = |code: &str| -> Failure {
            match fmt_in(
                self.host.admission(),
                format_args!(
                "{operation} {code}: the receipt retains its request for config-selection-inspect"
            ),
            ) {
                Ok(message) => message.into(),
                Err(error) => error,
            }
        };
        match classify(operation, out.status.success(), parsed.as_ref(), version) {
            Classified::Recorded(generation) => Selection::Recorded(generation),
            Classified::Refused(code) => Selection::Refused(message(code)),
            Classified::Uncertain(code) => Selection::Uncertain(message(code)),
        }
    }
}

impl Steps for Live<'_, '_> {
    fn converge(&mut self, version: Option<&str>) -> R<Result<Report, Refusal>> {
        let admission = self.deployment.host.admission();
        let d = &*self.deployment;
        let mut extra = Vec::new();
        td_alloc::extend_from_slice_in(admission, &mut extra, &["--epoch", d.epoch.as_str()])?;
        match version {
            Some(version) => {
                td_alloc::extend_from_slice_in(admission, &mut extra, &["--version", version])?
            }
            None => td_alloc::push_in(admission, &mut extra, "--plan-only")?,
        }
        let mut command =
            d.native_command(&d.previous, "config-converge", &extra, &[], Login::Owner)?;
        let out = d
            .host
            .exec(&mut command, &self.policy, Duration::from_secs(40), false);
        // A publishing run that ends unread is settled under its ID.
        let indeterminate = |error: &Failure| {
            Ok(Err(Refusal {
                code: owned_in(admission, INDETERMINATE)?,
                text: fmt_in(
                    admission,
                    format_args!("config-converge outcome unknown: {error}"),
                )?,
            }))
        };
        let (out, report) = match out.map(|out| (parse_output(admission, &out), out)) {
            Ok((Ok(report), out)) => (out, report),
            Err(error) | Ok((Err(error), _)) if version.is_some() => return indeterminate(&error),
            Err(error) | Ok((Err(error), _)) => return Err(error),
        };
        if out.status.success() && report.get("status").and_then(Json::as_str) == Some("ok") {
            let flag = |key| {
                report
                    .get(key)
                    .and_then(Json::as_bool)
                    .ok_or("invalid convergence report")
            };
            let copy = |key| {
                copy_json_in(
                    admission,
                    report.get(key).ok_or("invalid convergence report")?,
                )
            };
            let digest = owned_in(admission, field(&report, "digest")?)?;
            require(lower_hex(&digest, 64), "invalid convergence digest")?;
            return Ok(Ok(Report {
                changed: flag("changed")?,
                published: flag("published")?,
                version: report
                    .get("version")
                    .and_then(Json::as_str)
                    .map(|value| owned_in(admission, value))
                    .transpose()?,
                digest,
                generation: uint(&report, "generation")?,
                selected: owned_in(admission, field(&report, "selected_version")?)?,
                changes: copy("changes")?,
                profiles: copy("profiles")?,
            }));
        }
        let detail = |key| report.get(key).and_then(Json::as_str).unwrap_or("unknown");
        let code = owned_in(admission, detail("error"))?;
        let text = match report.get("line").and_then(Json::as_u64) {
            Some(line) => fmt_in(
                admission,
                format_args!(
                    "config-converge refused: {} {code} at policy line {line}",
                    detail("stage")
                ),
            )?,
            None => fmt_in(
                admission,
                format_args!("config-converge refused: {} {code}", detail("stage")),
            )?,
        };
        Ok(Err(Refusal { code, text }))
    }

    fn check(&mut self, version: &str) -> R<String> {
        let d = &*self.deployment;
        let check = d.native(
            &d.previous,
            "config-check",
            &["--epoch", &d.epoch, "--version", version],
            &[],
            Login::Owner,
        )?;
        owned_in(self.deployment.host.admission(), field(&check, "digest")?)
    }

    fn prepare(&mut self, version: &str, generation: u64) -> R<String> {
        let admission = self.deployment.host.admission();
        let d = &*self.deployment;
        let generation = fmt_in(admission, format_args!("{generation}"))?;
        let prepared = d.native(
            &d.previous,
            "config-selection-prepare",
            &[
                "--epoch",
                &d.epoch,
                "--version",
                version,
                "--generation",
                &generation,
            ],
            &[],
            Login::Owner,
        )?;
        let request = owned_in(admission, field(&prepared, "request")?)?;
        require(lower_hex(&request, 178), "invalid selection request")?;
        Ok(request)
    }

    fn select(&mut self, request: &str, version: &str) -> Selection {
        // A retained request is published to its end: an interrupt must not
        // abandon it mid-commit, and later steps verify or restore it.
        self.deployment.host.recover();
        self.deployment
            .selection_command("config-select", request, version)
    }

    fn inspect(&mut self, request: &str, version: &str) -> Selection {
        match self
            .deployment
            .selection_command("config-selection-inspect", request, version)
        {
            Selection::Refused(error) => Selection::Uncertain(error),
            settled => settled,
        }
    }

    fn serving(&mut self, generation: u64) -> R<()> {
        self.deployment.await_generation(generation)
    }

    fn verify(&mut self, version: &str, generation: u64) -> R<()> {
        // The configuration check compares the database with this.
        self.deployment.selected = owned_in(self.deployment.host.admission(), version)?;
        let d = &*self.deployment;
        d.await_generation(generation)?;
        d.config(&d.previous, &[], d.isolated)?;
        d.healthy(&d.previous)?;
        d.probes.probe(d.host.admission(), "smtp")?;
        d.probes.probe(d.host.admission(), "jmap")
    }

    fn new_version(&mut self) -> R<String> {
        random_hex_in(self.deployment.host.admission(), 16)
    }

    fn restart_failed(&mut self) -> R<()> {
        let admission = self.deployment.host.admission();
        let d = &*self.deployment;
        let listed = d.host.out(d.host.cmd("systemctl").args([
            "list-units",
            "--state=failed",
            "--no-legend",
            "--plain",
            "td-mta-*",
        ]))?;
        // Every unit is attempted and recorded; the first failure returns.
        let mut first: Option<Failure> = None;
        for unit in failed_serving_units(&listed) {
            let started = d
                .host
                .run(d.host.cmd("systemctl").args(["reset-failed", unit]))
                .and_then(|()| d.host.run(d.host.cmd("systemctl").args(["start", unit])));
            match started {
                Ok(()) if !self.restarted.iter().any(|known| known == unit) => {
                    td_alloc::push_in(admission, &mut self.restarted, owned_in(admission, unit)?)?;
                }
                Ok(()) => {}
                Err(error) => {
                    first.get_or_insert(error);
                }
            }
        }
        let mut units = td_alloc::with_capacity_in(admission, self.restarted.len())?;
        for unit in &self.restarted {
            td_alloc::push_in(admission, &mut units, Json::Str(owned_in(admission, unit)?))?;
        }
        self.retain("config_restarted_units", Json::Arr(units))?;
        match first {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn retain_fields<const N: usize>(&mut self, fields: [(&str, Json); N]) -> R<()> {
        self.deployment.retain(fields)
    }

    fn event(&mut self, message: &str) -> R<()> {
        self.deployment.event(message).map(|_| ())
    }
}

#[cfg(test)]
#[path = "tests/activation_config.rs"]
mod tests;
