//! Local launcher and independently retained production deployment supervisor.
#![deny(unsafe_code)]
mod activate;
mod common;
mod isolation;
mod journald;
mod launcher;
mod physical;
#[cfg(test)]
#[path = "tests/postgres_fixture.rs"]
mod postgres_fixture;
mod postgres_minors;
mod probes;
mod readiness;
mod service_database;
#[path = "../../signal_sys.rs"]
mod signal_sys;
mod space;
mod target;
mod tddb;
#[cfg(test)]
#[path = "tests/tls_fixture.rs"]
mod tls_fixture;
use common::{child_in, require_in, Host};
use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    process::ExitCode,
};
use td_alloc::Alloc;
type DeployError = Box<dyn std::error::Error + Send + Sync>;
pub type R<T> = Result<T, DeployError>;
fn load_job(admission: &Alloc, work: &Path, owner: u32) -> R<td_json::Json> {
    let path = child_in(admission, work, "job.json")?;
    let (mut file, meta) = td_fs::open_real_file(&path, "job")?;
    require_in(
        admission,
        meta.uid() == owner && meta.mode() & 0o7777 == 0o600 && meta.len() <= 4096,
        "invalid production job",
    )?;
    let mut storage = [0; 4096];
    let bytes = storage
        .get_mut(..usize::try_from(meta.len())?)
        .ok_or("invalid production job")?;
    file.read_exact(bytes)?;
    require_in(
        admission,
        file.read(&mut [0])? == 0,
        "job changed while reading",
    )?;
    parse_json_mut(admission, bytes)
}

fn parse_json(admission: &Alloc, bytes: &[u8]) -> R<td_json::Json> {
    let mut input = Vec::new();
    td_alloc::extend_from_slice_in(admission, &mut input, bytes)?;
    parse_json_mut(admission, &mut input)
}

fn parse_json_mut(admission: &Alloc, bytes: &mut [u8]) -> R<td_json::Json> {
    let capacity = 1 + bytes
        .iter()
        .filter(|b| matches!(b, b'[' | b'{' | b':' | b','))
        .count();
    let mut tokens = td_alloc::filled_vec(admission, capacity, td_json::arena::Token::EMPTY)?;
    let max_bytes = bytes.len();
    let doc = td_json::arena::parse(
        bytes,
        &mut tokens,
        td_json::arena::ParseLimits {
            max_bytes,
            max_tokens: capacity,
            max_depth: td_json::MAX_DEPTH,
        },
    )?;
    owned_value(admission, doc.root())
}

