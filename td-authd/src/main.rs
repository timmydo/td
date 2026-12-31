#![deny(unsafe_code)]

// The admission record's bytes, one reviewed copy with td-boot's selector
// and its `admit` verb (td-install/ENCRYPTION.md, "Verified account
// handoff").
#[path = "../../td-boot/src/admission.rs"]
#[allow(dead_code, reason = "the record's writer is td-boot's")]
mod admission;
// td-alloc's fallible growth, mounted by path as direct-rustc consumers
// mount it (td-alloc/DESIGN.md).
#[path = "../../td-alloc/src/lib.rs"]
#[allow(dead_code, reason = "td-authd formats and copies through it")]
mod allocation;
#[path = "../../td-alloc-std/src/hash_map.rs"]
mod hash_map;
// Application declarations joined with the workload account ledger: a
// credential binds the ledger's uid.
#[path = "../../td-busd/src/app_policy.rs"]
#[allow(dead_code, reason = "td-authd resolves one application's account")]
mod app_policy;
mod application;
mod application_cache;
mod backoff;
mod channel;
#[allow(
    dead_code,
    reason = "immutable trusted-prompt contract; authority consumer follows"
)]
mod consent;
// The cutover record's bytes and the root-only publication firstboot's
// renders share: one reviewed copy (amendment 7).
#[path = "../../td-firstboot/src/cutover.rs"]
mod cutover;
mod deployment;
mod disk_install;
mod elevation;
// The application cache's status record and declarations, td-app's.
#[path = "../../engine/src/flathub_app.rs"]
#[allow(
    dead_code,
    reason = "td-app's and td-jail's halves of the cache contract"
)]
mod flathub_app;
mod grant_requests;
mod grant_views;
mod handoff;
// td-fs's lock guard, mounted by path as td-fs's direct-rustc consumers
// mount a single helper: grant views' locks unlock before they close.
#[allow(dead_code, reason = "td-authd hands no lock to a child")]
#[path = "../../td-fs/src/held_lock.rs"]
mod held_lock;
// Request 1a's kernel name and consent's hostname descriptions.
#[path = "../../td-firstboot/src/hostname.rs"]
mod hostname;
mod inspection;
#[allow(dead_code, reason = "shared codec; the service sends the other half")]
#[path = "../../td-install-consent/src/installation_consent.rs"]
mod installation_consent;
// Requests 37 and 38: names, one copy with td-term, which reads the file.
#[allow(dead_code)] // Root checks a listing; td-term writes one.
#[path = "../../td-term/src/entry_names.rs"]
mod entry_names;
mod launch;
// Request 36's grammar, one copy with td-mux, which gets the link.
#[path = "../../td-mux-core/src/link.rs"]
mod link;
mod login;
mod login_status;
// Request 19's tier marker and request 1d's selectors, one reviewed copy.
#[path = "../../td-secret/src/login_tier.rs"]
#[allow(
    dead_code,
    reason = "the retained-deployment reader serves td-secret's login worker"
)]
mod login_tier;
mod mount_sys;
mod notebook;
mod notebook_mail;
mod notebook_token;
#[path = "../../td-secret/src/notebook_wire.rs"]
#[allow(dead_code, reason = "shared notebook transport halves")]
mod notebook_wire;
mod portal_files;
mod primary_account;
mod process_signals;
mod proof;
mod revocation;
mod rollback;
// The saved hostname's bounded read and synced write, and the synced write
// the backoff file shares: td-firstboot's provisioning source.
#[allow(dead_code, reason = "sandbox clients also edit the layout")]
#[path = "../../engine/src/sandbox_layout.rs"]
mod sandbox_layout;
#[path = "../../td-firstboot/src/saved.rs"]
mod saved;
mod secret_intake;
#[allow(
    dead_code,
    reason = "shared public credential transport and client codec"
)]
mod secret_request;
#[allow(
    dead_code,
    reason = "shared public credential transport and client codec"
)]
mod secret_sys;
mod session;
mod set_hostname;
#[allow(dead_code, reason = "shared dependency-free SHA-256 implementation")]
#[path = "../../engine/src/sha256.rs"]
mod sha256;
mod software;
#[forbid(unsafe_code)]
#[path = "../../td-svc-model/src/stat_fields.rs"]
mod stat_fields;
mod stderr_tail;
mod storage;
mod suspend;
mod sys;
mod unlock;
#[path = "../../engine/src/workload_accounts.rs"]
#[allow(dead_code, reason = "the application policy reads the ledger")]
mod workload_accounts;
mod workspace;
// The grant table the views are published from and the manifest td-jail
// reads, one reviewed copy with td-firstboot's seed and td-jail's reader.
#[path = "../../engine/src/workload_grants.rs"]
#[allow(dead_code, reason = "firstboot seeds; td-jail reads manifests")]
mod workload_grants;
// The mountinfo derivation td-jail admits the published views by.
#[path = "../../engine/src/mount_identity.rs"]
#[allow(dead_code, reason = "td-jail derives more identities than views")]
mod mount_identity;

