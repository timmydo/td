//! Converge the selected sources to this release's documented defaults plus
//! a reviewed override policy read from standard input. Validates and
//! publishes one immutable version; never selects it.
use super::{configuration, report_error, selection, with_connection, AttemptError};
use std::{
    ffi::OsString,
    io::{self, Read, Write},
    process::ExitCode,
};
use td_json::Json;
use td_mta::{
    config::converge::{self, Change, Converged, Policy},
    ids::StoreEpoch,
    postgres_configuration::{self as preparation, Profile},
    postgres_configuration_store::{self as versions, Error, Version},
    postgres_input::Loaded,
    postgres_selection::{self, Selection},
};

const NAME: &str = "postgres-config-converge";

pub(super) struct Options {
    connection: String,
    epoch: StoreEpoch,
    /// None plans: validate and report without publishing.
    version: Option<Version>,
}

pub(super) fn arguments(mut args: impl Iterator<Item = OsString>) -> Option<Options> {
    let (mut connection, mut epoch, mut version, mut plan) = (None, None, None, false);
    while let Some(flag) = args.next() {
        if flag == "--plan-only" && !plan {
            plan = true;
            continue;
        }
        let value = args.next()?.into_string().ok()?;
        match flag.to_str()? {
            "--connection-file" if connection.is_none() => connection = Some(value),
            "--epoch" if epoch.is_none() => epoch = Some(StoreEpoch::parse(&value).ok()?),
            "--version" if version.is_none() => version = Some(Version::parse(&value).ok()?),
            _ => return None,
        }
    }
    if plan == version.is_some() {
        return None;
    }
    Some(Options {
        connection: connection?,
        epoch: epoch?,
        version,
    })
}

/// At most MAX_POLICY_BYTES through EOF; a larger input refuses unread.
fn read_policy(
    admission: &td_alloc::Alloc,
    input: &mut impl Read,
) -> Result<Vec<u8>, &'static str> {
    let mut bytes = td_alloc::filled_vec(admission, converge::MAX_POLICY_BYTES + 1, 0)
        .map_err(|_| "capacity")?;
    let mut length = 0;
    loop {
        let rest = bytes.get_mut(length..).ok_or("policy-too-large")?;
        if rest.is_empty() {
            return Err("policy-too-large");
        }
        match input.read(rest) {
            Ok(0) => break,
            Ok(n) => length = length.checked_add(n).ok_or("policy-too-large")?,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err("policy-read"),
        }
    }
    bytes.truncate(length);
    Ok(bytes)
}

