//! `--converge-config`: the live revision's reviewed override policy for the
//! job, and the outcome line that ends the command, whatever happened.
use super::*;
use crate::common::fmt_in;
use std::io::Write;
use td_mta::config::converge::MAX_POLICY_BYTES;

/// Reviewed production differences from the defaults (PRODUCTION.md,
/// "Converge the configuration"); read at the live release's revision.
pub(super) const POLICY_PATH: &str = "td-mta/production-overrides.conf";

/// The policy as the live release's revision has it, so the defaults it
/// differs from and the policy were reviewed together.
pub(super) fn policy(admission: &td_alloc::Alloc, local: &Local<'_>, live: &str) -> R<Vec<u8>> {
    let spec = fmt_in(admission, format_args!("{live}:{POLICY_PATH}"))?;
    let out = local.host.exec(
        local.git().args(["cat-file", "blob", &spec]),
        &[],
        Duration::from_secs(30),
        false,
    )?;
    require(
        out.status.success(),
        "the live release has no td-mta/production-overrides.conf: deploy a release that has it first",
    )?;
    require(
        out.stdout.len() <= MAX_POLICY_BYTES,
        "td-mta/production-overrides.conf exceeds 64 KiB",
    )?;
    Ok(out.stdout)
}

/// The host job, once started.
pub(super) struct Launch {
    pub(super) receipt: String,
    pub(super) unit: String,
}

/// What one invocation has said and started, so that it ends with exactly
/// one outcome line.
#[derive(Default)]
pub(super) struct Session {
    pub(super) reported: bool,
    pub(super) launched: Option<Launch>,
    /// This run's own command, which follows `busy`.
    pub(super) again: Vec<String>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Job {
    Succeeded,
    Failed,
    /// ssh lost the connection; the detached job may still run.
    Lost,
}

/// `--config` and `--jmap-account` as given, for the next command.
pub(super) fn carried(args: &[String]) -> impl Iterator<Item = &str> {
    let mut words = args.iter().map(String::as_str);
    let mut value = None;
    std::iter::from_fn(move || {
        if let Some(arg) = value.take() {
            return Some(arg);
        }
        let flag = words.find(|arg| matches!(*arg, "--config" | "--jmap-account"))?;
        value = Some(words.next()?);
        Some(flag)
    })
}

/// A launcher error: a refusal before the job started changed nothing; after
/// it started, the job's outcome is unknown here.
pub(super) fn unreported(
    admission: &td_alloc::Alloc,
    out: &mut impl Write,
    session: &mut Session,
    error: &str,
) -> R<()> {
    if session.reported {
        return Ok(());
    }
    let result = if session.launched.is_some() {
        "unknown"
    } else {
        "refused"
    };
    write(admission, out, session, result, Some(error), None, &[])?;
    session.reported = true;
    Ok(())
}

/// The job's receipt as the launcher could read it after the job.
pub(super) enum Receipt<'a> {
    Text(&'a str),
    /// The host has none: the supervisor refused before reserving it.
    Missing,
    /// None, and the supervisor recorded why it refused in refusal.json.
    Refused(&'a str),
    /// It could not be read, so nothing is known.
    Unreadable,
}

pub(super) struct PublicCheck {
    pub checked: R<f64>,
    pub save_error: Option<crate::DeployError>,
}

#[derive(Debug)]
struct ProbeSave(crate::DeployError);

impl std::fmt::Display for ProbeSave {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "saving public-jmap.json: {}", self.0)
    }
}

impl std::error::Error for ProbeSave {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}

