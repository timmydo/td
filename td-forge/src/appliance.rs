//! Entry points for the optional td server profile. Never invoke a shell.
use crate::invalid;
use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use migration::{migration, Step};

pub(super) mod backup;
pub(crate) mod inventory;
mod migration;
mod transport;
mod web;

const BIN: &str = "/bin/td-forge";
const DB: &str = "/bin/td-db-server";
const HOME: &str = "/var/home/td-git";
const REPO: &str = "/var/home/td-git/repo";
const RUN: &str = "/run/td-forge";
const IDENTITY: &str = "Forge <forge@td.invalid>";
const INTERVAL: Duration = Duration::from_secs(5);

fn forge(command: &str) -> Command {
    let mut process = Command::new(BIN);
    process
        .current_dir(HOME)
        .env("TD_FORGE_RUN", RUN)
        .args([command, REPO]);
    process
}

fn success(command: &mut Command) -> io::Result<()> {
    if command.status()?.success() {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn field<'a>(cmd: &mut Command, index: usize, buf: &'a mut [u8]) -> io::Result<&'a str> {
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let mut dst = &mut buf[..];
    let read = io::copy(&mut child.stdout.take().ok_or_else(invalid)?, &mut dst);
    let status = child.wait()?;
    let n = read? as usize;
    let line = std::str::from_utf8(buf.get(..n).ok_or_else(invalid)?).map_err(|_| invalid())?;
    line.split_ascii_whitespace()
        .nth(index)
        .filter(|_| status.success())
        .ok_or_else(invalid)
}

fn capture<'a>(cmd: &mut Command, buf: &'a mut [u8]) -> io::Result<&'a str> {
    let mut child = cmd.stdout(Stdio::piped()).spawn()?;
    let mut dst = &mut buf[..];
    let read = io::copy(&mut child.stdout.take().ok_or_else(invalid)?, &mut dst);
    let status = child.wait()?;
    let n = read? as usize;
    if !status.success() {
        return Err(invalid());
    }
    std::str::from_utf8(buf.get(..n).ok_or_else(invalid)?).map_err(|_| invalid())
}

// Ready only once the served store runs the packaged schema. Each probe
// takes the next online step; td-db refuses one it cannot take.
fn database_ready() -> io::Result<()> {
    let packaged = crate::repository::schema_version().ok_or_else(invalid)?;
    let mut buf = [0; 16384];
    let stats = capture(Command::new(DB).args(["stats", "--run", RUN]), &mut buf)?;
    match migration(stats, packaged)? {
        Step::Current => return Ok(()),
        Step::Prepare => {
            let prepared = capture(
                Command::new(DB).args(["prepare", "--run", RUN, "--schema", "/etc/forge.tdb"]),
                &mut buf,
            )?;
            if prepared.contains("to begin") {
                success(Command::new(DB).args(["begin", "--run", RUN]))?;
            }
        }
        Step::Activate => {}
    }
    success(Command::new(DB).args(["activate", "--run", RUN]))
}

fn suite(buf: &mut [u8; 128]) -> io::Result<&str> {
    let value = field(&mut forge("main-policy"), 2, buf)?;
    if value.len() != 64 {
        return Err(invalid());
    }
    Ok(value)
}

fn retry(role: &str) -> Option<[&str; 4]> {
    let mut args = role.strip_prefix("retry ")?.split(' ');
    let (name, ticket, job, state) = (args.next()?, args.next()?, args.next()?, args.next()?);
    let digest =
        |s: &str| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (args.next().is_none()
        && atom(name)
        && digest(ticket)
        && digest(job)
        && matches!(state, "running" | "fail"))
    .then_some([name, ticket, job, state])
}

