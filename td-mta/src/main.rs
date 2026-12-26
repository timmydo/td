//! The mail server: its services, and the commands of the one it replaces.
#![deny(unsafe_code)]
use std::{
    ffi::OsStr,
    io::{self, Write},
    process::ExitCode,
};
use td_mta::ports;
mod appliance;
mod operator;
mod postgres;
mod serve;
mod signal_sys;

const HELP: &str = "Usage: td-mta --version | --help\n       td-mta serve receive|web|relay|upkeep|acme [--run DIR] [--mail FILE]\n           [--resolvers FILE] [--scratch DIR]\n       td-mta operator COMMAND [ARGUMENT ...]\n       td-mta postgres probe --connection-file PATH --profile NAME\n       td-mta postgres capacity-inspect --connection-file PATH --epoch HEX\n       td-mta postgres runtime-check --connection-file PATH\n       td-mta postgres service-profile-check --connection-file PATH\n       td-mta postgres service-material-bind --connection-file PATH --epoch HEX\n       td-mta postgres blob-scrub --connection-file PATH --epoch HEX --state-dir PATH [--limit N]\n       td-mta postgres blob-scrub-status --epoch HEX --state-dir PATH\n       td-mta postgres blob-scrub-page --connection-file PATH --epoch HEX [--limit N] [--after ACCOUNT:BLOB --through ACCOUNT:BLOB]\n       td-mta postgres maintenance-inspect --connection-file PATH --epoch HEX\n       td-mta postgres maintenance-enter --connection-file PATH --epoch HEX --instances-and-smtp-fenced\n       td-mta postgres recovery-release --connection-file PATH --epoch OLD_HEX --new-epoch FRESH_HEX --max-rows N --instances-and-smtp-fenced --configuration-reviewed\n       td-mta migration export --archive PATH --max-bytes N --session HTTPS_URL --account SOURCE_ID --username USER --password-file PATH [--ca-file PATH]\n       td-mta migration verify --archive PATH --max-bytes N\n       td-mta migration compare --archive PATH --against-archive PATH --max-bytes N\n       td-mta migration inventory --archive PATH --max-bytes N --session HTTPS_URL --account SOURCE_ID --username USER --password-file PATH [--ca-file PATH]\n       td-mta migration import --archive PATH --max-bytes N --connection-file PATH --epoch HEX --account ID [--only-unmapped]\n       td-mta migration plan --archive PATH --max-bytes N --connection-file PATH --epoch HEX --account ID [--mailboxes]\n       td-mta migration apply --archive PATH --max-bytes N --connection-file PATH --epoch HEX --account ID --plan-file PATH\n       td-mta migration deletion-plan|deletion-apply --archive PATH --previous-archive PATH --max-bytes N --connection-file PATH --epoch HEX --account TARGET_ID --session HTTPS_URL --username USER --password-file PATH [--ca-file PATH] [--plan-file PATH] [--mailboxes]\n       td-mta postgres schema-init --connection-file PATH\n       td-mta postgres schema-plan --connection-file PATH\n       td-mta postgres schema-inspect --connection-file PATH\n       td-mta postgres schema-upgrade --connection-file PATH [--timeout-seconds N]\n       td-mta postgres account-list --connection-file PATH [--epoch HEX]\n       td-mta postgres account-create --connection-file PATH --address EMAIL [--name NAME] [--username USER] --operation-file PATH\n       td-mta postgres account-update --connection-file PATH --account ID [--name NAME] [--username USER] [--outbound-profile NAME] --operation-file PATH\n       td-mta postgres (account-alias-add | account-alias-remove) --connection-file PATH --account ID --address EMAIL --operation-file PATH\n       td-mta postgres (account-apply | account-operation-inspect) --connection-file PATH --operation-file PATH\n       td-mta postgres account-identity-add --connection-file PATH --account ID --address EMAIL [--name NAME] --operation-file PATH\n       td-mta postgres account-identity-update --connection-file PATH --account ID --identity ID [--address EMAIL] [--name NAME] --operation-file PATH\n       td-mta postgres account-identity-remove --connection-file PATH --account ID --identity ID --operation-file PATH\n       td-mta postgres account-init --connection-file PATH --epoch HEX --account ID\n       td-mta postgres account-inspect --connection-file PATH --epoch HEX --account ID\n       td-mta postgres metadata-audit --connection-file PATH --epoch HEX --account ID --max-rows N --max-parent-reads N [--timeout-seconds N]\n       td-mta postgres blob-audit --connection-file PATH --epoch HEX --account ID --blob ID\n       td-mta postgres account-audit --connection-file PATH --epoch HEX --account ID --max-rows N --max-parent-reads N --max-blobs N --max-bytes N [--timeout-seconds N]\n       td-mta postgres logs --connection-file PATH --epoch HEX [--limit N] [--before ID]\n       td-mta postgres usage-inspect --connection-file PATH --epoch HEX --account ID\n       td-mta postgres device-list --connection-file PATH --epoch HEX --account ID\n       td-mta postgres device-create --connection-file PATH --epoch HEX --account ID --label LABEL\n       td-mta postgres device-revoke --connection-file PATH --epoch HEX --account ID --device ID\n       td-mta postgres config-selection-prepare --connection-file PATH --epoch HEX --version HEX --generation N\n       td-mta postgres (config-select | config-selection-inspect) --connection-file PATH --request HEX\n       td-mta postgres config-version\n       td-mta postgres config-import --connection-file PATH --epoch HEX --version HEX\n           --shared-file PATH --instance NAME ROLES PATH [--instance NAME ROLES PATH ...]\n       td-mta postgres config-snapshot --connection-file PATH --epoch HEX\n       td-mta postgres config-converge --connection-file PATH --epoch HEX (--version HEX | --plan-only) < POLICY\n       td-mta postgres config-check --connection-file PATH --epoch HEX --version HEX\n       td-mta postgres material-version\n       td-mta postgres (material-import | material-check) --connection-file PATH\n           --input-file PATH --kind KIND --epoch HEX --version HEX\n\nServe runs one service of the mail server on td-db; SERVER.md describes them.\nReceive, web and acme take their listener on standard input. Web needs a scratch directory of its own.\nSIGTERM and SIGINT end a service in order.\nOperator runs one command of the person who operates the server; without a known one it lists them.\nThe postgres commands belong to the server that this release replaces.\nDevice administration uses the postgres device commands.\nPhysical backup and recovery use PostgreSQL tooling; no local store exists.\nPostgres probe checks socket admission, SCRAM and primary durability settings.\nIt does not check a schema/profile, write mail, or start service.\nIts connection file needs a private parent; see POSTGRES.md.\nPostgres runtime-check verifies a dedicated non-owner login and its data privileges.\nIt does not grant privileges or activate a profile.\nPostgres maintenance-enter requires external instance and SMTP fencing.\nIt only enters maintenance. recovery-release requires restored devices revoked, quarantines pending delivery and changes epoch.\nRetain both epochs after uncertainty; reimport configuration and create fresh credentials before service.\nRetain the supplied epoch to resolve uncertain entry with maintenance-inspect.\nPostgres schema-init requires an owner login and creates a fresh preparation schema.\nPostgres schema-inspect checks that ledger; schema-upgrade applies known migrations.\nThese commands never enable mail serving.\nPostgres metadata-audit checks canonical rows and references with explicit scan bounds.\nIt excludes body digests, counters, mailbox-role uniqueness and restore approval.\nPostgres blob-audit verifies one historical body and reports metadata without downloading it.\nIt does not check counters or references, repair bytes, or approve recovery.\nPostgres account-audit checks canonical metadata, unique mailbox roles, counters and all body digests.\nAll four scan bounds are required; audits default to ten seconds, with --timeout-seconds 1..3600.\nIts historical report does not certify full semantic integrity or restore safety.\nPostgres usage-inspect compares historical usage counters without repair.\nIt does not certify body contents, full semantic integrity or restore safety.\nPostgres device-list reads historical public registry metadata for one account.\nIt never prints passwords, salts or verifiers and grants no serving authority.\nPostgres device-create prints its password only after confirmed creation.\nLost or uncertain creation output requires inspection and revocation before replacement.\nPostgres device-revoke disables the named preparation credential; its record retires 30 days later.\nAfter an indeterminate result, inspect that device; never assume revocation succeeded.\nSelection prepare emits a public request to retain before publication.\nSelect and inspect consume that exact request; uncertainty never permits replacement.\nSelection receipts are historical and do not activate service.\nConfig import validates every profile and stores one immutable source version.\nROLES is a comma-separated selection of receive,jmap,relay.\nConfig check reloads that version and revalidates current materials; neither activates it.\nRetain the config version ID after uncertainty; never substitute a new ID.\nConfig converge rewrites the selected sources to this release's defaults plus the policy on stdin,\nvalidates them and publishes the retained version when they differ; it never selects it.\nMaterial import/check uses protected files and retained epoch/version IDs.\nIt stores or compares raw bytes; it does not validate or activate a profile.\nAn indeterminate schema operation must settle and be inspected before retry.\nNo repair command is available.\n";