/// The job's last word: the receipt's settled result, the error if the job
/// or the public check after it failed, and the command that follows. A
/// supervisor that exits records `converge_result`, so a receipt without
/// one means the job died or is still running.
pub(super) fn finish(
    admission: &td_alloc::Alloc,
    out: &mut impl Write,
    session: &mut Session,
    receipt: Receipt<'_>,
    job: Job,
    public: PublicCheck,
    args: &[String],
) -> R<()> {
    let record = match receipt {
        Receipt::Text(text) => optional(crate::parse_json(admission, text.as_bytes()))?,
        Receipt::Missing | Receipt::Refused(_) | Receipt::Unreadable => None,
    };
    let settled = record
        .as_ref()
        .and_then(|record| record.get("converge_result"))
        .and_then(Json::as_str)
        .filter(|result| crate::activate::CONVERGE_RESULTS.contains(result));
    let recorded = record
        .as_ref()
        .and_then(|record| record.get("error"))
        .and_then(Json::as_str);
    let (result, error): (&str, Option<&str>) = match (settled, &receipt, job) {
        (Some(result), _, Job::Failed) => (result, Some(recorded.unwrap_or("the host job failed"))),
        // These results always fail, even read before their error is.
        (Some(result @ ("refused" | "restored" | "failed" | "uncertain")), _, _) => {
            (result, Some(recorded.unwrap_or("the host job failed")))
        }
        (Some(result), _, _) => (result, recorded),
        // Another job held the host: this one changed nothing.
        (None, Receipt::Refused(error), Job::Failed) if *error == crate::LOCKED => {
            ("busy", Some(*error))
        }
        (None, Receipt::Refused(error), Job::Failed) => ("refused", Some(*error)),
        (None, Receipt::Missing, Job::Failed) => (
            "refused",
            Some("the host job refused before writing its receipt; see its unit's journal"),
        ),
        (None, _, Job::Lost) => (
            "unknown",
            Some("the connection to the host job was lost before it settled"),
        ),
        (None, Receipt::Unreadable, _) => (
            "unknown",
            Some("the job's receipt could not be read; read it on the host"),
        ),
        (None, _, _) => (
            "unknown",
            Some(recorded.unwrap_or("the host job ended without settling its result")),
        ),
    };
    let failure: Option<crate::DeployError> = match (error, public.checked, public.save_error) {
        (Some(error), _, _) => Some(td_alloc::string_in(admission, error)?.into()),
        (None, Err(public), _) => Some(
            td_alloc::format_in(
                admission,
                format_args!("public JMAP check after the job: {public}"),
            )?
            .into(),
        ),
        (None, Ok(_), Some(save)) => Some(ProbeSave(save).into()),
        (None, Ok(_), None) => None,
    };
    let error = failure
        .as_ref()
        .map(|failure| td_alloc::format_in(admission, format_args!("{failure}")))
        .transpose()?;
    write(
        admission,
        out,
        session,
        result,
        error.as_deref(),
        record.as_ref(),
        args,
    )?;
    session.reported = true;
    failure.map_or(Ok(()), Err)
}

/// The shared outcome line (`super::Outcome`) for a convergence: the
/// selected version, what changed, the job's receipt and unit, any units
/// the job restarted, after a successful plan the apply command bound to
/// its digest, and after `busy` this run's own command, `again`.
fn write(
    admission: &td_alloc::Alloc,
    out: &mut impl Write,
    session: &Session,
    result: &str,
    error: Option<&str>,
    record: Option<&Json>,
    args: &[String],
) -> R<()> {
    let field = |key| record.and_then(|record| record.get(key));
    let request = (result == "uncertain")
        .then(|| field("rollback_request").or_else(|| field("selection_request")))
        .flatten();
    let details = [
        (
            "receipt",
            session.launched.as_ref().map(|l| Detail::Text(&l.receipt)),
        ),
        (
            "unit",
            session.launched.as_ref().map(|l| Detail::Text(&l.unit)),
        ),
        (
            "selected_version",
            field("config_selected").map(Detail::Value),
        ),
        ("changes", field("config_changes").map(Detail::Value)),
        ("config_version", field("config_version").map(Detail::Value)),
        (
            "previous_config_version",
            field("config_previous_version").map(Detail::Value),
        ),
        (
            "reload_seconds",
            field("config_reload_seconds").map(Detail::Value),
        ),
        (
            "restarted_units",
            field("config_restarted_units").map(Detail::Value),
        ),
        ("request", request.map(Detail::Value)),
    ];
    let prefix;
    let words = match (result, error, field("config_digest").and_then(Json::as_str)) {
        ("planned", None, Some(digest)) => {
            prefix = [
                "td-mta/deploy",
                "--converge-config",
                "--expect-digest",
                digest,
            ];
            Some(Words::Carried(&prefix, args))
        }
        ("busy", _, _) if !session.again.is_empty() => Some(Words::Saved(&session.again)),
        _ => None,
    };
    write_outcome(
        admission,
        out,
        &Outcome {
            result,
            host_key: None,
            error,
            details: &details,
            next: words.map(|argv| Next { argv, needs: &[] }),
        },
    )
}

#[cfg(test)]
#[path = "tests/converge.rs"]
mod tests;