use std::io::Write;
use std::process::ExitCode;

const USAGE: &str = "usage: td-authd channel-check --peer-uid UID | \
    td-authd terminal-serve --primary --peer-uid UID | \
    td-authd terminal-serve --user USER --uid UID --peer-uid UID | \
    td-authd terminal-exec UID GENERATION HANDLE [PROGRAM [APP]] | td-authd prepare-portal-files | \
    td-authd release-portal-files | td-authd prepare-portal-handoff | \
    td-authd release-portal-handoff | td-authd release-grant-views | \
    td-authd application-start OWNER APP direct -- ARG... | \
     td-authd application-exec UID OWNER APP (direct|FIREFOX-PROBE) -- ARG... | \
     td-authd application-cache OWNER APP install|update|remove|delete-data|status | \
     td-authd runtime-cache RUNTIME install|update|remove|status | \
     td-authd workspace-serve | \
     td-authd workspace-exec UID LAUNCHER SPEC pty|pipes TERM -- PROGRAM [ARG...] | \
     td-authd workspace-empty UID | \
     td-authd request-update SOURCE DEPLOYMENT-ID | td-authd request-hostname NAME | \
     td-authd time ACTION VALUE | td-authd volume add|remove ... | td-authd disk-write ID";

fn run(arguments: &[String]) -> Result<(), String> {
    let admission = allocation::Alloc::UNLIMITED;
    if let [verb, words @ ..] = arguments {
        if verb == "volume" {
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            let change = consent::volume_setting::Change::parse(&words)?;
            return set_hostname::request(&format!("volume {}", change.encode()));
        }
    }
    if let [verb, action, value] = arguments {
        if verb == "time" {
            let change = consent::time_setting::Change::parse(action, value)?;
            return set_hostname::request(&format!("time {}", change.encode()?));
        }
    }
    if arguments == ["suspend-system"] {
        return suspend::run();
    }
    if let [verb, name] = arguments {
        if verb == "request-hostname" {
            return set_hostname::request(name);
        }
        if verb == "disk-write" {
            let mut request = [0; 64];
            return set_hostname::request(
                allocation::format_into(
                    &mut request,
                    format_args!("{}{name}", consent::volume_setting::WRITE),
                )
                .map_err(|_| USAGE)?,
            );
        }
    }
    if let [verb, source, deployment] = arguments {
        if verb == "request-update" {
            return deployment::request(source, deployment);
        }
    }
    if arguments == ["prepare-portal-files"] {
        return portal_files::prepare();
    }
    if arguments == ["release-portal-files"] {
        return portal_files::release();
    }
    if arguments == ["prepare-portal-handoff"] {
        return portal_files::prepare_handoff(&admission);
    }
    if arguments == ["release-portal-handoff"] {
        return portal_files::release_handoff();
    }
    if arguments == ["portal-file-namespace"] {
        return portal_files::namespace_helper();
    }
    if arguments == ["release-grant-views"] {
        return grant_views::release_all();
    }
    if arguments == ["server-setup"] {
        return disk_install::server_console();
    }
    if arguments == ["workspace-serve"] {
        return workspace::serve();
    }
    if let Some((verb, rest)) = arguments.split_first() {
        if verb == "application-start" {
            return application::start(&admission, rest);
        }
        if verb == "application-exec" {
            return application::exec(&admission, rest);
        }
        if verb == "workspace-exec" {
            return workspace::exec(rest);
        }
        if verb == "workspace-empty" {
            return workspace::empty(rest);
        }
        if verb == "application-cache" || verb == "runtime-cache" {
            let output = if verb == "application-cache" {
                application_cache::run(&admission, rest)?
            } else {
                application_cache::run_runtime(&admission, rest)?
            };
            let mut stdout = std::io::stdout().lock();
            return stdout
                .write_all(&output)
                .and_then(|()| stdout.flush())
                .map_err(|e| format!("write {verb} answer: {e}"));
        }
        if verb == "notebook-ui" {
            return launch::notebook_ui(rest);
        }
        if verb == "terminal-exec" {
            return launch::terminal_exec(rest);
        }
        if verb == "terminal-serve" {
            let config = launch::Config::parse(rest)?;
            launch::require_launch_startup()?;
            let channel =
                channel::Channel::from_stdin(config.peer_uid()).map_err(|e| e.to_string())?;
            return launch::serve(channel, config);
        }
    }
    let [verb, option, value] = arguments else {
        return Err(USAGE.into());
    };
    if verb != "channel-check" || option != "--peer-uid" {
        return Err(USAGE.into());
    }
    let uid = value.parse::<u32>().map_err(|_| "invalid peer uid")?;
    if matches!(uid, 65534 | u32::MAX) || uid.to_string() != *value {
        return Err("invalid peer uid".into());
    }
    // Authenticate before any future worker, subprocess, or fd delegation.
    let mut channel = channel::Channel::from_stdin(uid).map_err(|e| e.to_string())?;
    channel.send(b"channel-check").map_err(|e| e.to_string())?;
    if channel.receive().map_err(|e| e.to_string())? != b"channel-check" {
        return Err("authority channel check payload mismatch".into());
    }
    writeln!(
        std::io::stdout().lock(),
        "TD-AUTH-CHANNEL: peer pinned; no operations enabled"
    )
    .map_err(|e| e.to_string())?;
    // Each ping must arrive within five seconds. Peer loss fails the pair;
    // the stdout marker, not a successful exit, proves this diagnostic.
    loop {
        if channel.receive().map_err(|e| e.to_string())? != b"ping" {
            return Err("channel check accepts only ping".into());
        }
        channel.send(b"pong").map_err(|e| e.to_string())?;
    }
}

fn entry() -> Result<(), String> {
    let arguments = std::env::args_os()
        .skip(1)
        .map(|s| s.into_string().map_err(|_| "invalid argument encoding"))
        .collect::<Result<Vec<_>, _>>()?;
    run(&arguments)
}

/// A diagnostic formatted into fallibly grown storage, empty on refusal.
pub(crate) fn message_in(
    admission: &dyn allocation::Reservations,
    args: std::fmt::Arguments<'_>,
) -> String {
    allocation::format_in(admission, args).unwrap_or_default()
}

/// A td-alloc refusal as td-authd's error: the empty message.
pub(crate) fn refused(_: allocation::Error) -> String {
    String::new()
}

fn main() -> ExitCode {
    match entry() {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            let _ = writeln!(std::io::stderr().lock(), "td-authd: {why}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[path = "../tests/confinement.rs"]
mod confinement;

#[cfg(test)]
#[path = "../../td-fs/src/temp_dir.rs"]
mod test_temp;