pub(super) fn run(args: impl Iterator<Item = OsString>) -> io::Result<ExitCode> {
    let Some(options) = arguments(args) else {
        report_error(NAME, "arguments", "invalid-arguments")?;
        return Ok(ExitCode::from(2));
    };
    let allowance = td_alloc::Alloc::UNLIMITED;
    let admission = &allowance;
    let policy = match read_policy(admission, &mut io::stdin().lock())
        .map(|bytes| Policy::parse(admission, &bytes))
    {
        Ok(Ok(policy)) => policy,
        Ok(Err(converge::Error::Policy(line))) => {
            // The policy is public reviewed text: name the refused line.
            writeln!(
                io::stdout().lock(),
                "{{\"schema\":1,\"command\":\"{NAME}\",\"status\":\"error\",\"stage\":\"policy\",\"error\":\"policy-syntax\",\"line\":{line}}}"
            )?;
            return Ok(ExitCode::FAILURE);
        }
        Ok(Err(error)) => {
            report_error(NAME, "policy", error.code())?;
            return Ok(ExitCode::FAILURE);
        }
        Err(code) => {
            report_error(NAME, "policy", code)?;
            return Ok(ExitCode::FAILURE);
        }
    };
    let loaded = match Loaded::open(&options.connection, "configuration") {
        Ok(loaded) => loaded,
        Err(error) => {
            report_error(NAME, "input", error.code())?;
            return Ok(ExitCode::FAILURE);
        }
    };
    let result = with_connection(&loaded, |request, deadline| {
        let selected = postgres_selection::observe(request, deadline, options.epoch)
            .map_err(selection::classify)?
            .ok_or(AttemptError::Failed("configuration", "unselected"))?;
        let sources = versions::read_sources(request, deadline, options.epoch, selected.version)
            .map_err(configuration::classify)?;
        let (shared, stored) = sources.parts().map_err(configuration::classify)?;
        let converged = converge_sources(admission, &stored, &policy)?;
        let profiles = candidate_profiles(admission, &stored, &converged)?;
        let changed = stored
            .iter()
            .zip(&converged)
            .any(|(profile, converged)| profile.source != converged.source.as_slice());
        // Even an unchanged source set is revalidated against current
        // materials, as config-check would.
        let candidate = preparation::prepare(
            admission,
            request,
            deadline,
            options.epoch,
            shared,
            &profiles,
        )
        .map_err(|error| configuration::classify(Error::Validation(error)))?;
        let published = options.version.filter(|_| changed);
        // Built first: after a durable publication only writing the
        // report can fail, and a same-ID retry repeats it.
        let report = report(
            admission,
            options.epoch,
            selected,
            stored.iter().map(|p| p.name).zip(&converged),
            changed,
            published,
            candidate.digest(),
        )
        .map_err(|_| capacity())?;
        if let Some(version) = published {
            versions::publish(request, deadline, version, &candidate)
                .map_err(configuration::classify)?;
        }
        Ok(report)
    });
    match result {
        Ok(value) => {
            writeln!(io::stdout().lock(), "{value}")?;
            Ok(ExitCode::SUCCESS)
        }
        Err((stage, code)) => {
            report_error(NAME, stage, code)?;
            Ok(ExitCode::FAILURE)
        }
    }
}

fn converge_sources(
    admission: &td_alloc::Alloc,
    stored: &[Profile<'_>],
    policy: &Policy,
) -> Result<Vec<Converged>, AttemptError> {
    let failed = |error: converge::Error| {
        let stage = if error.in_policy() {
            "policy"
        } else {
            "configuration"
        };
        AttemptError::Failed(stage, error.code())
    };
    let mut names = td_alloc::with_capacity_in(admission, stored.len()).map_err(|_| capacity())?;
    for profile in stored {
        td_alloc::push_in(admission, &mut names, profile.name).map_err(|_| capacity())?;
    }
    policy.check_profiles(&names).map_err(failed)?;
    let mut converged =
        td_alloc::with_capacity_in(admission, stored.len()).map_err(|_| capacity())?;
    for profile in stored {
        let result = converge::profile(admission, profile.name, profile.source, policy);
        td_alloc::push_in(admission, &mut converged, result.map_err(failed)?)
            .map_err(|_| capacity())?;
    }
    Ok(converged)
}

fn candidate_profiles<'a>(
    admission: &td_alloc::Alloc,
    stored: &[Profile<'a>],
    converged: &'a [Converged],
) -> Result<Vec<Profile<'a>>, AttemptError> {
    let mut profiles =
        td_alloc::with_capacity_in(admission, stored.len()).map_err(|_| capacity())?;
    for (profile, converged) in stored.iter().zip(converged) {
        let profile = Profile {
            source: &converged.source,
            ..*profile
        };
        td_alloc::push_in(admission, &mut profiles, profile).map_err(|_| capacity())?;
    }
    Ok(profiles)
}

fn capacity() -> AttemptError {
    AttemptError::Failed("configuration", "capacity")
}

fn set(
    admission: &td_alloc::Alloc,
    object: &mut Json,
    key: &str,
    value: Json,
) -> Result<(), td_alloc::Error> {
    if let Json::Obj(pairs) = object {
        td_alloc::push_in(
            admission,
            pairs,
            (td_alloc::string_in(admission, key)?, value),
        )?;
    }
    Ok(())
}

