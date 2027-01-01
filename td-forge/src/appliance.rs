//! Entry points for the optional td server profile. Never invoke a shell.
use crate::invalid;
use crate::keys::retry;
use std::io::{self, Read, Write};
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
const AUTHORIZED: &str = "/var/home/td-git/.ssh/authorized_keys";
const RUN: &str = "/run/td-forge";
/// Where td-admin says that a restart waits or comes.
const RESTART: &str = "/run/td-restart/state";
const IDENTITY: &str = "Forge <forge@td.invalid>";
const INTERVAL: Duration = Duration::from_secs(5);

fn forge(command: &str) -> Command {
    let mut process = Command::new(BIN);
    process
        .current_dir(HOME)
        .env("TD_FORGE_RUN", RUN)
        .env("TD_FORGE_RESTART", RESTART)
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

// Run `cmd` with `input` on its stdin, which it reads whole before it
// writes, and its stdout in `buf`.
fn capture<'a>(cmd: &mut Command, input: &[u8], buf: &'a mut [u8]) -> io::Result<&'a str> {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    // Dropping stdin after the write ends the input.
    let sent = match child.stdin.take() {
        Some(mut stdin) => stdin.write_all(input),
        None => Err(invalid()),
    };
    let mut dst = &mut buf[..];
    let read = match child.stdout.take() {
        Some(mut stdout) => io::copy(&mut stdout, &mut dst),
        None => Err(invalid()),
    };
    let status = child.wait()?;
    let n = read? as usize;
    if !status.success() {
        return Err(invalid());
    }
    sent?;
    std::str::from_utf8(buf.get(..n).ok_or_else(invalid)?).map_err(|_| invalid())
}

// Ready only once the served store runs the packaged schema. A store
// behind it migrates one version at a time, each from the schema text
// this build carries. Every step starts from `stats`, so after a failed
// probe or a server restart the next probe resumes where the store is.
fn database_ready() -> io::Result<()> {
    let packaged = crate::repository::schema_version().ok_or_else(invalid)?;
    let mut buf = [0; 16384];
    for _ in 0..=migration::EARLIER.len() {
        let stats = capture(
            Command::new(DB).args(["stats", "--run", RUN]),
            &[],
            &mut buf,
        )?;
        let Step::Next { version, begun } = migration(stats, packaged)? else {
            return sync_keys();
        };
        if !begun {
            let schema = migration::schema(version, packaged, crate::repository::SCHEMA)
                .ok_or_else(invalid)?;
            // td-db-server reads the schema from a path: here its stdin.
            let prepare = ["prepare", "--run", RUN, "--schema", "/proc/self/fd/0"];
            let prepared = capture(Command::new(DB).args(prepare), schema, &mut buf)?;
            if prepared.contains("to begin") {
                success(Command::new(DB).args(["begin", "--run", RUN]))?;
            }
        }
        // Refused while the version's builds run: a later probe retries.
        success(Command::new(DB).args(["activate", "--run", RUN]))?;
    }
    Err(invalid())
}

// td-git's delegated keys, derived from the store. The first run on a
// store imports the file the replaced whole-file command installed.
fn sync_keys() -> io::Result<()> {
    success(forge("sync-keys").arg(AUTHORIZED))
}

// A change to the delegated keys, then the derived file. The file is
// rewritten even after a refused change, so repeating a change whose
// derivation failed brings the file back to the table.
fn change_keys(op: &str, words: std::str::Split<'_, char>) -> io::Result<()> {
    let changed = success(forge(op).args(words));
    sync_keys()?;
    changed
}

// The forge's public host key, for a client to pin. The operator's own
// connection authenticated the forge by this key.
fn host_key() -> io::Result<()> {
    let mut buf = [0; 256];
    let inventory::List::Text(text) = inventory::Source::Server.load(&mut buf)? else {
        return Err(invalid());
    };
    let mut out = [0; 68];
    let key = host_key_blob(text, &mut out).ok_or_else(invalid)?;
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "ssh-ed25519 {key}")?;
    stdout.flush()
}

// The canonical key of a `ssh-ed25519 KEY [COMMENT]` public key file.
fn host_key_blob<'o>(text: &str, out: &'o mut [u8; 68]) -> Option<&'o str> {
    let mut fields = text.split_ascii_whitespace();
    let (Some("ssh-ed25519"), Some(key)) = (fields.next(), fields.next()) else {
        return None;
    };
    crate::keys::Key::parse(key)?.base64(out)
}

