use crate::profile::{Profile, Result};
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use td_json::arena::{self, ParseLimits, Token, Value};

mod admin;
mod agent;
mod backup;
// The session bus client, codec and portal request td-open makes, for the
// sign-in handoff to the desktop's browser (signin/desktop.rs). Their
// tests, compiled here too, keep their own unwrap and panic style.
#[path = "../../td-busd/src/bus_client.rs"]
#[cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]
mod bus_client;
mod context;
#[path = "../../engine/src/crc32.rs"]
#[allow(dead_code, reason = "gzip and GPT use CRC32 but not Adler32")]
mod crc32;
mod enroll;
mod google;
mod image;
#[path = "../../td-busd/src/message.rs"]
#[cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]
#[allow(
    dead_code,
    reason = "the shared broker codec is broader than one client"
)]
mod message;
mod monitor;
#[path = "../../td-busd/src/name.rs"]
#[cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]
#[allow(
    dead_code,
    reason = "the shared broker codec is broader than one client"
)]
mod name;
#[path = "../../td-busd/src/portal_open.rs"]
#[cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]
#[allow(dead_code, reason = "td-infra opens links, not files")]
mod portal_open;
mod preflight;
mod profile;
mod providers;
mod signin;
#[path = "../../td-busd/src/wire.rs"]
#[cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]
#[allow(
    dead_code,
    reason = "the shared broker codec is broader than one client"
)]
mod wire;

const USAGE: &str =
    "td-infra context create NAME PROFILE | context list | context show [NAME] | context use NAME
td-infra context attach-dns NAME cloudflare ZONE_ID | context set-review NAME HOST
td-infra context set-image NAME IMAGE
td-infra --context NAME agent [--allow-provision ABS_ARCHIVE GENERATION]
td-infra --context NAME operator-session ABS_DESKTOP_CLIENT_JSON [--bootstrap USER_EMAIL]
td-infra --context NAME operator-status | operator-logout
td-infra --context NAME inventory forge ABS_DESKTOP_CLIENT_JSON|--session
td-infra --context NAME apply forge teardown ABS_DESKTOP_CLIENT_JSON|--session INVENTORY_SHA256
td-infra exchange PROFILE inventory | teardown INVENTORY_SHA256
td-infra --context NAME plan bootstrap USER_EMAIL
td-infra --context NAME apply bootstrap ABS_DESKTOP_CLIENT_JSON|--session USER_EMAIL
td-infra exchange PROFILE bootstrap USER_EMAIL
td-infra --context NAME login ABS_DESKTOP_CLIENT_JSON | logout
td-infra [--context NAME] plan forge | status forge | preflight forge [dns]
td-infra [--context NAME] verify-upload forge ARCHIVE | schedule-status forge
td-infra [--context NAME] apply forge [ACTION]
    ACTION: upload ARCHIVE | publish IP | snapshot TAG | recover TAG | schedule
            recover-daily NAME SNAPSHOT_ID DISK_ID POLICY_ID
Production changes require --context NAME. Apply without ACTION provisions the machine.
A command given ABS_DESKTOP_CLIENT_JSON signs in to Google, and a mail server's login and
apply bootstrap to Microsoft. Put --browser desktop|print
right after --context NAME to choose where the page opens: desktop hands it to Firefox
through the td desktop portal and never prints the URL; print shows it here. Without
the option: desktop when this user's td session bus is here, else print at a terminal,
else refused.
td-infra plan PROFILE
td-infra [--context NAME] plan forge budget ASSUMPTIONS.json
td-infra plan PROFILE budget ASSUMPTIONS.json
td-infra preflight PROFILE ENROLLMENT_DIR LOGIN.pub ADMIN.pub [RAW]
td-infra package PROFILE RAW ARCHIVE.tar.gz
td-infra exchange PROFILE preflight [dns]
td-infra exchange PROFILE recover-daily NAME SNAPSHOT_ID DISK_ID POLICY_ID
td-infra exchange PROFILE schedule|schedule-status
td-infra exchange PROFILE status|provision|publish IP|snapshot TAG|recover TAG
td-infra certificates PROFILE --apply ABS_TD_NET DAYS
td-infra monitor [--apply] OPERATOR_ALIAS OBSERVER_ALIAS MIN_FREE_MIB MIN_ONLINE_SLOTS
td-infra [--context NAME] enroll forge [--apply] SANDBOX AGENT OPERATOR_ALIAS|--pin FILE
td-infra rehearse-vm ABSOLUTE_TD_CHECKOUT
Mail server on Azure (td-infra/MAIL.md):
td-infra [--context NAME] plan mail [budget ASSUMPTIONS.json] | --context NAME plan bootstrap OBJECT_ID
td-infra plan MAIL_PROFILE [budget ASSUMPTIONS.json]
td-infra --context NAME apply bootstrap OBJECT_ID | login | logout
td-infra [--context NAME] status mail [records DOMAIN]
td-infra --context NAME apply mail [upload ABS_IMAGE.vhd | replace MACHINE_ID]
Plan and exchange use JSON lines locally. Use a registered context for cloud access.
Admin, monitor and enroll use SSH with --apply. Enroll gives the td-sandbox SANDBOX its
own key and td-forge alias and delegates the key to agent AGENT through OPERATOR_ALIAS.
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
    match args {
        ["help"] | ["--help"] | [] => writeln!(out, "{USAGE}\n{}\n{}", admin::USAGE, backup::USAGE)
            .map_err(|_| "output failed"),
        ["backup", words @ ..] => backup::run(words, out),
        ["admin", words @ ..] => admin::run(words, out).map_err(|e| match e.kind() {
            io::ErrorKind::InvalidInput => "invalid admin request, see --help",
            _ => "admin result unknown, check status before retry",
        }),
        ["monitor", words @ ..] => monitor::run(words, out),
        ["rehearse-vm", root] => rehearse(Path::new(root), out),
        ["context" | "--context", ..] | [_, "forge" | "mail", ..] => context::run(args, out),
        [op @ ("plan" | "exchange" | "package" | "certificates" | "preflight"), file, rest @ ..] => {
            context::offline(file, op, rest, out)
        }
        _ => Err("invalid command, see --help"),
    }
}

fn operation(p: &Profile<'_>, op: &str, rest: &[&str], out: &mut impl Write) -> Result<()> {
    match (op, rest) {
        ("preflight", [dir, login, admin, raw @ ..]) if raw.len() <= 1 => {
            preflight::run(p, dir, login, admin, raw.first().copied(), out)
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
        _ => providers::gcp::run(p, op, rest, out),
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let mut words = [const { None }; 13];
    for word in &mut words {
        *word = args.next();
    }
    let mut argv = [""; 13];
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