struct Failure {
    stage: &'static str,
    code: &'static str,
}

impl Failure {
    fn exit_code(&self) -> ExitCode {
        if self.stage == "arguments" {
            ExitCode::from(2)
        } else {
            ExitCode::FAILURE
        }
    }
}

fn adapter(stage: &'static str, error: ports::Error) -> Failure {
    let code = match error {
        ports::Error::Capacity => "capacity",
        ports::Error::Quota => "quota",
        ports::Error::Busy => "busy",
        ports::Error::Deadline => "deadline",
        ports::Error::NotFound => "not-found",
        ports::Error::Forbidden => "forbidden",
        ports::Error::Invalid => "invalid",
        ports::Error::Corrupt => "corrupt",
        ports::Error::Conflict => "conflict",
        ports::Error::HistoryLost => "history-lost",
        ports::Error::WriterStopped => "writer-stopped",
        ports::Error::Schema => "schema-changed",
        ports::Error::Entropy => "entropy",
        ports::Error::Crypto => "crypto",
        ports::Error::Tls => "tls",
        ports::Error::Dns => "dns",
        ports::Error::Io { .. } => "io",
    };
    Failure { stage, code }
}

fn failure(stage: &'static str, code: &'static str) -> Failure {
    Failure { stage, code }
}
fn json_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            c if c.is_control() => output.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => output.push(c),
        }
    }
    output
}

