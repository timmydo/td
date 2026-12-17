use crate::profile::provider::{Storage, PROVISION, PUBLISH};
use crate::profile::{Profile, Result};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use td_json::arena::{self, ParseLimits, Token, Value};

mod admin;
mod backup;
mod cloud;
#[path = "../../engine/src/crc32.rs"]
#[allow(dead_code, reason = "gzip and GPT use CRC32 but not Adler32")]
mod crc32;
mod exchange;
mod image;
mod monitor;
mod preflight;
mod profile;

const USAGE: &str = "td-infra plan PROFILE
td-infra preflight PROFILE ENROLLMENT_DIR LOGIN.pub ADMIN.pub [RAW]
td-infra package PROFILE RAW ARCHIVE.tar.gz
td-infra exchange PROFILE preflight [dns]
td-infra exchange PROFILE recover-daily NAME SNAPSHOT_ID DISK_ID POLICY_ID
td-infra exchange PROFILE schedule DAYS|schedule-status DAYS
td-infra exchange PROFILE status|provision|publish IP|snapshot TAG|recover TAG
td-infra cloud PROFILE --apply ABS_TD_NET ABS_GCP_TOKEN ACTION
    ACTION: preflight [ABS_CF_TOKEN]
            status | upload ARCHIVE | verify-upload ARCHIVE
            provision | publish IP ABS_CF_TOKEN
            recover-daily NAME SNAPSHOT_ID DISK_ID POLICY_ID
            snapshot TAG | recover TAG | schedule DAYS | schedule-status DAYS
td-infra certificates PROFILE --apply ABS_TD_NET DAYS
td-infra monitor [--apply] OPERATOR_ALIAS OBSERVER_ALIAS MIN_FREE_MIB MIN_ONLINE_SLOTS
td-infra rehearse-vm ABSOLUTE_TD_CHECKOUT
Plan and exchange use JSON lines locally. Cloud and certificates use TLS with --apply via
td-net. Admin and monitor use SSH with --apply.
See td-infra/DESIGN.md for the transport and readiness contract.";

fn parse<'a>(bytes: &'a mut [u8], tokens: &'a mut [Token]) -> Result<Value<'a>> {
    let limits = ParseLimits {
        max_depth: 32,
        max_tokens: tokens.len(),
        max_bytes: bytes.len(),
    };
    arena::parse(bytes, tokens, limits)
        .map(|doc| doc.root())
        .map_err(|_| "invalid or oversized JSON")
}