/// The space, growth and log lines of `td-db-server stats`, in order.
const DB_STATS: &[&str] = &[
    "size_bytes",
    "size_max_bytes",
    "prefix_bytes",
    "used_bytes",
    "pending_bytes",
    "reserve_bytes",
    "usable_bytes",
    "space_refusals",
    "grow_state",
    "grow_target_bytes",
    "grows",
    "grow_failures",
    "log_used",
    "log_capacity",
];

// The store's headroom, for an operator who cannot reach the admin socket.
fn db_stats() -> io::Result<()> {
    let mut buf = [0; 16384];
    let stats = capture(
        Command::new(DB).args(["stats", "--run", RUN]),
        &[],
        &mut buf,
    )?;
    let mut stdout = io::stdout().lock();
    headroom(stats, &mut stdout)?;
    stdout.flush()
}

fn stat<'a>(stats: &'a str, name: &str) -> Option<&'a str> {
    let mut values = stats
        .lines()
        .filter_map(|line| line.strip_prefix(name)?.strip_prefix(' '));
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

// The selected lines, then what ordinary writes can still take once the
// store has grown to its maximum, and how full that makes it. The
// reserve counts as full: inserts never take it. Every line is checked
// before any is written.
fn headroom(stats: &str, out: &mut impl Write) -> io::Result<()> {
    for name in DB_STATS {
        let value = stat(stats, name).ok_or_else(invalid)?;
        let valid = match *name {
            "grow_state" => matches!(value, "off" | "idle" | "filling" | "waiting" | "at-max"),
            _ => value.bytes().all(|b| b.is_ascii_digit()) && value.parse::<u64>().is_ok(),
        };
        if !valid {
            return Err(invalid());
        }
    }
    let number = |name| {
        stat(stats, name)
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(invalid)
    };
    let max = number("size_max_bytes")?;
    let grid = max
        .checked_sub(number("prefix_bytes")?)
        .filter(|grid| *grid > 0)
        .ok_or_else(invalid)?;
    let room = max
        .checked_sub(number("size_bytes")?)
        .and_then(|growth| growth.checked_add(number("usable_bytes").ok()?))
        .filter(|room| *room <= grid)
        .ok_or_else(invalid)?;
    let full = (grid - room)
        .checked_mul(100)
        .ok_or_else(invalid)?
        .div_ceil(grid);
    for name in DB_STATS {
        writeln!(out, "{name} {}", stat(stats, name).ok_or_else(invalid)?)?;
    }
    writeln!(out, "headroom_bytes {room}\nfull_percent {full}")
}

fn suite(buf: &mut [u8; 128]) -> io::Result<&str> {
    let value = field(&mut forge("main-policy"), 2, buf)?;
    if value.len() != 64 {
        return Err(invalid());
    }
    Ok(value)
}