fn owned_value(admission: &Alloc, value: td_json::arena::Value<'_>) -> R<td_json::Json> {
    use td_json::Json;
    Ok(if let Some(fields) = value.as_object() {
        // The arena indexes object keys in sorted order; receipts retain wire order.
        let mut sorted = td_alloc::with_capacity_in(admission, fields.len())?;
        for field in fields {
            td_alloc::push_in(admission, &mut sorted, field)?;
        }
        sorted.sort_unstable_by_key(|(_, child)| child.token_index());
        let mut pairs = td_alloc::with_capacity_in(admission, sorted.len())?;
        for (key, child) in sorted {
            td_alloc::push_in(
                admission,
                &mut pairs,
                (
                    td_alloc::string_in(admission, key)?,
                    owned_value(admission, child)?,
                ),
            )?;
        }
        Json::Obj(pairs)
    } else if let Some(items) = value.as_array() {
        let mut array = td_alloc::with_capacity_in(admission, items.len())?;
        for child in items {
            td_alloc::push_in(admission, &mut array, owned_value(admission, child)?)?;
        }
        Json::Arr(array)
    } else if let Some(s) = value.as_str() {
        Json::Str(td_alloc::string_in(admission, s)?)
    } else if let Some(n) = value.as_number() {
        Json::Num(td_alloc::string_in(admission, n)?)
    } else if let Some(b) = value.as_bool() {
        Json::Bool(b)
    } else {
        Json::Null
    })
}
// Every job but an activation names its operation.
fn check_mode(admission: &Alloc, job: &td_json::Json, mode: &str) -> R<()> {
    let declared = match job.get("mode") {
        None => None,
        Some(value) => Some(value.as_str().ok_or("invalid job mode")?),
    };
    require_in(
        admission,
        declared
            == match mode {
                "postgres-binaries"
                | "postgres-to-debian"
                | "retire-rollback"
                | "recover"
                | "rollback"
                | "restore-shared-services"
                | "refresh-notifications"
                | "converge-config"
                | "tddb-bench"
                | "tddb-rehearsal" => Some(mode),
                _ => None,
            },
        "job operation does not match the requested mode",
    )
}
fn supervise(host: &Host, mode: &str) -> R<()> {
    let admission = host.admission();
    let work = std::env::current_dir()?;
    let operator = Path::new("/var/lib/td-mta-operator");
    let meta = fs::symlink_metadata(&work)?;
    require_in(
        admission,
        work.parent() == Some(operator)
            && meta.is_dir()
            && meta.uid() == 0
            && meta.mode() & 0o7777 == 0o700,
        "private production job required",
    )?;
    let result = operate(host, &work, operator, mode);
    if let Err(error) = &result {
        host.begin_compensation();
        let admission = host.admission();
        // The refusal matters more than a failure to record it.
        if let Err(e) = td_alloc::format_in(admission, format_args!("{error}"))
            .map_err(Into::into)
            .and_then(|text| refused(admission, &work, &text))
        {
            eprintln!("td-mta-deploy: the refusal was not recorded: {e}");
        }
    }
    result
}
/// The launcher reads a job's end from its receipt. A job refused before
/// it reserved one records why beside where the receipt would be.
fn refused(admission: &Alloc, work: &Path, error: &str) -> R<()> {
    if child_in(admission, work, "receipt.json")?.try_exists()? {
        return Ok(());
    }
    let mut record = td_json::Json::Obj(Vec::new());
    common::set_in(
        admission,
        &mut record,
        "status",
        td_json::Json::Str(td_alloc::string_in(admission, "refused")?),
    )?;
    common::set_in(
        admission,
        &mut record,
        "error",
        td_json::Json::Str(td_alloc::string_in(admission, error)?),
    )?;
    common::durable(admission, &child_in(admission, work, REFUSAL)?, &record)
}
/// The record of a job refused before it reserved its receipt.
const REFUSAL: &str = "refusal.json";
/// Another job holds the host; the launcher reports it as busy.
pub(crate) const LOCKED: &str = "another production operation owns the activation lock";
fn operate(host: &Host, work: &Path, operator: &Path, mode: &str) -> R<()> {
    let job = load_job(host.admission(), work, 0)?;
    check_mode(host.admission(), &job, mode)?;
    let lock = OpenOptions::new()
        .write(true)
        .truncate(false)
        .create(true)
        .mode(0o600)
        .open(child_in(host.admission(), operator, "activation.lock")?)?;
    File::try_lock(&lock).map_err(|_| LOCKED)?;
    common::block_signals()?;
    let result = activate::run(host, work, job, mode);
    if mode == "postgres-binaries" {
        // Once this job holds the lock its uploaded NARs go whatever the
        // outcome; a store path keeps none.
        result.and(activate::discard_nars(work))
    } else {
        result
    }
}
fn run() -> R<()> {
    let host = common::Host::default();
    let mut args = Vec::new();
    for a in std::env::args().skip(1) {
        td_alloc::push_in(host.admission(), &mut args, a)?;
    }
    match args.as_slice() {
        [s, rest @ ..] if s == "__isolation" => isolation::helper(host.admission(), rest),
        [s] if s == "--activate" => supervise(&host, "activate"),
        [s] if s == "--postgres-binaries" => supervise(&host, "postgres-binaries"),
        [s] if s == "--postgres-to-debian" => supervise(&host, "postgres-to-debian"),
        [s] if s == "--retire-rollback" => supervise(&host, "retire-rollback"),
        [s] if s == "--recover" => supervise(&host, "recover"),
        [s] if s == "--rollback" => supervise(&host, "rollback"),
        [s] if s == "--converge-config" => supervise(&host, "converge-config"),
        [s] if s == "--restore-shared-services" => supervise(&host, "restore-shared-services"),
        [s] if s == "--refresh-notifications" => supervise(&host, "refresh-notifications"),
        [s] if s == "--td-db-bench" => supervise(&host, "tddb-bench"),
        [s] if s == "--td-db-rehearsal" => supervise(&host, "tddb-rehearsal"),
        [s, rest @ ..]
            if Path::new(s)
                .file_name()
                .is_some_and(|name| name == "deploy") =>
        {
            launcher::run(&host, rest)
        }
        _ => launcher::run(&host, &args),
    }
}
fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("td-mta-deploy: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    pub(crate) static UNLIMITED: Alloc = Alloc::UNLIMITED;

    #[allow(clippy::panic)]
    pub(crate) fn admitted<T>(mut operation: impl FnMut(&td_alloc::Alloc) -> R<T>) -> T {
        for limit in 0..256 {
            match operation(&td_alloc::Alloc::new(limit)) {
                Ok(value) => return value,
                Err(error) => assert!(common::allocation_error(&*error), "{error}"),
            }
        }
        panic!("operation never admitted")
    }

    #[test]
    fn a_refusal_before_the_receipt_is_recorded_beside_it() -> R<()> {
        let dir = td_fs::TempDir::new("deploy-refusal")?;
        admitted(|admission| {
            refused(admission, dir.path(), LOCKED)
                .inspect_err(|_| assert!(!dir.path().join(REFUSAL).exists()))
        });
        let record = td_json::parse(&fs::read_to_string(dir.path().join(REFUSAL))?)?;
        assert_eq!(
            record.get("error").and_then(td_json::Json::as_str),
            Some(LOCKED)
        );
        assert_eq!(
            record.get("status").and_then(td_json::Json::as_str),
            Some("refused")
        );
        // Once the job has its receipt, the receipt says how it ended.
        fs::remove_file(dir.path().join(REFUSAL))?;
        fs::write(dir.path().join("receipt.json"), "{}")?;
        refused(&UNLIMITED, dir.path(), "later")?;
        assert!(!dir.path().join(REFUSAL).exists());
        Ok(())
    }

    #[test]
    fn job_input_is_bounded_and_spends_the_caller_allowance() -> R<()> {
        let dir = td_fs::TempDir::new("deployment-input")?;
        let path = dir.path().join("job.json");
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)?;
        let owner = file.metadata()?.uid();
        std::io::Write::write_all(&mut file, br#"{"mode":"recover"}"#)?;
        let job = admitted(|admission| load_job(admission, dir.path(), owner));
        assert_eq!(
            job.get("mode").and_then(td_json::Json::as_str),
            Some("recover")
        );
        (|| -> R<()> {
            let zero = Alloc::new(0);
            check_mode(&zero, &job, "recover")?;
            assert!(check_mode(&zero, &job, "rollback")
                .is_err_and(|error| common::allocation_error(&*error)));
            Ok(())
        })()?;
        use std::io::Seek;
        file.set_len(0)?;
        file.rewind()?;
        let unordered = r#"{"z":[1e2,null,true,{"y":"x","a":false}],"a":"last"}"#;
        std::io::Write::write_all(&mut file, unordered.as_bytes())?;
        assert_eq!(
            admitted(|admission| load_job(admission, dir.path(), owner)).to_string(),
            unordered
        );
        file.set_len(4097)?;
        assert!(load_job(&UNLIMITED, dir.path(), owner)
            .is_err_and(|e| e.to_string() == "invalid production job"));
        Ok(())
    }

    #[test]
    fn only_a_job_naming_a_postgres_operation_runs_it() -> R<()> {
        let plain = td_json::parse(r#"{"revision":"r"}"#)?;
        let other = td_json::parse(r#"{"revision":"r","mode":"activate"}"#)?;
        check_mode(&UNLIMITED, &plain, "activate")?;
        assert!(check_mode(&UNLIMITED, &other, "activate").is_err());
        for mode in ["restore-shared-services", "refresh-notifications"] {
            let named = td_json::parse(&format!(r#"{{"revision":"r","mode":"{mode}"}}"#))?;
            check_mode(&UNLIMITED, &named, mode)?;
            assert!(check_mode(&UNLIMITED, &plain, mode).is_err());
            assert!(check_mode(&UNLIMITED, &named, "activate").is_err());
        }
        let binaries = td_json::parse(r#"{"revision":"r","mode":"postgres-binaries"}"#)?;
        check_mode(&UNLIMITED, &binaries, "postgres-binaries")?;
        assert!(check_mode(&UNLIMITED, &plain, "postgres-binaries").is_err());
        assert!(check_mode(&UNLIMITED, &binaries, "activate").is_err());
        assert!(check_mode(
            &UNLIMITED,
            &td_json::parse(r#"{"mode":1}"#)?,
            "postgres-binaries"
        )
        .is_err());
        let retire = td_json::parse(r#"{"revision":"r","mode":"retire-rollback"}"#)?;
        check_mode(&UNLIMITED, &retire, "retire-rollback")?;
        assert!(check_mode(&UNLIMITED, &plain, "retire-rollback").is_err());
        assert!(check_mode(&UNLIMITED, &retire, "activate").is_err());
        assert!(check_mode(&UNLIMITED, &retire, "postgres-binaries").is_err());
        let back = td_json::parse(r#"{"revision":"r","mode":"postgres-to-debian"}"#)?;
        check_mode(&UNLIMITED, &back, "postgres-to-debian")?;
        assert!(check_mode(&UNLIMITED, &back, "postgres-binaries").is_err());
        assert!(check_mode(&UNLIMITED, &binaries, "postgres-to-debian").is_err());
        assert!(check_mode(&UNLIMITED, &plain, "postgres-to-debian").is_err());
        let converge = td_json::parse(r#"{"revision":"r","mode":"converge-config"}"#)?;
        check_mode(&UNLIMITED, &converge, "converge-config")?;
        assert!(check_mode(&UNLIMITED, &converge, "activate").is_err());
        assert!(check_mode(&UNLIMITED, &plain, "converge-config").is_err());
        assert!(check_mode(&UNLIMITED, &binaries, "converge-config").is_err());
        for mode in ["tddb-bench", "tddb-rehearsal"] {
            let named = td_json::parse(&format!(r#"{{"revision":"r","mode":"{mode}"}}"#))?;
            check_mode(&UNLIMITED, &named, mode)?;
            assert!(check_mode(&UNLIMITED, &plain, mode).is_err());
            assert!(check_mode(&UNLIMITED, &named, "activate").is_err());
            assert!(check_mode(&UNLIMITED, &converge, mode).is_err());
        }
        for other in ["recover", "rollback"] {
            let job = td_json::parse(&format!(r#"{{"revision":"r","mode":"{other}"}}"#))?;
            assert!(check_mode(&UNLIMITED, &job, "converge-config").is_err());
            assert!(check_mode(&UNLIMITED, &converge, other).is_err());
        }
        Ok(())
    }
}