fn text(admission: &td_alloc::Alloc, value: &str) -> Result<Json, td_alloc::Error> {
    Ok(Json::Str(td_alloc::string_in(admission, value)?))
}

fn display(
    admission: &td_alloc::Alloc,
    value: impl std::fmt::Display,
) -> Result<Json, td_alloc::Error> {
    let mut scratch = [0; 32];
    let id = td_alloc::format_into(&mut scratch, format_args!("{value}"))
        .map_err(|_| td_alloc::Error)?;
    text(admission, id)
}

fn number(
    admission: &td_alloc::Alloc,
    value: impl std::fmt::Display,
) -> Result<Json, td_alloc::Error> {
    let mut scratch = [0; 20];
    let digits = td_alloc::format_into(&mut scratch, format_args!("{value}"))
        .map_err(|_| td_alloc::Error)?;
    Ok(Json::Num(td_alloc::string_in(admission, digits)?))
}

fn count(admission: &td_alloc::Alloc, value: Option<u64>) -> Result<Json, td_alloc::Error> {
    value.map_or(Ok(Json::Null), |n| number(admission, n))
}

fn change(
    admission: &td_alloc::Alloc,
    profile: &str,
    change: &Change,
) -> Result<Json, td_alloc::Error> {
    let mut object = Json::Obj(Vec::new());
    set(admission, &mut object, "profile", text(admission, profile)?)?;
    set(
        admission,
        &mut object,
        "section",
        text(admission, change.section)?,
    )?;
    if let Some(listener) = &change.listener {
        set(
            admission,
            &mut object,
            "listener",
            text(admission, listener)?,
        )?;
    }
    set(admission, &mut object, "key", text(admission, change.key)?)?;
    set(
        admission,
        &mut object,
        "before",
        count(admission, change.before)?,
    )?;
    set(
        admission,
        &mut object,
        "after",
        count(admission, change.after)?,
    )?;
    Ok(object)
}

fn summary(
    admission: &td_alloc::Alloc,
    profile: &str,
    converged: &Converged,
) -> Result<Json, td_alloc::Error> {
    let plan = &converged.plan;
    let limits = plan.limits();
    let mut object = Json::Obj(Vec::new());
    set(admission, &mut object, "name", text(admission, profile)?)?;
    for (key, value) in [
        ("smtp_sessions", limits.smtp_sessions),
        ("smtp_per_peer", limits.smtp_per_peer),
        ("https_connections", limits.https_connections),
        ("event_streams", limits.event_streams),
        ("planned_bytes", plan.total_bytes()),
        ("budget_bytes", limits.memory_budget_bytes),
        (
            "unassigned_bytes",
            limits
                .memory_budget_bytes
                .saturating_sub(plan.total_bytes()),
        ),
    ] {
        set(admission, &mut object, key, number(admission, value)?)?;
    }
    Ok(object)
}