fn atom(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// Where a forced key's request goes. Only `operator` reaches the
/// operator commands; every delegate gets its one fixed service.
#[derive(Debug, PartialEq, Eq)]
enum Route<'a> {
    Retry([&'a str; 4]),
    Operator,
    Backup,
    Agent(&'a str, &'a str),
    Builder(&'a str),
    Advisor(&'a str),
    Worker(&'a str),
    Reader,
}

fn route<'a>(role: &'a str, request: &str) -> Option<Route<'a>> {
    if let Some(job) = retry(role).filter(|_| request == "ready") {
        return Some(Route::Retry(job));
    }
    let mut words = role.split(' ');
    Some(
        match (words.next(), words.next(), words.next(), words.next()) {
            (Some("operator"), None, None, None) => Route::Operator,
            (Some("backup"), None, None, None) => Route::Backup,
            // `td-forge ssh` admits only Git, task and feedback requests.
            (Some("agent"), Some(name), Some(grant), None) => Route::Agent(name, grant),
            (Some("builder"), Some(name), None, None) if request == "ready" => Route::Builder(name),
            (Some("advisor"), Some(name), None, None) if request == "brief" => Route::Advisor(name),
            (Some("worker"), Some(name), None, None) if request == "checks" => Route::Worker(name),
            (Some("reader"), None, None, None)
                if matches!(
                    request,
                    "git-upload-pack 'td.git'" | "git-upload-pack '/td.git'"
                ) =>
            {
                Route::Reader
            }
            _ => return None,
        },
    )
}

// Only a forced key command gets SSH_ORIGINAL_COMMAND from td-sshd.
// An ordinary key asking to execute "operator" cannot select a role.
pub(super) fn session(role: &str) -> io::Result<()> {
    let request = std::env::var("SSH_ORIGINAL_COMMAND").map_err(|_| invalid())?;
    match route(role, &request).ok_or_else(invalid)? {
        Route::Retry([name, ticket, job, state]) => Err(forge("serve-ready")
            .args([name, IDENTITY, suite(&mut [0; 128])?, ticket, job, state])
            .exec()),
        Route::Operator => operator(&request),
        Route::Backup => backup::serve(DB, RUN, REPO),
        Route::Agent(name, grant) => Err(forge("ssh").args(["td.git", name, grant]).exec()),
        Route::Builder(name) => Err(forge("serve-ready")
            .args([name, IDENTITY, suite(&mut [0; 128])?])
            .exec()),
        Route::Advisor(name) => Err(forge("serve-advisor").arg(name).exec()),
        Route::Worker(name) => Err(forge("serve-builder")
            .args([name, IDENTITY, suite(&mut [0; 128])?])
            .exec()),
        Route::Reader => Err(Command::new(BIN)
            .env("TD_FORGE_RUN", RUN)
            .args(["upload-ref", "refs/heads/main", REPO])
            .exec()),
    }
}

fn bindings(text: &str) -> bool {
    text.lines().all(|line| {
        let Some((role, key)) = line
            .strip_prefix("restrict,command=\"")
            .and_then(|s| s.split_once("\" ssh-ed25519 "))
        else {
            return false;
        };
        !key.is_empty()
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
            && inventory::delegation(role).is_some()
    })
}

fn keys() -> io::Result<()> {
    let mut buf = [0; 65537];
    let n = io::copy(
        &mut io::stdin().lock().take(buf.len() as u64),
        &mut &mut buf[..],
    )? as usize;
    let data = buf.get(..n).filter(|_| n < buf.len()).ok_or_else(invalid)?;
    if !bindings(std::str::from_utf8(data).map_err(|_| invalid())?) {
        return Err(invalid());
    }
    td_fs::private_dir(Path::new(".ssh"))?;
    std::fs::File::open(HOME)?.sync_all()?;
    td_fs::replace(Path::new(".ssh/authorized_keys"), data, 0o600)
}

fn import() -> io::Result<()> {
    let dir = td_fs::TempDir::new_in(Path::new(HOME), "import")?;
    let mut buf = [0; 256];
    let file = td_alloc::format_into(
        &mut buf,
        format_args!("{}/main.bundle", dir.path().display()),
    )
    .map_err(|_| invalid())?;
    let limit = td_git::pack::MAX_PACK as u64 + 513;
    if io::copy(
        &mut io::stdin().lock().take(limit),
        &mut std::fs::File::create_new(file)?,
    )? >= limit
    {
        return Err(invalid());
    }
    success(forge("update-refs").args(["refs/heads/main", "-", file]))
}

/// Operator requests passed to the CLI word for word, without REPO.
const FORWARDED: &[&str] = &[
    "init",
    "agents",
    "agent-pushes",
    "set-agent",
    "assign-task",
    "task",
    "advisor",
    "set-advisor",
    "builders",
    "set-builder",
    "builder-status",
    "builder-log",
    "job-builder",
    "job-log",
    "retry-check",
    "complete-check",
    "main-policy",
    "protect-main",
    "show-ref",
    "queue",
    "candidate-status",
    "candidate-log",
    "candidate-bundle",
    "submission-log",
    "comment",
    "request-changes",
    "feedback",
    "review-log",
    "mark-review",
    "inbox",
    "candidate-diff",
    "candidate-series",
    "candidate-diff-series",
    "approve",
    "override-checks",
    "set-main",
    "land",
    "landing-log",
    "landed-bundle",
    "mirrors",
    "mirror-status",
    "mirror-log",
    "check-status",
    "check-log",
    "check-report",
];

/// The CLI invocation for a forwarded operator request. The client's
/// words follow REPO unchanged, so a reason keeps its spacing.
fn forwarded(request: &str) -> Option<Command> {
    let mut words = request.split(' ');
    let op = words.next()?;
    FORWARDED.contains(&op).then(|| {
        let mut cli = forge(op);
        cli.args(words);
        cli
    })
}

fn operator(request: &str) -> io::Result<()> {
    std::env::set_current_dir(HOME)?;
    let mut words = request.split(' ');
    let op = words.next().ok_or_else(invalid)?;
    match op {
        "keys" if words.next().is_none() => keys(),
        "pair-review" | "revoke-review" | "register-passkey" | "revoke-passkeys" => {
            Err(Command::new(BIN)
                .args([op, "/run/td-review-web"])
                .args(words)
                .exec())
        }
        "import" if words.next().is_none() => import(),
        "https-status" | "enable-https" | "set-review-host" => web::activation(op, words),
        "publish-key" => match (words.next(), words.next()) {
            (Some(name), None) => transport::public_key(name),
            _ => Err(invalid()),
        },
        "resume-mirror" => {
            let (Some(name @ ("primary" | "backup")), Some(token), None) =
                (words.next(), words.next(), words.next())
            else {
                return Err(invalid());
            };
            Err(forge(op)
                .args([name, token, "--", BIN, "appliance", name])
                .exec())
        }
        "add-mirror" | "publish" => {
            let (Some(name @ ("primary" | "backup")), Some(ticket), Some(result), Some(old), None) = (
                words.next(),
                words.next(),
                words.next(),
                words.next(),
                words.next(),
            ) else {
                return Err(invalid());
            };
            Err(forge(op)
                .args([name, ticket, result, old, "--", BIN, "appliance", name])
                .exec())
        }
        _ => forwarded(request).map_or_else(|| Err(invalid()), |mut cli| Err(cli.exec())),
    }
}

pub(super) fn service(role: &str) -> io::Result<()> {
    match role {
        "database" => {
            std::env::set_current_dir(HOME)?;
            if !Path::new("db").try_exists()? {
                if Path::new(REPO).try_exists()? {
                    return Err(invalid());
                }
                success(Command::new(DB).args([
                    "create",
                    "--store",
                    "db",
                    "--size",
                    "64M",
                    "--schema",
                    "/etc/forge.tdb",
                ]))?;
            }
            Err(Command::new(DB)
                .args([
                    "serve",
                    "--store",
                    "db",
                    "--run",
                    RUN,
                    "--config",
                    "/etc/forge-db.conf",
                ])
                .exec())
        }
        "database-ready" => database_ready(),
        "prepare" => loop {
            if Path::new(REPO).try_exists()? {
                if let Ok(hash) = suite(&mut [0; 128]) {
                    return Err(forge("prepare-live").args([IDENTITY, hash, "5"]).exec());
                }
            }
            std::thread::sleep(INTERVAL);
        },
        "watch-primary" | "watch-backup" => {
            let name = role.strip_prefix("watch-").ok_or_else(invalid)?;
            while !Path::new(REPO).try_exists()?
                || !transport::listening(name)
                || !matches!(
                    field(forge("mirror-status").arg(name), 1, &mut [0; 512]),
                    Ok("pending" | "retry" | "current")
                )
            {
                std::thread::sleep(INTERVAL);
            }
            Err(forge("publish-live")
                .args([name, "5", "--", BIN, "appliance", name])
                .exec())
        }
        "primary" | "backup" => transport::connect(role),
        "start-review-https" => web::start_review(),
        "review-https" | "review-scgi" => web::service(role),
        "serve-primary" | "serve-backup" => {
            transport::serve(role.strip_prefix("serve-").ok_or_else(invalid)?)
        }
        _ => Err(invalid()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn database_ready_takes_one_online_step() {
        let stats = |version: u64, state: &str| {
            format!("version {version}\ncommit_seq 9\nmigration {state}\nslot 3 role 1\n")
        };
        let packaged = crate::repository::schema_version().unwrap();
        assert!(packaged >= 2);
        for state in ["none", "prepared", "begun", "ready", "failed"] {
            assert_eq!(
                migration(&stats(packaged, state), packaged).unwrap(),
                Step::Current
            );
        }
        let old = packaged - 1;
        for (state, step) in [
            ("none", Step::Prepare),
            ("prepared", Step::Prepare),
            ("begun", Step::Activate),
            ("ready", Step::Activate),
        ] {
            assert_eq!(migration(&stats(old, state), packaged).unwrap(), step);
        }
        assert!(migration(&stats(old, "failed"), packaged).is_err());
        assert!(migration(&stats(packaged + 1, "none"), packaged).is_err());
        // td-db would refuse the jump; the probe names the way through.
        let behind = migration(&stats(packaged - 2, "none"), packaged).unwrap_err();
        assert_eq!(
            behind.to_string(),
            format!(
                "update to an intermediate forge first: store v{}, binary v{packaged}",
                packaged - 2
            )
        );
        assert!(behind.get_ref().unwrap().is::<migration::Behind>());
        assert!(migration("migration none\n", packaged).is_err());
        assert!(migration("version x\nmigration none\n", packaged).is_err());
        let prefixed = format!("versions 1\nversion {}\nmigration none\n", packaged - 1);
        assert!(migration(&prefixed, packaged).is_ok());
    }

    #[test]
    fn operator_overrides_checks_with_a_spaced_reason() {
        let ticket = "a".repeat(64);
        let result = "b".repeat(40);
        let request = format!("override-checks {ticket} {result} landed  elsewhere");
        let cli = forwarded(&request).unwrap();
        assert_eq!(cli.get_program(), BIN);
        assert!(cli.get_args().eq([
            "override-checks",
            REPO,
            &ticket,
            &result,
            "landed",
            "",
            "elsewhere"
        ]));
        assert!(cli
            .get_envs()
            .any(|(k, v)| k == "TD_FORGE_RUN" && v == Some(RUN.as_ref())));
        for refused in [
            "override-check",
            "override-checks-x",
            "",
            " override-checks",
        ] {
            assert!(forwarded(refused).is_none(), "{refused}");
        }
        assert!(forwarded("approve t r 0 -").is_some());
    }

    #[test]
    fn only_the_operator_sets_main() {
        let old = "a".repeat(40);
        let request = format!("set-main refs/heads/catch-up {old} catch  up");
        assert_eq!(route("operator", &request), Some(Route::Operator));
        let cli = forwarded(&request).unwrap();
        assert!(cli.get_args().eq([
            "set-main",
            REPO,
            "refs/heads/catch-up",
            &old,
            "catch",
            "",
            "up"
        ]));
        // Delegates keep their one service whatever they ask for.
        let digest = "b".repeat(64);
        let retry = format!("retry laptop {digest} {digest} fail");
        for role in [
            "agent alpha 1.abc",
            "builder b1",
            "worker w1",
            "advisor critic",
            "reader",
            "backup",
            &retry,
        ] {
            assert_ne!(route(role, &request), Some(Route::Operator), "{role}");
            assert!(matches!(
                route(role, &request),
                None | Some(Route::Agent(..) | Route::Backup)
            ));
        }
        assert_eq!(
            route("agent alpha 1.abc", &request),
            Some(Route::Agent("alpha", "1.abc"))
        );
        assert_eq!(route("builder b1", "ready"), Some(Route::Builder("b1")));
        assert_eq!(route("worker w1", "checks"), Some(Route::Worker("w1")));
        assert_eq!(route("operator extra", &request), None);
    }

    #[test]
    fn only_delegated_forced_keys() {
        assert!(bindings("restrict,command=\"agent alpha 1.abc\" ssh-ed25519 ab+/=\nrestrict,command=\"builder b1\" ssh-ed25519 ab\n"));
        assert!(bindings(""));
        assert!(bindings("restrict,command=\"backup\" ssh-ed25519 ab"));
        assert!(bindings(
            "restrict,command=\"advisor critic\" ssh-ed25519 ab"
        ));
        let digest = "a".repeat(64);
        let grant = format!("retry laptop {digest} {digest} fail");
        assert!(bindings(&format!(
            "restrict,command=\"{grant}\" ssh-ed25519 abc"
        )));
        assert!(retry(&format!("{grant} extra")).is_none());
        assert!(retry(&grant.replace(&digest, &digest.to_uppercase())).is_none());
        for bad in [
            "operator",
            "backup extra",
            "backup-store",
            "builder",
            "advisor critic extra",
            "advisor ../x",
            "retry b t j fail",
            "agent x y z",
            "builder x\",command=\"operator",
            "agent x y\n",
            "builder ../x",
        ] {
            assert!(!bindings(&format!(
                "restrict,command=\"{bad}\" ssh-ed25519 key"
            )));
        }
        assert!(!bindings("ssh-ed25519 abc"));
    }
}