fn plan(p: &Profile<'_>, out: &mut impl Write) -> Result<()> {
    let mut buf = Storage::EMPTY;
    let mut url = [0; 512];
    let upload = cloud::upload_url(p, &mut url)?;
    let (bucket, image) = (p.bucket(), p.image());
    writeln!(out,r#"{{"type":"plan","version":1,"machine":"{}","requires":"gs://{bucket}/{image}.tar.gz","upload":"{upload}"}}"#,p.name()).map_err(|_|"output failed")?;
    for (phase, steps) in [("provision", PROVISION), ("publish", PUBLISH)] {
        for step in steps {
            let r = step.resource(p, None, &mut buf)?;
            writeln!(out,r#"{{"type":"resource","phase":"{phase}","kind":"{}","read":"{}","create":"{}","body":{}}}"#,r.kind,r.read,r.create,r.body).map_err(|_|"output failed")?;
        }
    }
    Ok(())
}

fn rehearse(root: &Path, out: &mut impl Write) -> Result<()> {
    if !root.is_absolute() {
        return Err("expected absolute path to trusted td checkout");
    }
    let path = |buf, rel| {
        td_alloc::format_into(buf, format_args!("{}/{rel}", root.display()))
            .map_err(|_| "checkout path too long")
    };
    let mut builder = [0; 4096];
    let mut runner = [0; 4096];
    let mut vmm = [0; 4096];
    let result = Command::new(path(&mut builder, "target/release/td-builder")?)
        .args([
            "build-with-budget",
            path(&mut runner, "target/release/td-recipe-eval")?,
            "native-boot-forge",
            path(&mut vmm, "td-vmm/target/release/td-vmm")?,
        ])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(io::stderr()))
        .status()
        .map_err(|_| "cannot launch trusted td-builder")?;
    if !result.success() {
        return Err("disposable VM check failed");
    }
    writeln!(
        out,
        r#"{{"type":"verified","fixture":"native-boot-forge"}}"#
    )
    .map_err(|_| "output failed")
}

fn run(args: &[&str], out: &mut impl Write) -> Result<()> {
    let (op, file, rest) = match args {
        ["help"] | ["--help"] | [] => {
            return writeln!(out, "{USAGE}\n{}\n{}", admin::USAGE, backup::USAGE)
                .map_err(|_| "output failed")
        }
        ["backup", words @ ..] => return backup::run(words, out),
        ["admin", words @ ..] => {
            return admin::run(words, out).map_err(|e| match e.kind() {
                io::ErrorKind::InvalidInput => "invalid admin request, see --help",
                _ => "admin result unknown, check status before retry",
            })
        }
        ["monitor", words @ ..] => return monitor::run(words, out),
        ["rehearse-vm", root] => return rehearse(Path::new(root), out),
        [op @ ("plan" | "exchange" | "package" | "cloud" | "certificates" | "preflight"), file, rest @ ..] => {
            (*op, *file, rest)
        }
        _ => return Err("invalid command, see --help"),
    };
    let mut raw = [0; 4097];
    let mut tokens = [Token::EMPTY; 64];
    let (mut reader, meta) = td_fs::open_real_file(Path::new(file), "profile")
        .map_err(|_| "cannot open regular profile file")?;
    let len = usize::try_from(meta.len()).map_err(|_| "invalid profile length")?;
    if len > 4096 {
        return Err("profile exceeds 4096 bytes");
    }
    let bytes = raw.get_mut(..len).ok_or("profile length")?;
    reader
        .read_exact(bytes)
        .map_err(|_| "cannot read profile")?;
    if reader.read(&mut [0]).ok() != Some(0) {
        return Err("profile changed while reading");
    }
    let p = Profile::parse(parse(bytes, &mut tokens)?)?;
    match (op, rest) {
        ("plan", []) => plan(&p, out),
        ("preflight", [dir, login, admin, raw @ ..]) if raw.len() <= 1 => {
            preflight::run(&p, dir, login, admin, raw.first().copied(), out)
        }
        ("package", [raw, dest]) => {
            let path = Path::new(dest);
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|s| s.strip_suffix(".tar.gz"))
                != Some(p.image())
            {
                return Err("archive name must be IMAGE.tar.gz from profile");
            }
            image::package(Path::new(raw), path, p.disk_gib()).map_err(|e| match e.kind() {
                io::ErrorKind::AlreadyExists => "archive already exists",
                io::ErrorKind::WouldBlock => "image busy",
                io::ErrorKind::InvalidInput => "invalid input or incorrect raw disk size",
                _ => "packaging failed, check destination before retry",
            })?;
            writeln!(
                out,
                r#"{{"type":"packaged","archive":"{}.tar.gz","disk_gib":{}}}"#,
                p.image(),
                p.disk_gib()
            )
            .map_err(|_| "output failed")
        }
        ("certificates", ["--apply", net, days]) => cloud::certificates(&p, net, days, out),
        ("cloud", _) => cloud::run(&p, rest, out),
        ("exchange", _) => exchange::run(&p, rest, io::stdin().lock(), out, None),
        _ => Err("invalid arguments, see --help"),
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let mut words = [const { None }; 10];
    for word in &mut words {
        *word = args.next();
    }
    let mut argv = [""; 10];
    let mut len = 0;
    for (dst, word) in argv.iter_mut().zip(words.iter().flatten()) {
        let Some(value) = word.to_str() else {
            eprintln!("expected UTF-8 arguments");
            return ExitCode::FAILURE;
        };
        *dst = value;
        len += 1;
    }
    let mut out = io::stdout().lock();
    let result = if args.next().is_some() {
        Err("too many arguments")
    } else {
        argv.get(..len)
            .ok_or("invalid arguments")
            .and_then(|a| run(a, &mut out))
    };
    match result.and_then(|()| out.flush().map_err(|_| "output failed")) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("td-infra: {error}");
            ExitCode::FAILURE
        }
    }
}