/// Where a forced key's request goes. Only `operator` reaches the
/// operator commands; every delegate gets its one fixed service.
#[derive(Debug, PartialEq, Eq)]
enum Route<'a> {
    Retry([&'a str; 4]),
    Operator,
    Backup,
    Agent(&'a str),
    Builder(&'a str),
    Reviewer(&'a str),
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
            // `td-forge ssh` admits only Git, task, feedback, issue and check requests.
            (Some("agent"), Some(name), None, None) => Route::Agent(name),
            (Some("builder"), Some(name), None, None) if request == "ready" => Route::Builder(name),
            // `td-forge ssh-reviewer` admits only a Git read and a review.
            (Some("reviewer"), Some(name), None, None) => Route::Reviewer(name),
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
// An agent role names the agent; td-forge ssh reads its current grant.
pub(super) fn session(role: &str) -> io::Result<()> {
    let request = std::env::var("SSH_ORIGINAL_COMMAND").map_err(|_| invalid())?;
    match route(role, &request).ok_or_else(invalid)? {
        Route::Retry([name, ticket, job, state]) => Err(forge("serve-ready")
            .args([name, IDENTITY, suite(&mut [0; 128])?, ticket, job, state])
            .exec()),
        Route::Operator => operator(&request),
        Route::Backup => backup::serve(DB, RUN, REPO),
        Route::Agent(name) => Err(forge("ssh").args(["td.git", name]).exec()),
        Route::Builder(name) => Err(forge("serve-ready")
            .args([name, IDENTITY, suite(&mut [0; 128])?])
            .exec()),
        Route::Reviewer(name) => Err(forge("ssh-reviewer").args(["td.git", name]).exec()),
        Route::Worker(name) => Err(forge("serve-builder")
            .args([name, IDENTITY, suite(&mut [0; 128])?])
            .exec()),
        Route::Reader => Err(Command::new(BIN)
            .env("TD_FORGE_RUN", RUN)
            .args(["upload-ref", "refs/heads/main", REPO])
            .exec()),
    }
}

fn import() -> io::Result<()> {
    let dir = td_fs::TempDir::new_in(Path::new(HOME), "import")?;
    let mut buf = [0; 256];
    let file = td_alloc::format_into(
        &mut buf,
        format_args!("{}/main.bundle", dir.path().display()),
    )
    .map_err(|_| invalid())?;
    let limit = td_git::pack::MAX_SNAPSHOT as u64 + 513;
    if io::copy(
        &mut io::stdin().lock().take(limit),
        &mut std::fs::File::create_new(file)?,
    )? >= limit
    {
        return Err(invalid());
    }
    success(forge("update-refs").args(["refs/heads/main", "-", file]))
}

/// Delegated key changes, each followed by deriving the key file.
const KEY_CHANGES: &[&str] = &["add-key", "remove-key"];

/// Operator requests passed to the CLI word for word, without REPO.
pub(super) const FORWARDED: &[&str] = &[
    "init",
    "agents",
    "agent-pushes",
    "list-keys",
    "set-agent",
    "assign-task",
    "task",
    "reviews",
    "review-request",
    "review-auto",
    "set-review-auto",
    "cross-review",
    "set-cross-review",
    "families",
    "set-family",
    "builders",
    "machines",
    "set-builder",
    "builder-status",
    "builder-log",
    "job-builder",
    "job-log",
    "retry-check",
    "main-policy",
    "protect-main",
    "show-ref",
    "ref-log",
    "queue",
    "candidate-status",
    "candidate-log",
    "candidate-bundle",
    "submission-log",
    "comment",
    "lift-hold",
    "request-changes",
    "feedback",
    "review-log",
    "review-audit",
    "triage",
    "mark-review",
    "inbox",
    "candidate-diff",
    "candidate-series",
    "candidate-diff-series",
    "approve",
    "override-checks",
    "set-main",
    "main-size",
    "repack-main",
    "land",
    "land-now",
    "accept-review",
    "unaccept-review",
    "landing-log",
    "landing-policy",
    "land-when-ready",
    "cancel-landing",
    "hold-landing",
    "release-landing",
    "front-landing",
    "standing-approvals",
    "pause-landing",
    "resume-landing",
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
    let known = FORWARDED.contains(&op) || crate::repository::issues::COMMANDS.contains(&op);
    known.then(|| {
        let mut cli = forge(op);
        cli.args(words);
        cli
    })
}

fn operator(request: &str) -> io::Result<()> {
    std::env::set_current_dir(HOME)?;
    dispatch(request)
}

// A refused request must not read as a failure of a command that ran.
fn unrecognized() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "unrecognized operator request")
}

fn dispatch(request: &str) -> io::Result<()> {
    let mut words = request.split(' ');
    let op = words.next().ok_or_else(unrecognized)?;
    match op {
        op if KEY_CHANGES.contains(&op) => change_keys(op, words),
        "host-key" if words.next().is_none() => host_key(),
        "pair-review" | "revoke-review" | "register-passkey" | "revoke-passkeys" => {
            Err(Command::new(BIN)
                .args([op, "/run/td-review-web"])
                .args(words)
                .exec())
        }
        "import" if words.next().is_none() => import(),
        "db-stats" if words.next().is_none() => db_stats(),
        "https-status" | "enable-https" | "set-review-host" => web::activation(op, words),
        "publish-key" => match (words.next(), words.next()) {
            (Some(name @ ("primary" | "backup")), None) => transport::public_key(name),
            _ => Err(unrecognized()),
        },
        "resume-mirror" => {
            let (Some(name @ ("primary" | "backup")), Some(token), None) =
                (words.next(), words.next(), words.next())
            else {
                return Err(unrecognized());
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
                return Err(unrecognized());
            };
            Err(forge(op)
                .args([name, ticket, result, old, "--", BIN, "appliance", name])
                .exec())
        }
        _ => forwarded(request).map_or_else(|| Err(unrecognized()), |mut cli| Err(cli.exec())),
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
                    // No operator request of this profile runs one by hand.
                    if success(&mut forge("free-checks")).is_err() {
                        let _ = writeln!(
                            io::stderr().lock(),
                            "td-forge: checks that no builder holds were not looked for"
                        );
                    }
                    return Err(forge("prepare-live").args([IDENTITY, hash, "5"]).exec());
                }
            }
            std::thread::sleep(INTERVAL);
        },
        "watch-primary" | "watch-backup" => {
            let name = role.strip_prefix("watch-").ok_or_else(invalid)?;
            while !Path::new(REPO).try_exists()?
                || !transport::listening(name)
                || !field(forge("mirror-status").arg(name), 1, &mut [0; 512]).is_ok_and(publishes)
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

/// Whether the publisher goes on by itself from this state of its mirror.
/// It looks itself whether a `sending` one still has its process.
fn publishes(state: &str) -> bool {
    matches!(state, "pending" | "retry" | "current" | "sending")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_publisher_starts_after_a_send_that_was_cut_off() {
        for state in ["pending", "retry", "current", "sending"] {
            assert!(publishes(state), "{state}");
        }
        for state in ["diverged", "refused", "restore", ""] {
            assert!(!publishes(state), "{state}");
        }
    }

    #[test]
    fn database_ready_steps_through_every_carried_version() {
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
        // Every store from the first deployed version takes its next step.
        for old in 1..packaged {
            let version = old + 1;
            for (state, begun) in [
                ("none", false),
                ("prepared", false),
                ("begun", true),
                ("ready", true),
            ] {
                assert_eq!(
                    migration(&stats(old, state), packaged).unwrap(),
                    Step::Next { version, begun }
                );
            }
            assert!(migration(&stats(old, "failed"), packaged).is_err());
        }
        // One refusal for a store outside the carried range.
        for store in [0, packaged + 1] {
            let refused = migration(&stats(store, "none"), packaged).unwrap_err();
            assert_eq!(
                refused.to_string(),
                format!("this forge migrates stores from v1 to v{packaged}: store v{store}")
            );
            assert!(refused.get_ref().unwrap().is::<migration::Unsupported>());
        }
        assert!(migration("migration none\n", packaged).is_err());
        assert!(migration("version x\nmigration none\n", packaged).is_err());
        let prefixed = format!("versions 1\nversion {}\nmigration none\n", packaged - 1);
        assert!(migration(&prefixed, packaged).is_ok());
        // Truncated output is no verdict, even at the packaged version.
        assert!(migration(&format!("version {packaged}\n"), packaged).is_err());
    }

    // A stand-in for `td-db-server prepare`: it reads the whole schema
    // by its stdin's path, then writes.
    #[test]
    #[ignore = "child of capture_feeds_a_schema_past_the_pipe_buffer"]
    fn capture_child() {
        if std::env::var_os("TD_FORGE_CAPTURE_CHILD").is_none() {
            return;
        }
        let input = std::fs::read("/proc/self/fd/0").unwrap();
        let sum: u64 = input.iter().map(|&b| u64::from(b)).sum();
        println!("read {} {sum}", input.len());
        std::process::exit(i32::from(input.is_empty()));
    }

    #[test]
    fn capture_feeds_a_schema_past_the_pipe_buffer() {
        let exe = std::env::current_exe().unwrap();
        let child = || {
            let mut cmd = Command::new(&exe);
            cmd.args([
                "--exact",
                "appliance::tests::capture_child",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("TD_FORGE_CAPTURE_CHILD", "1");
            cmd
        };
        let schema = crate::repository::SCHEMA;
        assert!(schema.len() > 1 << 16);
        let sum: u64 = schema.iter().map(|&b| u64::from(b)).sum();
        let mut buf = [0; 16384];
        let out = capture(&mut child(), schema, &mut buf).unwrap();
        assert!(
            out.contains(&format!("read {} {sum}\n", schema.len())),
            "{out}"
        );
        // The child's failure is the probe's.
        assert!(capture(&mut child(), &[], &mut buf).is_err());
    }

    #[test]
    fn each_carried_schema_declares_its_version() {
        let own = crate::repository::SCHEMA;
        let packaged = crate::repository::schema_version().unwrap();
        assert_eq!(migration::EARLIER.len() as u64, packaged - 1);
        for version in 1..=packaged {
            let text = migration::schema(version, packaged, own).unwrap();
            let line = text.split(|&b| b == b'\n').next().unwrap();
            assert_eq!(line, format!("store forge version {version};").as_bytes());
        }
        assert_eq!(migration::schema(packaged, packaged, own), Some(own));
        for outside in [0, packaged + 1] {
            assert_eq!(migration::schema(outside, packaged, own), None);
        }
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
    fn operator_listings_reach_the_cli() {
        let ticket = "a".repeat(64);
        for request in ["ref-log", "triage c", &format!("review-audit {ticket}")] {
            assert_eq!(route("operator", request), Some(Route::Operator));
            let cli = forwarded(request).unwrap();
            let mut words = request.split(' ');
            let op = words.next().unwrap();
            let want: Vec<&str> = [op, REPO].into_iter().chain(words).collect();
            assert!(cli.get_args().eq(want), "{request}");
        }
    }

    // Every request OPERATOR.md shows over SSH, `ssh operator WORD` or
    // `ssh td-git@HOST WORD`, wrapped or not, is one the forced command
    // dispatches. OWN is exactly the documented requests the appliance
    // runs itself.
    #[test]
    fn every_documented_operator_request_dispatches() {
        const OWN: &[&str] = &[
            "host-key",
            "pair-review",
            "revoke-review",
            "register-passkey",
            "revoke-passkeys",
            "import",
            "https-status",
            "enable-https",
            "set-review-host",
            "publish-key",
            "resume-mirror",
            "add-mirror",
            "publish",
            "db-stats",
        ];
        let doc = include_str!("../OPERATOR.md");
        let words: Vec<&str> = doc
            .split_whitespace()
            .map(|w| w.trim_start_matches(['`', '(']))
            .collect();
        let mut seen = 0;
        let mut own = Vec::new();
        for w in words.windows(3) {
            let [ssh, to, request] = w else { continue };
            if *ssh != "ssh" || !matches!(*to, "operator" | "td-git@review.example.org") {
                continue;
            }
            let end = request
                .find(|c: char| !(c.is_ascii_lowercase() || c == '-'))
                .unwrap_or(request.len());
            let op = request.get(..end).unwrap();
            seen += 1;
            if OWN.contains(&op) {
                own.push(op);
            } else {
                assert!(
                    forwarded(op).is_some() || KEY_CHANGES.contains(&op),
                    "ssh {to} {op}"
                );
            }
        }
        assert!(seen > 40, "{seen}");
        own.sort_unstable();
        own.dedup();
        let mut want = OWN.to_vec();
        want.sort_unstable();
        assert_eq!(own, want);
    }

    #[test]
    fn an_unknown_operator_request_says_so() {
        for request in [
            "ref-logs",
            "",
            "host-key extra",
            "import extra",
            "publish-key",
            "publish-key bogus",
            "publish-key primary extra",
            "resume-mirror bogus token",
            "resume-mirror primary",
            "add-mirror bogus t r o",
            "publish primary t r",
        ] {
            let e = dispatch(request).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{request}");
            assert_eq!(e.to_string(), "unrecognized operator request", "{request}");
        }
    }

    #[test]
    fn only_the_operator_repacks_main() {
        assert_eq!(route("operator", "repack-main"), Some(Route::Operator));
        let cli = forwarded("repack-main").unwrap();
        assert!(cli.get_args().eq(["repack-main", REPO]));
        for role in ["agent alpha", "builder b1", "worker w1", "reader", "backup"] {
            assert_ne!(route(role, "repack-main"), Some(Route::Operator), "{role}");
        }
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
            "agent alpha",
            "builder b1",
            "worker w1",
            "reviewer critic",
            "reader",
            "backup",
            &retry,
        ] {
            assert_ne!(route(role, &request), Some(Route::Operator), "{role}");
            assert!(matches!(
                route(role, &request),
                None | Some(Route::Agent(..) | Route::Reviewer(..) | Route::Backup)
            ));
        }
        // A key of the role this one replaced opens nothing.
        assert_eq!(route("advisor critic", "brief"), None);
        assert_eq!(route("agent alpha", &request), Some(Route::Agent("alpha")));
        assert_eq!(route("builder b1", "ready"), Some(Route::Builder("b1")));
        assert_eq!(route("worker w1", "checks"), Some(Route::Worker("w1")));
        assert_eq!(route("operator extra", &request), None);
    }

    #[test]
    fn the_host_key_prints_canonically() {
        let key = "AAAAC3NzaC1lZDI1NTE5AAAAIAEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEB";
        let mut out = [0; 68];
        let text = format!("ssh-ed25519 {key} root@forge\n");
        assert_eq!(host_key_blob(&text, &mut out), Some(key));
        for bad in ["ssh-rsa AAAA\n", "ssh-ed25519 AAAA\n", ""] {
            assert_eq!(host_key_blob(bad, &mut [0; 68]), None, "{bad}");
        }
    }

    #[test]
    fn db_stats_reports_headroom_to_the_maximum() {
        // Space lines as td-db-server writes them, amid others.
        let stats = |size: u64, usable: u64, extra: &str| {
            format!(
                "version 8\ncommit_seq 9\nlog_used 4096\nlog_capacity 8388608\n\
                 size_bytes {size}\nsize_max_bytes 1073741824\nprefix_bytes 16793600\n\
                 used_bytes 40960\npending_bytes 0\nupload_bytes 0\nfree_bytes 1\n\
                 reserve_bytes 8192\nusable_bytes {usable}\nspace_refusals 2\n\
                 grow_state idle\ngrow_target_bytes 0\ngrow_filled_bytes 0\ngrows 3\n\
                 grow_failures 0\n{extra}connections forge 1\n"
            )
        };
        let read = |text: &str| {
            let mut out = Vec::new();
            let read = headroom(text, &mut out).map(|()| String::from_utf8(out.clone()).unwrap());
            // A refusal writes nothing.
            assert!(read.is_ok() || out.is_empty(), "{text}");
            read
        };
        let grid: u64 = 1073741824 - 16793600;
        let fresh = read(&stats(67108864, 1 << 20, "")).unwrap();
        let room = 1073741824 - 67108864 + (1 << 20);
        assert_eq!(
            fresh,
            format!(
                "size_bytes 67108864\nsize_max_bytes 1073741824\nprefix_bytes 16793600\n\
                 used_bytes 40960\npending_bytes 0\nreserve_bytes 8192\n\
                 usable_bytes 1048576\nspace_refusals 2\ngrow_state idle\n\
                 grow_target_bytes 0\ngrows 3\ngrow_failures 0\nlog_used 4096\n\
                 log_capacity 8388608\nheadroom_bytes {room}\nfull_percent {}\n",
                ((grid - room) * 100).div_ceil(grid)
            )
        );
        // At its maximum only the usable bytes are left, and a quarter
        // of the grid left reads 75% full.
        let at_max = read(&stats(1073741824, grid / 4, "")).unwrap();
        assert!(at_max.ends_with(&format!("headroom_bytes {}\nfull_percent 75\n", grid / 4)));
        assert!(read(&stats(1073741824, 0, ""))
            .unwrap()
            .ends_with("full_percent 100\n"));
        let base = stats(67108864, 0, "");
        for bad in [
            stats(1073741824, 0, "usable_bytes 1\n"),
            stats(2147483648, 0, ""),
            // More room than the grid holds.
            stats(67108864, 1 << 30, ""),
            base.replace("size_bytes 67108864\n", ""),
            base.replace("usable_bytes 0", "usable_bytes -1"),
            base.replace("used_bytes 40960", "used_bytes 4k"),
            base.replace("log_capacity 8388608", "log_capacity +8388608"),
            base.replace("grows 3", "grows "),
            base.replace("grow_state idle", "grow_state idle extra"),
        ] {
            assert!(read(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn operator_key_commands_replace_the_whole_file() {
        let cli = forwarded("list-keys").unwrap();
        assert!(cli.get_args().eq(["list-keys", REPO]));
        for op in ["add-key", "remove-key"] {
            assert!(KEY_CHANGES.contains(&op) && forwarded(op).is_none());
        }
        for gone in ["keys", "sync-keys", "host-key"] {
            assert!(!KEY_CHANGES.contains(&gone) && forwarded(gone).is_none());
        }
        let digest = "a".repeat(64);
        assert!(retry(&format!("retry laptop {digest} {digest} fail")).is_some());
        assert!(retry(&format!("retry laptop {digest} {digest} fail extra")).is_none());
        assert!(retry(&format!(
            "retry laptop {} {digest} fail",
            digest.to_uppercase()
        ))
        .is_none());
    }
}
