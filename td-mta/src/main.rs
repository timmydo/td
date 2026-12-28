//! The mail server: its services, its operator's commands, and the copy of an account.
#![deny(unsafe_code)]
use std::{
    ffi::OsStr,
    io::{self, Write},
    process::ExitCode,
};
use td_mta::ports;
mod appliance;
mod operator;
mod serve;
mod signal_sys;

const HELP: &str = "\
Usage: td-mta --version | --help
       td-mta serve receive|web|relay|upkeep|acme [--run DIR] [--mail FILE]
           [--resolvers FILE] [--scratch DIR] [--time FILE]
       td-mta operator COMMAND [ARGUMENT ...]
       td-mta migration export --archive PATH --max-bytes N --session HTTPS_URL
           --account SOURCE_ID --username USER --password-file PATH [--ca-file PATH]
       td-mta migration verify --archive PATH --max-bytes N
       td-mta migration compare --archive PATH --against-archive PATH --max-bytes N
       td-mta migration inventory --archive PATH --max-bytes N --session HTTPS_URL
           --account SOURCE_ID --username USER --password-file PATH [--ca-file PATH]

Serve runs one service of the mail server on td-db; SERVER.md describes them.
Receive, web and acme take their listener on standard input. Web needs a scratch directory of its own.
SIGTERM and SIGINT end a service in order.
Operator runs one command of the person who operates the server; without a known one it lists them.
Migration copies an account of another JMAP server into a private directory, and checks such a copy.
";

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
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "td-mta: {error}");
            ExitCode::FAILURE
        }
    }
}