fn report<'a>(
    admission: &td_alloc::Alloc,
    epoch: StoreEpoch,
    selected: Selection,
    results: impl Iterator<Item = (&'a str, &'a Converged)>,
    changed: bool,
    published: Option<Version>,
    candidate_digest: &[u8; 32],
) -> Result<Json, td_alloc::Error> {
    let mut changes = Vec::new();
    let mut profiles = Vec::new();
    for (profile, converged) in results {
        for item in &converged.changes {
            td_alloc::push_in(admission, &mut changes, change(admission, profile, item)?)?;
        }
        td_alloc::push_in(
            admission,
            &mut profiles,
            summary(admission, profile, converged)?,
        )?;
    }
    let mut digest = [0; 64];
    for ([high, low], byte) in digest
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(candidate_digest)
    {
        *high = hex(byte >> 4);
        *low = hex(byte & 15);
    }
    let digest = std::str::from_utf8(&digest).map_err(|_| td_alloc::Error)?;
    let mut object = Json::Obj(Vec::new());
    set(admission, &mut object, "schema", number(admission, 1_u64)?)?;
    set(admission, &mut object, "command", text(admission, NAME)?)?;
    set(admission, &mut object, "status", text(admission, "ok")?)?;
    set(
        admission,
        &mut object,
        "store_epoch",
        display(admission, epoch)?,
    )?;
    set(
        admission,
        &mut object,
        "generation",
        number(admission, selected.generation)?,
    )?;
    set(
        admission,
        &mut object,
        "selected_version",
        display(admission, selected.version)?,
    )?;
    set(admission, &mut object, "changed", Json::Bool(changed))?;
    set(
        admission,
        &mut object,
        "published",
        Json::Bool(published.is_some()),
    )?;
    set(
        admission,
        &mut object,
        "version",
        match published {
            Some(version) => display(admission, version)?,
            None => Json::Null,
        },
    )?;
    set(admission, &mut object, "digest", text(admission, digest)?)?;
    set(admission, &mut object, "changes", Json::Arr(changes))?;
    set(admission, &mut object, "profiles", Json::Arr(profiles))?;
    set(
        admission,
        &mut object,
        "content_validated",
        Json::Bool(true),
    )?;
    set(
        admission,
        &mut object,
        "profile_activated",
        Json::Bool(false),
    )?;
    Ok(object)
}