fn configuration_failure(output: &mut impl Write, command: &str, error: Failure) -> io::Result<()> {
    writeln!(output, "{{\"schema\":1,\"command\":\"{command}\",\"status\":\"error\",\"stage\":\"{}\",\"error\":\"{}\"}}", error.stage, error.code)
}

fn run() -> io::Result<ExitCode> {
    let mut args = std::env::args_os();
    let _ = args.next();
    let first = args.next();
    if first.as_deref() == Some(OsStr::new("--internal-resolve")) {
        if args.next().is_some() {
            return Ok(ExitCode::from(2));
        }
        td_mta::resolver::run_helper_and_exit();
    }
    if first.as_deref() == Some(OsStr::new("migration")) {
        return td_mta::migration::command(args);
    }
    if first.as_deref() == Some(OsStr::new("postgres")) {
        return postgres::run(args);
    }
    if first.as_deref() == Some(OsStr::new("-c")) {
        return appliance::session(args);
    }
    if first.as_deref() == Some(OsStr::new("appliance")) {
        return appliance::unit(args);
    }
    if first.as_deref() == Some(OsStr::new("operator")) {
        return match operator::arguments(args) {
            Some(options) => operator::run(&options),
            None => Ok(ExitCode::from(2)),
        };
    }
    if first.as_deref() == Some(OsStr::new("serve")) {
        let result = serve::arguments(args)
            .ok_or_else(|| failure("arguments", "invalid-arguments"))
            .and_then(serve::run);
        return match result {
            Ok(()) => Ok(ExitCode::SUCCESS),
            Err(error) => {
                let code = error.exit_code();
                configuration_failure(&mut io::stdout().lock(), "serve", error)?;
                Ok(code)
            }
        };
    }
    let extra = args.next().is_some();
    if !extra && first.as_deref() == Some(OsStr::new("--version")) {
        writeln!(io::stdout().lock(), "td-mta {}", env!("CARGO_PKG_VERSION"))?;
        return Ok(ExitCode::SUCCESS);
    }
    if !extra && first.as_deref() == Some(OsStr::new("--help")) {
        io::stdout().lock().write_all(HELP.as_bytes())?;
        return Ok(ExitCode::SUCCESS);
    }
    io::stderr().lock().write_all(HELP.as_bytes())?;
    Ok(ExitCode::from(2))
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(_) => ExitCode::FAILURE,
    }
}