fn hex(nibble: u8) -> u8 {
    match nibble {
        0..=9 => b'0' + nibble,
        _ => b'a' + nibble.saturating_sub(10),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn the_policy_is_read_through_eof_and_bounded() {
        let admission = td_alloc::Alloc::UNLIMITED;
        let exact = vec![b'#'; converge::MAX_POLICY_BYTES];
        assert_eq!(
            read_policy(&admission, &mut exact.as_slice())
                .unwrap()
                .len(),
            exact.len()
        );
        let over = vec![b'#'; converge::MAX_POLICY_BYTES + 1];
        assert_eq!(
            read_policy(&admission, &mut over.as_slice()).err(),
            Some("policy-too-large")
        );
        assert_eq!(read_policy(&admission, &mut &b""[..]).unwrap(), b"");
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("broken"))
            }
        }
        assert_eq!(
            read_policy(&admission, &mut Broken).err(),
            Some("policy-read")
        );
    }
    #[test]
    fn finite_attempts_cover_policy_input_profiles_and_the_complete_receipt() {
        let epoch = StoreEpoch::parse("01010101010101010101010101010101").unwrap();
        let version = Version::parse("02020202020202020202020202020202").unwrap();
        let selected = Selection {
            version,
            generation: 4,
        };
        use td_mta::config::profile::Roles;
        let stored = [
            Profile {
                name: "receive",
                roles: Roles::from_bits(Roles::RECEIVE).unwrap(),
                source: b"[limits]\nsmtp_sessions = 12\n[listener \"mx\"]\nkind = \"direct_smtp\"\nsession_limit = 8\nper_peer_limit = 2",
            },
            Profile {
                name: "frontend",
                roles: Roles::from_bits(Roles::JMAP).unwrap(),
                source: b"# keep existing bytes",
            },
        ];
        let input = b"[limits \"receive\"]\nsmtp_sessions = 16\n";
        let mut refused = [false; 5];
        let mut attempt = |ad: &td_alloc::Alloc| {
            let bytes = match read_policy(ad, &mut input.as_slice()) {
                Ok(bytes) => bytes,
                Err(why) => {
                    assert_eq!(why, "capacity");
                    refused[0] = true;
                    return false;
                }
            };
            let policy = match Policy::parse(ad, &bytes) {
                Ok(policy) => policy,
                Err(why) => {
                    assert_eq!(why, converge::Error::Capacity);
                    refused[1] = true;
                    return false;
                }
            };
            let results = match converge_sources(ad, &stored, &policy) {
                Ok(results) => results,
                Err(error) => {
                    assert!(matches!(
                        error,
                        AttemptError::Failed("configuration", "capacity")
                    ));
                    refused[2] = true;
                    return false;
                }
            };
            let profiles = match candidate_profiles(ad, &stored, &results) {
                Ok(profiles) => profiles,
                Err(error) => {
                    assert!(matches!(
                        error,
                        AttemptError::Failed("configuration", "capacity")
                    ));
                    refused[3] = true;
                    return false;
                }
            };
            assert_eq!(profiles.last().unwrap().source, b"# keep existing bytes");
            assert!(profiles
                .first()
                .unwrap()
                .source
                .ends_with(b"\n[limits]\nsmtp_sessions = 16\n"));
            for version in [Some(version), None] {
                let receipt = match report(
                    ad,
                    epoch,
                    selected,
                    stored.iter().map(|p| p.name).zip(&results),
                    true,
                    version,
                    &[0xab; 32],
                ) {
                    Ok(receipt) => receipt,
                    Err(td_alloc::Error) => {
                        refused[4] = true;
                        return false;
                    }
                };
                assert_eq!(
                    receipt.get("published").and_then(Json::as_bool),
                    Some(version.is_some())
                );
                if version.is_none() {
                    assert_eq!(receipt.get("version"), Some(&Json::Null));
                }
                assert_eq!(receipt.get("schema").and_then(Json::as_u64), Some(1));
                assert_eq!(receipt.get("generation").and_then(Json::as_u64), Some(4));
                assert_eq!(
                    receipt.get("profile_activated").and_then(Json::as_bool),
                    Some(false)
                );
                let changes = receipt.get("changes").and_then(Json::as_arr).unwrap();
                assert!(changes
                    .iter()
                    .any(|v| v.get("before").and_then(Json::as_u64) == Some(12)
                        && v.get("after").and_then(Json::as_u64) == Some(16)));
                let summary = receipt
                    .get("profiles")
                    .and_then(Json::as_arr)
                    .unwrap()
                    .first()
                    .unwrap();
                assert_eq!(
                    summary.get("smtp_sessions").and_then(Json::as_u64),
                    Some(16)
                );
                assert_eq!(
                    receipt.get("digest").and_then(Json::as_str),
                    Some("abababababababababababababababababababababababababababababababab")
                );
            }
            true
        };
        td_alloc::with_reservation_limit(0, || {
            assert!((0..1024).any(|n| attempt(&td_alloc::Alloc::new(n))));
        });
        let unrestricted = td_alloc::Alloc::UNLIMITED;
        assert!(attempt(&unrestricted));
        assert!(refused.iter().all(|v| *v));
    }

    #[test]
    fn plan_and_publication_take_exactly_one_shape() {
        let base = [
            "--connection-file",
            "/private/owner",
            "--epoch",
            "01010101010101010101010101010101",
        ];
        let version = ["--version", "02020202020202020202020202020202"];
        let with = |tail: &[&str]| {
            arguments(base.iter().chain(tail.iter()).map(OsString::from)).map(|o| o.version)
        };
        assert!(matches!(with(&version), Some(Some(_))));
        assert!(matches!(with(&["--plan-only"]), Some(None)));
        for tail in [
            &[][..],
            &["--plan-only", version[0], version[1]][..],
            &[version[0], version[1], version[0], version[1]][..],
            &["--plan-only", "--plan-only"][..],
            &["--version"][..],
            &["--version", "nothex"][..],
            &["--request", "x", "--plan-only"][..],
        ] {
            assert!(with(tail).is_none(), "{tail:?}");
        }
        for n in 0..base.len() {
            assert!(arguments(
                base.iter()
                    .take(n)
                    .chain(["--plan-only"].iter())
                    .map(OsString::from)
            )
            .is_none());
        }
    }
}
