//! Named development sandboxes, each run by root's workspace launch intake
//! as a ledger account of its own (td-sandbox/DESIGN.md). td-sandbox keeps
//! the human's record of each and relays its terminal; root keeps its
//! account, grants and network, and confinement belongs to the jail root
//! starts.
#![forbid(unsafe_code)]
pub mod client;
#[allow(
    dead_code,
    reason = "the runtime declarations td-app and the jail share"
)]
#[path = "../../engine/src/flathub_app.rs"]
mod flathub_app;
mod import;
mod intake;
mod relay;
mod sessions;
use td_alloc as allocation;
#[path = "../../engine/src/sandbox_layout.rs"]
mod sandbox_layout;
mod state;
mod wire;
#[path = "../../engine/src/workspace_intake.rs"]
mod workspace_intake;
// The workload account ledger's name grammar, which a sandbox's name
// meets, its intake socket and its account homes.
#[allow(dead_code, reason = "the ledger's root half is td-authd's")]
#[path = "../../engine/src/workload_accounts.rs"]
mod workload_accounts;

use intake::Intake;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

const HELP: &str = "td-sandbox COMMAND\n\
  Each sandbox runs as an account of its own (tdwUID), through root's\n\
  workspace intake; it sees only the directories of your home you share.\n\
  init-default                import older sandboxes once; seed default with\n\
                              writable ~/sandbox\n\
  create NAME                 create a sandbox with a fresh home (network off);\n\
                              refused over a sandbox root holds with files\n\
                              or grants, which adopt or delete settle\n\
  adopt NAME                  record a sandbox root holds that has no record\n\
  list                        list sandboxes with their accounts and networks\n\
  runtimes                    list supported runtimes to install in td-software\n\
  inspect NAME                show account, home, network, runtime and grants\n\
  share NAME PATH --read|--write [--at DEST]\n\
                              mount in the sandbox home, or at absolute DEST\n\
  unshare NAME PATH\n\
  home NAME PATH|private      place the private home at your home path or its account path\n\
  network NAME off|host\n\
  device NAME kvm on|off      allow KVM in new sessions\n\
  runtime NAME RUNTIME|native-glibc|native\n\
                              bind a declared Flathub runtime at /usr, or\n\
                              td's glibc at /lib and /lib64 for programs\n\
                              built for another glibc system\n\
  shell NAME                  start an interactive shell\n\
  run NAME -- COMMAND [ARG...] run a command in the sandbox\n\
  sessions NAME               list active CLI session IDs\n\
  stop NAME [ID]              stop one session (ID required when several run)\n\
  delete NAME                 delete an inactive sandbox, its grants and\n\
                              its home's contents; its account is kept\n\
  Sandboxes run on td. Grant changes and launches use root's workspace intake.\n";

/// How long `init-default` waits for root's intake at boot.
const BOOT_PATIENCE: Duration = Duration::from_secs(10);

fn error(message: impl ToString) -> io::Error {
    io::Error::other(message.to_string())
}

/// A refused allocation (td-alloc/DESIGN.md): `OutOfMemory`, an error that
/// allocates nothing.
pub(crate) fn refused<E>(_: E) -> io::Error {
    io::ErrorKind::OutOfMemory.into()
}

/// An error saying what `args` formats, or, its text refused, the
/// refusal.
fn failure_with(admission: &impl td_alloc::Reservations, args: fmt::Arguments<'_>) -> io::Error {
    td_alloc::format_in(admission, args).map_or_else(refused, io::Error::other)
}

fn failure_in(
    admission: &impl td_alloc::Reservations,
    kind: io::ErrorKind,
    args: fmt::Arguments<'_>,
) -> io::Error {
    match td_alloc::format_in(admission, args) {
        Ok(message) => io::Error::new(kind, message),
        Err(_) => kind.into(),
    }
}
fn word(arg: Option<OsString>) -> io::Result<String> {
    arg.and_then(|v| v.into_string().ok())
        .ok_or_else(|| error(HELP))
}
fn end(args: &mut impl Iterator<Item = OsString>) -> io::Result<()> {
    match args.next() {
        Some(_) => Err(error(HELP)),
        None => Ok(()),
    }
}

/// `$HOME` as given, and canonical: grants are relative to the latter.
fn homes() -> io::Result<(PathBuf, PathBuf)> {
    let home = PathBuf::from(std::env::var_os("HOME").ok_or_else(|| error("HOME is unset"))?);
    let canonical = fs::canonicalize(&home)?;
    Ok((home, canonical))
}

/// A directory to share, as a grant row holds it: relative to the
/// canonical home, below it.
fn grant_path(
    admission: &impl td_alloc::Reservations,
    home: &Path,
    path: &Path,
) -> io::Result<String> {
    let path = fs::canonicalize(path)?;
    match intake::relative(home, &path) {
        Some(relative) => td_alloc::string_in(admission, relative).map_err(refused),
        None => Err(failure_with(
            admission,
            format_args!(
                "{} is not below your home {}: only a directory below it can be shared",
                path.display(),
                home.display()
            ),
        )),
    }
}

/// A share to remove, which may be gone: its canonical path when it is
/// there, else the path as given, below either form of the home; or the
/// row's own home-relative form as `inspect` shows it, after `~/`.
fn unshare_path(
    admission: &impl td_alloc::Reservations,
    home: &Path,
    given_home: &Path,
    path: &Path,
) -> io::Result<String> {
    if let Some(row) = path.to_str().and_then(|p| p.strip_prefix("~/")) {
        return td_alloc::string_in(admission, row).map_err(refused);
    }
    let resolved = fs::canonicalize(path).ok();
    match intake::relative(home, resolved.as_deref().unwrap_or(path))
        .or_else(|| intake::relative(given_home, path))
    {
        Some(relative) => td_alloc::string_in(admission, relative).map_err(refused),
        None => Err(failure_with(
            admission,
            format_args!("{} is not below your home", path.display()),
        )),
    }
}

/// What root answered a creation: the account, or that a sandbox of the
/// name already holds files or grant rows, which root never
/// creates over.
enum Created {
    New(u32),
    Exists,
}

fn ask_create(
    admission: &impl td_alloc::Reservations,
    name: &str,
    intake: &impl Intake,
    reply: &mut Vec<u8>,
) -> io::Result<Created> {
    match intake::query_name(admission, intake, "create", name, reply)? {
        intake::Answer::Refused(reason) if reason == intake::EXISTS => Ok(Created::Exists),
        answer => intake::accepted(admission, answer)
            .and_then(|rest| intake::created(rest).map(Created::New)),
    }
}

/// Root's refusals by their words, told as what the human can do.
fn explain_in(admission: &impl td_alloc::Reservations, name: &str, e: io::Error) -> io::Error {
    // The intake's two refusal words fit in eight bytes.
    let mut word = [0; 8];
    let mut sink = io::Cursor::new(word.as_mut_slice());
    if write!(sink, "{e}").is_err() {
        return e;
    }
    let len = sink.position() as usize;
    let message = match word.get(..len).and_then(|b| std::str::from_utf8(b).ok()) {
        Some(intake::EXISTS) => td_alloc::format_in(
            admission,
            format_args!(
                "root already holds a sandbox named {name}, with files or grants: \
             `td-sandbox adopt {name}` records it here, `td-sandbox delete {name}` discards it"
            ),
        ),
        Some(intake::DELETED) => td_alloc::format_in(
            admission,
            format_args!(
                "sandbox {name} was deleted: `td-sandbox create {name}` makes it again. Should \
             root refuse that as existing, a grant was made while it was being deleted, and \
             `td-sandbox delete {name}` clears it, and its record here"
            ),
        ),
        _ => return e,
    };
    message.map_or_else(|_| e, io::Error::other)
}

/// Creates `name` through root, its record first, which holds the name
/// while root works and is removed again when root refuses. A sandbox
/// root already holds is never created over: the human adopts or deletes
/// it.
fn create(
    admission: &impl td_alloc::Reservations,
    profiles: &Path,
    name: &str,
    intake: &impl Intake,
) -> io::Result<(state::Profile, u32)> {
    state::name(name)?;
    let mut reply = Vec::new();
    crate::workspace_intake::reserve_reply(admission, &mut reply)?;
    let profile = state::Profile::create(admission, profiles, name, None, None)?;
    match ask_create(admission, name, intake, &mut reply) {
        Ok(Created::New(uid)) => Ok((profile, uid)),
        Ok(Created::Exists) => {
            profile.remove()?;
            Err(explain_in(
                admission,
                name,
                io::Error::other(intake::EXISTS),
            ))
        }
        Err(e) => {
            profile.remove()?;
            Err(e)
        }
    }
}

/// Records the sandbox `name` that root holds with files or grants and
/// that has no record here: one whose record was lost or never written.
fn adopt(
    admission: &impl td_alloc::Reservations,
    profiles: &Path,
    name: &str,
    intake: &impl Intake,
) -> io::Result<u32> {
    state::name(name)?;
    let mut reply = Vec::new();
    let status = intake::status(intake::accepted(
        admission,
        intake::query_name(admission, intake, "status", name, &mut reply)?,
    )?)?;
    match status {
        intake::Status::Held(uid) => {
            drop(state::Profile::create(
                admission, profiles, name, None, None,
            )?);
            Ok(uid)
        }
        intake::Status::Free(_) => Err(failure_in(
            admission,
            io::ErrorKind::Other,
            format_args!(
                "sandbox {name} holds no file and no grant, so there is nothing to adopt: \
             `td-sandbox create {name}` makes it"
            ),
        )),
        intake::Status::Absent => Err(failure_in(
            admission,
            io::ErrorKind::Other,
            format_args!("root holds no sandbox named {name}"),
        )),
    }
}

/// Imports the old profiles once, then seeds `default` unless a readable
/// record of it exists: an unreadable one is removed and made again. A
/// new default is granted a private `~/sandbox` writable, its record
/// written last, so a run cut short is completed by the next; one root
/// already holds is adopted as it is, its grants its own.
fn init_default(
    admission: &impl td_alloc::Reservations,
    home: &Path,
    intake: &impl Intake,
) -> io::Result<()> {
    let canonical = fs::canonicalize(home)?;
    let base = state::base(admission, home)?;
    import::once(admission, &base, &canonical, intake)?;
    let profiles = state::profiles(admission, &base)?;
    match state::Profile::load(admission, &profiles, "default", None) {
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::OutOfMemory => return Err(e),
        Err(_) => {}
    }
    if let Some(broken) = state::removal(admission, &profiles, "default")? {
        broken.remove()?;
    }
    let shared = state::child_path(admission, home, "sandbox")?;
    let canonical_shared = state::child_path(admission, &canonical, "sandbox")?;
    let grant = intake::grant(admission, "default", true, "sandbox")?;
    let mut reply = Vec::new();
    workspace_intake::reserve_reply(admission, &mut reply)?;
    td_fs::private_dir(&shared)?;
    if fs::canonicalize(&shared)? != canonical_shared {
        return Err(failure_in(
            admission,
            io::ErrorKind::Other,
            format_args!(
                "{} must be a private directory of your home, not reached through a link",
                shared.display()
            ),
        ));
    }
    if let Created::New(_) = ask_create(admission, "default", intake, &mut reply)? {
        intake::accepted(admission, intake.ask_into(admission, &grant, &mut reply)?)?;
    }
    drop(state::Profile::create(
        admission, &profiles, "default", None, None,
    )?);
    Ok(())
}

fn list(
    admission: &impl td_alloc::Reservations,
    profiles: &Path,
    root: &intake::Root<'_>,
    output: &mut impl Write,
) -> io::Result<()> {
    let mut reply = Vec::new();
    for name in state::list(admission, profiles)? {
        match intake::query_grants(admission, root, &name, &mut reply) {
            Ok(rows) => writeln!(
                output,
                "{name}\t{}{}\tnetwork {}",
                workload_accounts::WORKLOAD_ACCOUNT_PREFIX,
                rows.uid,
                if rows.host { "host" } else { "off" }
            )?,
            Err(e) if e.kind() == io::ErrorKind::OutOfMemory => return Err(e),
            Err(e) => writeln!(output, "{name}\t-\t{e}")?,
        }
    }
    Ok(())
}

fn network_text(host: bool) -> &'static str {
    if host {
        "host (includes localhost and LAN)"
    } else {
        "off"
    }
}

fn account_home(admission: &impl td_alloc::Reservations, uid: u32) -> io::Result<PathBuf> {
    workload_accounts::Kind::Sandbox
        .format_home(uid, |args| td_alloc::format_in(admission, args))
        .map(PathBuf::from)
        .map_err(refused)
}

fn validate_mounts(
    admission: &impl td_alloc::Reservations,
    added: Option<&str>,
    layout: &sandbox_layout::Layout,
    grants: &intake::GrantRows<'_>,
    human: &Path,
    personal: bool,
) -> io::Result<()> {
    let private;
    let home = if personal {
        human
    } else {
        private = account_home(admission, grants.uid)?;
        &private
    };
    let mut targets = Vec::new();
    for path in grants
        .iter()
        .map(|(p, _)| p)
        .filter(|p| Some(*p) != added)
        .chain(added)
    {
        let (target, original) = layout.targets_in(admission, path, home, human)?;
        for mount in std::iter::once(target).chain(original) {
            if targets
                .iter()
                .any(|prior: &PathBuf| sandbox_layout::overlaps(prior, &mount))
            {
                return Err(failure_with(
                    admission,
                    format_args!(
                        "sandbox mount destination {} overlaps another mount",
                        mount.display()
                    ),
                ));
            }
            td_alloc::push_in(admission, &mut targets, mount).map_err(refused)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum GrantEdit<'a> {
    Share {
        write: bool,
        target: Option<&'a str>,
    },
    Unshare,
}

fn change_grant(
    admission: &impl td_alloc::Reservations,
    root: &intake::Root<'_>,
    profile: &state::Profile,
    name: &str,
    human: &Path,
    source: &str,
    edit: GrantEdit<'_>,
) -> io::Result<()> {
    profile
        .change_mount(
            admission,
            source,
            |layout, retry| {
                let mut reply = Vec::new();
                let request = match edit {
                    GrantEdit::Share { write, target } => {
                        let current = intake::query_grants(admission, root, name, &mut reply)?;
                        layout.retain(|src| {
                            src != source && current.iter().any(|(path, _)| path == src)
                        });
                        if let Some(target) = target {
                            layout.add_in(admission, source, target)?;
                        }
                        validate_mounts(
                            admission,
                            Some(source),
                            layout,
                            &current,
                            human,
                            profile.personal_home_path,
                        )?;
                        intake::grant(admission, name, write, source)?
                    }
                    GrantEdit::Unshare => {
                        layout.retain(|src| src != source);
                        if retry
                            && !intake::query_grants(admission, root, name, &mut reply)?
                                .iter()
                                .any(|(path, _)| path == source)
                        {
                            return Ok(None);
                        }
                        intake::revoke(admission, name, source)?
                    }
                };
                crate::workspace_intake::reserve_reply(admission, &mut reply)?;
                Ok(Some((request, reply)))
            },
            |prepared| {
                if let Some((request, mut reply)) = prepared {
                    let answer = intake::accepted(
                        admission,
                        root.ask_into(admission, &request, &mut reply)?,
                    )?;
                    if matches!(edit, GrantEdit::Unshare) && answer != "revoked\n" {
                        return Err(io::Error::other("unexpected revoke reply"));
                    }
                }
                Ok(())
            },
        )
        .map_err(|e| explain_in(admission, name, e))
}

fn inspect(
    admission: &impl td_alloc::Reservations,
    profile: &state::Profile,
    layout: &sandbox_layout::Layout,
    grants: &intake::GrantRows<'_>,
    human: &Path,
    output: &mut impl Write,
) -> io::Result<()> {
    let kvm = profile.kvm(admission)?;
    writeln!(
        output,
        "Account: {}{}",
        workload_accounts::WORKLOAD_ACCOUNT_PREFIX,
        grants.uid
    )?;
    if profile.personal_home_path {
        writeln!(output, "Home: {}", human.display())?;
    } else {
        workload_accounts::Kind::Sandbox
            .format_home(grants.uid, |home| writeln!(output, "Home: {home}"))?;
    }
    writeln!(output, "Network: {}", network_text(grants.host))?;
    writeln!(
        output,
        "Runtime: {}",
        profile.runtime.as_deref().unwrap_or("native")
    )?;
    for (path, write) in grants.iter() {
        let access = if write { "Write" } else { "Read" };
        if let Some(target) = layout.get(path) {
            let prefix = if target.starts_with('/') { "" } else { "~/" };
            writeln!(output, "{access}: ~/{path} -> {prefix}{target}")?;
        } else {
            writeln!(output, "{access}: ~/{path}")?;
        }
    }
    if kvm {
        writeln!(output, "KVM: on")?;
    }
    if let Some(old) = &profile.old_home {
        writeln!(
            output,
            "Old home: {} (from before sandbox accounts; left as it was)",
            old.display()
        )?;
    }
    Ok(())
}

/// Each CLI launch holds its own stop marker and intake connection.
fn session(
    admission: td_alloc::Budget,
    profile: &state::Profile,
    name: &str,
    line: String,
    terminal: bool,
    shell: bool,
) -> io::Result<u8> {
    let session = sessions::Session::register(profile)?;
    let (guard, layout) = profile.layout(&admission)?;
    let banner = if shell {
        // The terminal relay disables output newline translation.
        let eol = if io::stderr().is_terminal() {
            "\r\n"
        } else {
            "\n"
        };
        Some(
            td_alloc::format_in(
                &admission,
                format_args!("Sandbox {name}, session {:016x}{eol}", session.id),
            )
            .map_err(refused)?,
        )
    } else {
        None
    };
    let channel = intake::Root::new()
        .launch(
            &admission,
            &intake::launch_request(&admission, line, &layout, profile.kvm(&admission)?)?,
        )
        .map_err(|e| {
            let e = explain_in(&admission, name, e);
            td_alloc::format_in(&admission, format_args!("sandbox {name}: {e}"))
                .map_or_else(|_| e, io::Error::other)
        })?;
    relay::outside(
        admission,
        channel,
        io::stdin(),
        &session.marker,
        terminal,
        banner,
        guard,
    )
}

fn set_network(
    admission: &impl td_alloc::Reservations,
    profiles: &Path,
    name: &str,
    host: bool,
    root: &impl Intake,
    reply: &mut Vec<u8>,
) -> io::Result<()> {
    state::Profile::load(admission, profiles, name, None)?;
    let request = intake::network(admission, name, host)?;
    let answer = root.ask_into(admission, &request, reply)?;
    match intake::accepted(admission, answer).map_err(|e| explain_in(admission, name, e))? {
        "changed\n" | "unchanged\n" => Ok(()),
        _ => Err(io::Error::other("unexpected network reply")),
    }
}

fn delete(
    admission: &impl td_alloc::Reservations,
    profiles: &Path,
    name: &str,
    root: &impl Intake,
    reply: &mut Vec<u8>,
) -> io::Result<()> {
    // Root can hold an account even when its local record is absent or broken.
    state::name(name)?;
    workspace_intake::reserve_reply(admission, reply)?;
    let record = state::removal(admission, profiles, name)?;
    let answer = intake::query_name(admission, root, "delete", name, reply)?;
    if !intake::accepted(admission, answer)?.is_empty() {
        return Err(io::Error::other("unexpected delete reply"));
    }
    if let Some(record) = record {
        record.remove()?;
    }
    Ok(())
}

fn set_runtime(
    admission: &impl td_alloc::Reservations,
    profiles: &Path,
    name: &str,
    choice: String,
) -> io::Result<()> {
    let mut profile = state::Profile::load(admission, profiles, name, Some(state::Access::Change))?;
    profile.runtime = if choice == "native" {
        None
    } else {
        state::runtime(admission, &choice)?;
        Some(choice)
    };
    profile.save(admission)
}

/// The compiled choices, not a claim that their payloads are installed.
fn runtime_catalog(output: &mut impl Write) -> io::Result<()> {
    writeln!(output, "NAME\tSOURCE\nnative\ttd (no download)")?;
    writeln!(
        output,
        "{}\ttd, with td's glibc at /lib and /lib64 (no download)",
        flathub_app::NATIVE_GLIBC
    )?;
    for runtime in flathub_app::FLATHUB_RUNTIMES {
        writeln!(output, "{}\t{}", runtime.name, runtime.exact_ref)?;
    }
    writeln!(
        output,
        "Install Flathub runtimes in td-software before using them (td only)."
    )
}

fn launcher_ids(
    admission: &impl td_alloc::Reservations,
    home: &Path,
    ledger: impl FnOnce() -> Result<workload_accounts::Ledger, String>,
    out: &mut impl Write,
) -> io::Result<()> {
    state::text(home)?;
    let profiles = state::child_path(admission, home, ".local/share/td-sandbox/.profiles")?;
    let base = profiles.parent().ok_or(io::ErrorKind::InvalidInput)?;
    for directory in [base, profiles.as_path()] {
        match td_fs::check_private_dir(directory) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        }
    }
    let ledger = ledger().map_err(io::Error::other)?;
    let mut offsets = [0u8; 2 * state::MAX_PROFILES];
    let mut rows = io::Cursor::new(offsets.as_mut_slice());
    for entry in state::list(admission, &profiles)? {
        let Some((name, uid)) = ledger.lookup_name(workload_accounts::Kind::Sandbox, entry) else {
            continue;
        };
        match state::Profile::load(admission, &profiles, name, None) {
            Ok(_) => {
                let offset = u16::try_from(uid - workload_accounts::WORKLOAD_UIDS.start())
                    .map_err(io::Error::other)?;
                rows.write_all(&offset.to_be_bytes())?;
            }
            Err(e) if e.kind() == io::ErrorKind::OutOfMemory => return Err(e),
            Err(_) => {}
        }
    }
    let len = rows.position() as usize;
    out.write_all(offsets.get(..len).ok_or(io::ErrorKind::InvalidData)?)?;
    out.flush()
}

fn run() -> io::Result<u8> {
    let mut args = std::env::args_os().skip(1).peekable();
    if args.peek().is_some_and(|v| v == "--inside") {
        args.next();
        return relay::inside(td_alloc::Alloc::UNLIMITED, args.collect());
    }
    let command = word(args.next())?;
    if matches!(command.as_str(), "help" | "--help" | "-h") {
        print!("{HELP}");
        return Ok(0);
    }
    if command == "runtimes" {
        end(&mut args)?;
        runtime_catalog(&mut io::stdout().lock())?;
        return Ok(0);
    }
    let admission = td_alloc::Alloc::UNLIMITED;
    let (home, canonical) = homes()?;
    let root = intake::Root::new();
    if command == "init-default" {
        end(&mut args)?;
        let patient = intake::Root {
            patience: BOOT_PATIENCE,
            ..intake::Root::new()
        };
        init_default(&admission, &home, &patient)?;
        return Ok(0);
    }
    if command == "launcher-ids" {
        end(&mut args)?;
        launcher_ids(
            &admission,
            &canonical,
            workload_accounts::load,
            &mut io::stdout().lock(),
        )?;
        return Ok(0);
    }
    let base = state::base(&admission, &home)?;
    let profiles = state::profiles(&admission, &base)?;
    if command == "list" {
        end(&mut args)?;
        list(&admission, &profiles, &root, &mut io::stdout().lock())?;
        return Ok(0);
    }
    let name = word(args.next())?;
    state::name(&name)?;
    let mut reply = Vec::new();
    match command.as_str() {
        "sessions" => {
            end(&mut args)?;
            let profile =
                state::Profile::load(&admission, &profiles, &name, Some(state::Access::Session))?;
            let ids = profile.sessions()?.active(&admission)?;
            let mut out = io::stdout().lock();
            for id in ids {
                writeln!(out, "{id:016x}")?;
            }
        }
        "stop" => {
            let id = args.next().map(|value| word(Some(value))).transpose()?;
            end(&mut args)?;
            let profile =
                state::Profile::load(&admission, &profiles, &name, Some(state::Access::Session))?;
            profile.sessions()?.stop(&admission, &name, id.as_deref())?;
        }
        "create" => {
            end(&mut args)?;
            let (_, uid) = create(&admission, &profiles, &name, &root)?;
            println!(
                "Created {name} as {}{uid}; network off",
                workload_accounts::WORKLOAD_ACCOUNT_PREFIX
            );
        }
        "adopt" => {
            end(&mut args)?;
            let uid = adopt(&admission, &profiles, &name, &root)?;
            println!(
                "Adopted {name} as {}{uid}",
                workload_accounts::WORKLOAD_ACCOUNT_PREFIX
            );
        }
        "inspect" => {
            end(&mut args)?;
            let profile = state::Profile::load(&admission, &profiles, &name, None)?;
            let (_guard, layout) = profile.layout(&admission)?;
            let grants = intake::query_grants(&admission, &root, &name, &mut reply)?;
            inspect(
                &admission,
                &profile,
                &layout,
                &grants,
                &canonical,
                &mut io::stdout().lock(),
            )?;
        }
        "network" => {
            let host = match word(args.next())?.as_str() {
                "host" => true,
                "off" => false,
                _ => return Err(error(HELP)),
            };
            end(&mut args)?;
            set_network(&admission, &profiles, &name, host, &root, &mut reply)?;
        }
        "device" => {
            if word(args.next())? != "kvm" {
                return Err(error(HELP));
            }
            let enabled = match word(args.next())?.as_str() {
                "on" => true,
                "off" => false,
                _ => return Err(error(HELP)),
            };
            end(&mut args)?;
            let profile =
                state::Profile::load(&admission, &profiles, &name, Some(state::Access::Session))?;
            profile.set_kvm(&admission, enabled)?;
        }
        "home" => {
            let choice = word(args.next())?;
            end(&mut args)?;
            let personal = match choice.as_str() {
                "private" => false,
                path if Path::new(path) == canonical || Path::new(path) == home => true,
                _ => {
                    return Err(failure_with(
                        &admission,
                        format_args!("choose {} or private", canonical.display()),
                    ))
                }
            };
            let mut profile =
                state::Profile::load(&admission, &profiles, &name, Some(state::Access::Change))?;
            let (_lock, layout) = profile.layout(&admission)?;
            if layout.mounts().next().is_some() {
                validate_mounts(
                    &admission,
                    None,
                    &layout,
                    &intake::query_grants(&admission, &root, &name, &mut reply)?,
                    &canonical,
                    personal,
                )?;
            }
            profile.personal_home_path = personal;
            profile.save(&admission)?;
        }
        "runtime" => {
            let choice = word(args.next())?;
            end(&mut args)?;
            set_runtime(&admission, &profiles, &name, choice)?;
        }
        "share" => {
            let path = PathBuf::from(args.next().ok_or_else(|| error(HELP))?);
            let write = match word(args.next())?.as_str() {
                "--read" => false,
                "--write" => true,
                _ => return Err(error(HELP)),
            };
            let target = match args.next() {
                None => None,
                Some(flag) if flag == "--at" => Some(word(args.next())?),
                _ => return Err(error(HELP)),
            };
            end(&mut args)?;
            let profile =
                state::Profile::load(&admission, &profiles, &name, Some(state::Access::Session))?;
            let relative = grant_path(&admission, &canonical, &path)?;
            let target = target
                .as_deref()
                .map(sandbox_layout::destination)
                .transpose()?;
            change_grant(
                &admission,
                &root,
                &profile,
                &name,
                &canonical,
                &relative,
                GrantEdit::Share { write, target },
            )?;
        }
        "unshare" => {
            let path = PathBuf::from(args.next().ok_or_else(|| error(HELP))?);
            end(&mut args)?;
            let profile =
                state::Profile::load(&admission, &profiles, &name, Some(state::Access::Session))?;
            let relative = unshare_path(&admission, &canonical, &home, &path)?;
            change_grant(
                &admission,
                &root,
                &profile,
                &name,
                &canonical,
                &relative,
                GrantEdit::Unshare,
            )?;
        }
        "delete" => {
            end(&mut args)?;
            delete(&admission, &profiles, &name, &root, &mut reply)?;
        }
        "shell" | "run" => {
            let admission = td_alloc::Budget::with_reservation_limit(usize::MAX, usize::MAX)
                .map_err(refused)?;
            let terminal = relay::is_terminal();
            let profile =
                state::Profile::load(&admission, &profiles, &name, Some(state::Access::Session))?;
            let runtime = profile.runtime.as_deref();
            let term = if terminal {
                std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".into())
            } else {
                "dumb".into()
            };
            let line = if command == "shell" {
                if args.next().is_some() || !terminal {
                    return Err(error(
                        "shell requires an interactive terminal; use run for pipes",
                    ));
                }
                intake::start(
                    &admission,
                    &name,
                    runtime,
                    &term,
                    profile.personal_home_path,
                )?
            } else {
                if args.next().as_deref() != Some(std::ffi::OsStr::new("--")) {
                    return Err(error(HELP));
                }
                let mut argv = Vec::new();
                td_alloc::reserve_vec_exact(&admission, &mut argv, args.len()).map_err(refused)?;
                for argument in args {
                    let word = argument
                        .into_string()
                        .map_err(|_| error("a command's arguments must be UTF-8"))?;
                    td_alloc::push_in(&admission, &mut argv, word).map_err(refused)?;
                }
                if argv.is_empty() {
                    return Err(error(HELP));
                }
                intake::run(
                    &admission,
                    &name,
                    runtime,
                    terminal,
                    &term,
                    &argv,
                    profile.personal_home_path,
                )?
            };
            return session(
                admission,
                &profile,
                &name,
                line,
                terminal,
                command == "shell",
            );
        }
        _ => return Err(error(HELP)),
    }
    Ok(0)
}

pub fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            let _ = writeln!(io::stderr(), "td-sandbox: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
    use super::*;

    #[test]
    fn classifying_a_launch_error_spends_no_attempt_on_an_unknown_word() {
        let one = td_alloc::Alloc::new(1);
        let error = explain_in(&one, "tools", io::Error::from_raw_os_error(13));
        assert_eq!(error.raw_os_error(), Some(13));
        assert!(td_alloc::string_in(&one, "context").is_ok());
        let zero = td_alloc::Alloc::new(0);
        let deleted = explain_in(&zero, "tools", io::Error::other(intake::DELETED));
        assert_eq!(deleted.to_string(), intake::DELETED);
    }
    use std::cell::RefCell;

    #[test]
    fn changed_home_and_absolute_mounts_must_leave_separate_destinations() -> io::Result<()> {
        let human = Path::new("/var/home/alice");
        let grants = intake::grant_rows("98304 off 2\nrw\tsrc/td\nro\tbooks\n")?;
        let mut layout = sandbox_layout::Layout::default();
        layout.add_in(&UNLIMITED, "books", "/var/home/alice")?;
        let admission = td_alloc::Alloc::UNLIMITED;
        td_alloc::with_reservation_limit(0, || {
            let conflict = |personal| {
                validate_mounts(&admission, None, &layout, &grants, human, personal)
                    .err()
                    .map(|e| e.to_string())
            };
            assert_eq!(
                conflict(true).as_deref(),
                Some("a share cannot cover the private home")
            );
            assert_eq!(
                conflict(false).as_deref(),
                Some("sandbox mount destination /var/home/alice overlaps another mount")
            );
        });
        assert!(sandbox_layout::destination("/oldroot/nested").is_err());
        assert!(sandbox_layout::destination(&"a".repeat(256)).is_err());
        assert!(sandbox_layout::destination("~/~/double").is_err());
        assert!(sandbox_layout::destination("/root-write-probe").is_err());
        Ok(())
    }

    #[test]
    fn mount_preparation_refuses_before_the_marker_or_writer() -> io::Result<()> {
        let dir = td_fs::TempDir::new("sandbox-mount-admission")?;
        let profiles = state::profiles(&UNLIMITED, &dir)?;
        let profile = state::Profile::create(&UNLIMITED, &profiles, "dev", None, None)?;
        let mounts = profiles.join("dev/mounts");
        let marker = profiles.join("dev/mounts.pending");
        fs::write(&mounts, b"books\tshelf\n")?;
        let rows = intake::grant_rows("98304 off 3\nro\tbooks\nrw\tsrc/td\nro\tphotos\n")?;
        let human = Path::new("/var/home/alice");
        let mut calls = 0;
        for attempts in 0..128 {
            let admission = td_alloc::Alloc::new(attempts);
            let result = td_alloc::with_reservation_limit(0, || {
                profile.change_mount(
                    &admission,
                    "src/td",
                    |layout, retry| {
                        layout.add_in(&admission, "src/td", "/work")?;
                        validate_mounts(&admission, Some("src/td"), layout, &rows, human, false)?;
                        Ok(retry)
                    },
                    |retry| {
                        calls += 1;
                        assert!(!retry);
                        assert_eq!(fs::read(&marker)?, b"src/td");
                        Ok(())
                    },
                )
            });
            match result {
                Err(e) => {
                    assert_eq!(e.kind(), io::ErrorKind::OutOfMemory);
                    assert_eq!(calls, 0);
                    assert!(!marker.try_exists()?);
                    assert_eq!(fs::read(&mounts)?, b"books\tshelf\n");
                }
                Ok(()) => {
                    assert_eq!(calls, 1);
                    assert_eq!(fs::read(&marker)?, b"");
                    assert_eq!(fs::read(&mounts)?, b"books\tshelf\nsrc/td\t/work\n");
                    return Ok(());
                }
            }
        }
        Err(io::Error::other("mount edit never completed"))
    }

    // Wake a test server's accept on early return or assertion unwind.
    struct Wake<'a>(&'a Path);
    impl Drop for Wake<'_> {
        fn drop(&mut self) {
            drop(std::os::unix::net::UnixStream::connect(self.0));
        }
    }

    #[test]
    fn network_and_delete_complete_with_borrowed_acknowledgements() -> io::Result<()> {
        use std::io::BufRead;
        use std::os::unix::net::UnixListener;

        let dir = td_fs::TempDir::new("sandbox-mutation-replies")?;
        let profiles = state::profiles(&UNLIMITED, &dir)?;
        drop(state::Profile::create(
            &UNLIMITED,
            &profiles,
            "dev",
            Some("native-glibc".into()),
            None,
        )?);
        let record = profiles.join("dev/record");
        let socket = dir.join("root");
        let listener = UnixListener::bind(&socket)?;
        let root = intake::Root {
            socket: &socket,
            patience: Duration::ZERO,
        };
        std::thread::scope(|scope| {
            let server = scope.spawn(|| -> io::Result<()> {
                for (request, reply) in [
                    ("network dev host\n", "ok changed\n"),
                    ("network dev off\n", "ok unchanged\n"),
                    ("network dev off\n", "refused deleted\n"),
                    ("network dev off\n", "ok revoked\n"),
                    ("delete dev\n", "refused busy\n"),
                    ("delete dev\n", "ok changed\n"),
                    ("delete dev\n", "ok\n"),
                    ("delete dev\n", "ok\n"),
                ] {
                    let (mut stream, _) = listener.accept()?;
                    let mut line = String::new();
                    io::BufReader::new(&stream).read_line(&mut line)?;
                    assert_eq!(line, request);
                    if request == "delete dev\n" && record.exists() {
                        assert_eq!(
                            state::removal(&UNLIMITED, &profiles, "dev")
                                .err()
                                .map(|e| e.kind()),
                            Some(io::ErrorKind::WouldBlock)
                        );
                    }
                    stream.write_all(reply.as_bytes())?;
                }
                Ok(())
            });
            let _wake = Wake(&socket);
            let sweep = |action: &dyn Fn(&td_alloc::Alloc) -> io::Result<()>| {
                for attempts in 0..64 {
                    match td_alloc::with_reservation_limit(0, || {
                        action(&td_alloc::Alloc::new(attempts))
                    }) {
                        Err(e) if e.kind() == io::ErrorKind::OutOfMemory => {
                            assert!(record.exists())
                        }
                        result => return result,
                    }
                }
                Err(io::Error::other("mutation never admitted"))
            };
            sweep(&|policy| set_network(policy, &profiles, "dev", true, &root, &mut Vec::new()))?;
            td_alloc::with_reservation_limit(0, || -> io::Result<()> {
                let network =
                    || set_network(&UNLIMITED, &profiles, "dev", false, &root, &mut Vec::new());
                network()?;
                assert!(network()
                    .err()
                    .is_some_and(|e| e.to_string().contains("sandbox dev was deleted")));
                assert!(network().is_err());
                fs::write(&record, b"broken\n")?;
                for _ in 0..2 {
                    assert!(delete(&UNLIMITED, &profiles, "dev", &root, &mut Vec::new()).is_err());
                    assert_eq!(fs::read(&record)?, b"broken\n");
                }
                sweep(&|policy| delete(policy, &profiles, "dev", &root, &mut Vec::new()))?;
                assert!(!profiles.join("dev").exists());
                delete(&UNLIMITED, &profiles, "dev", &root, &mut Vec::new())
            })?;
            server
                .join()
                .map_err(|_| io::Error::other("mutation server panicked"))?
        })
    }

    #[test]
    fn grant_writer_uses_prepared_storage_and_recovers_uncertain_revokes() -> io::Result<()> {
        use std::io::BufRead;
        use std::os::unix::net::UnixListener;

        let home = td_fs::TempDir::new("sandbox-grant-writer")?;
        let profiles = state::profiles(&UNLIMITED, &home)?;
        let profile = state::Profile::create(&UNLIMITED, &profiles, "dev", None, None)?;
        let mounts = profiles.join("dev/mounts");
        let marker = profiles.join("dev/mounts.pending");
        let socket = home.join("intake");
        let listener = UnixListener::bind(&socket)?;
        let root = intake::Root {
            socket: &socket,
            patience: Duration::ZERO,
        };
        let share = GrantEdit::Share {
            write: true,
            target: Some("/work"),
        };
        let run = |admission: &td_alloc::Alloc, edit| {
            td_alloc::with_reservation_limit(0, || {
                change_grant(admission, &root, &profile, "dev", &home, "code", edit)
            })
        };

        std::thread::scope(|scope| -> io::Result<()> {
            let marker_path = &marker;
            let server = scope.spawn(move || -> io::Result<(usize, usize)> {
                let (mut granted, mut grants, mut revokes) = (false, 0, 0);
                for stream in listener.incoming() {
                    let mut stream = stream?;
                    let mut line = String::new();
                    if io::BufReader::new(&stream).read_line(&mut line)? == 0 {
                        break;
                    }
                    let reply = match line.as_str() {
                        "grants dev\n" if granted => "ok 98304 off 1\nrw\tcode\n",
                        "grants dev\n" => "ok 98304 off 0\n",
                        "grant dev rw code\n" => {
                            assert_eq!(fs::read(marker_path)?, b"code");
                            grants += 1;
                            granted = true;
                            "ok granted\n"
                        }
                        "revoke dev code\n" => {
                            assert_eq!(fs::read(marker_path)?, b"code");
                            revokes += 1;
                            match revokes {
                                1 => "refused final: busy\n",
                                2 => {
                                    granted = false;
                                    "ok wrong\n"
                                }
                                _ => {
                                    granted = false;
                                    "ok revoked\n"
                                }
                            }
                        }
                        _ => "refused unexpected request\n",
                    };
                    stream.write_all(reply.as_bytes())?;
                }
                Ok((grants, revokes))
            });
            let wake = Wake(&socket);
            for edit in [share, GrantEdit::Unshare] {
                let previous = fs::read(&mounts).ok();
                let pending = fs::read(&marker).ok();
                let mut attempts = 0;
                loop {
                    match run(&td_alloc::Alloc::new(attempts), edit) {
                        Err(e) if e.kind() == io::ErrorKind::OutOfMemory && attempts < 128 => {
                            assert_eq!(fs::read(&mounts).ok(), previous);
                            assert_eq!(fs::read(&marker).ok(), pending);
                            attempts += 1;
                        }
                        Ok(()) if matches!(edit, GrantEdit::Share { .. }) => break,
                        Err(e)
                            if matches!(edit, GrantEdit::Unshare)
                                && e.kind() == io::ErrorKind::Other =>
                        {
                            assert!(e.get_ref().is_none());
                            break;
                        }
                        other => {
                            return other.and(Err(io::Error::other("unexpected grant result")))
                        }
                    }
                }
            }
            let unlimited = td_alloc::Alloc::UNLIMITED;
            assert_eq!(fs::read(&marker)?, b"code");
            assert_eq!(fs::read(&mounts)?, b"code\t/work\n");
            assert_eq!(
                run(&td_alloc::Alloc::new(0), GrantEdit::Unshare)
                    .err()
                    .map(|e| e.kind()),
                Some(io::ErrorKind::OutOfMemory)
            );
            assert_eq!(fs::read(&marker)?, b"code");
            let malformed = run(&unlimited, GrantEdit::Unshare).err();
            assert_eq!(
                malformed.map(|e| e.to_string()).as_deref(),
                Some("unexpected revoke reply")
            );
            assert_eq!(fs::read(&marker)?, b"code");
            run(&unlimited, GrantEdit::Unshare)?;
            assert!(fs::read(&mounts)?.is_empty());
            assert!(fs::read(&marker)?.is_empty());
            run(&unlimited, share)?;
            run(&unlimited, GrantEdit::Unshare)?;
            assert!(fs::read(&marker)?.is_empty());
            drop(wake);
            assert_eq!(
                server
                    .join()
                    .map_err(|_| io::Error::other("grant server panicked"))??,
                (2, 3)
            );
            Ok(())
        })
    }

    #[test]
    fn launcher_lists_readable_profiles_in_private_directories() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let home = td_fs::TempDir::new("launcher-profiles")?;
        let ledger = || {
            workload_accounts::Ledger::parse(
                "td-accounts-v1\nsandbox\tdev\t98310\nsandbox\tgone\t98311\n",
            )
        };
        let mut answer = Vec::new();
        launcher_ids(&UNLIMITED, &home, ledger, &mut answer)?;
        assert!(answer.is_empty());
        let base = state::base(&UNLIMITED, &home)?;
        let profiles = state::profiles(&UNLIMITED, &base)?;
        drop(state::Profile::create(
            &UNLIMITED, &profiles, "dev", None, None,
        )?);
        launcher_ids(&UNLIMITED, &home, ledger, &mut answer)?;
        assert_eq!(answer, [0, 6]);
        fs::set_permissions(&profiles, fs::Permissions::from_mode(0o755))?;
        assert!(launcher_ids(&UNLIMITED, &home, ledger, &mut Vec::new()).is_err());
        Ok(())
    }

    #[test]
    fn launcher_refusal_never_publishes_a_partial_listing() -> io::Result<()> {
        let dir = td_fs::TempDir::new("sandbox-launcher-admission")?;
        let base = state::base(&UNLIMITED, &dir)?;
        let profiles = state::profiles(&UNLIMITED, &base)?;
        for name in ["b", "bad", "dev", "unassigned", "workspace"] {
            drop(state::Profile::create(
                &UNLIMITED,
                &profiles,
                name,
                Some("native-glibc".into()),
                None,
            )?);
        }
        fs::write(profiles.join("bad/record"), b"broken\n")?;
        let ledger = || {
            workload_accounts::Ledger::parse(
            "td-accounts-v1\nsandbox\tb\t98312\nsandbox\tbad\t98305\nsandbox\tdev\t98308\nworkspace\tworkspace\t98309\n"
        )
        };
        for attempts in 0..128 {
            let policy = td_alloc::Alloc::new(attempts);
            let mut answer = Vec::new();
            match td_alloc::with_reservation_limit(0, || {
                launcher_ids(&policy, &dir, ledger, &mut answer)
            }) {
                Ok(()) => {
                    assert_eq!(answer, [0, 8, 0, 4]);
                    return Ok(());
                }
                Err(e) => {
                    assert_eq!(e.kind(), io::ErrorKind::OutOfMemory);
                    assert!(answer.is_empty());
                }
            }
        }
        Err(io::Error::other("launcher listing never admitted"))
    }

    #[test]
    fn runtime_and_device_edits_preserve_settings_on_refusal() -> io::Result<()> {
        let dir = td_fs::TempDir::new("sandbox-settings-admission")?;
        let profiles = state::profiles(&UNLIMITED, &dir)?;
        let imported = dir.join("old-home");
        let profile = state::Profile::create(
            &UNLIMITED,
            &profiles,
            "dev",
            Some("retired-runtime".into()),
            Some(imported.clone()),
        )?;
        profile.set_kvm(&UNLIMITED, false)?;
        drop(profile);
        for runtime in [true, false] {
            let mut attempts = 0;
            loop {
                let budget = td_alloc::Alloc::new(attempts);
                let result = td_alloc::with_reservation_limit(0, || {
                    if runtime {
                        set_runtime(&budget, &profiles, "dev", "native-glibc".into())
                    } else {
                        state::Profile::load(
                            &budget,
                            &profiles,
                            "dev",
                            Some(state::Access::Session),
                        )?
                        .set_kvm(&budget, true)
                    }
                });
                let record = state::Profile::read(&profiles, "dev")?;
                assert_eq!(record.old_home.as_ref(), Some(&imported));
                assert_eq!(
                    record.runtime.as_deref(),
                    Some(if runtime && result.is_err() {
                        "retired-runtime"
                    } else {
                        "native-glibc"
                    })
                );
                assert_eq!(record.kvm(&UNLIMITED)?, !runtime && result.is_ok());
                match result {
                    Ok(()) => break,
                    Err(e) if attempts < 64 && e.kind() == io::ErrorKind::OutOfMemory => {
                        attempts += 1
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        let result = set_runtime(&UNLIMITED, &profiles, "dev", "unknown".into());
        assert_eq!(
            result.err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidInput)
        );
        assert_eq!(
            state::Profile::read(&profiles, "dev")?.runtime.as_deref(),
            Some("native-glibc")
        );
        Ok(())
    }

    #[test]
    fn runtimes_lists_the_compiled_choices_without_an_intake_or_home() -> io::Result<()> {
        let mut output = Vec::new();
        runtime_catalog(&mut output)?;
        let listing = String::from_utf8(output).map_err(error)?;
        assert!(listing.contains("native\ttd (no download)\n"));
        assert!(listing.contains("\nnative-glibc\ttd, with td's glibc at /lib and /lib64"));
        assert!(state::runtime(&td_alloc::ScopedReservations, "native-glibc").is_ok());
        assert!(state::runtime(&td_alloc::ScopedReservations, "native").is_err());
        for runtime in flathub_app::FLATHUB_RUNTIMES {
            assert!(listing.contains(&format!("{}\t{}\n", runtime.name, runtime.exact_ref)));
        }
        assert!(listing.contains("Install Flathub runtimes in td-software"));
        Ok(())
    }

    /// Root as the commands see it: each request recorded, its answer
    /// chosen by its verb.
    #[derive(Default)]
    struct Fake {
        asked: RefCell<Vec<String>>,
        refuse: Option<&'static str>,
        /// Root's state of every name: held when set.
        held: bool,
    }

    impl Intake for Fake {
        fn ask_into<'a>(
            &self,
            admission: &impl td_alloc::Reservations,
            line: &str,
            reply: &'a mut Vec<u8>,
        ) -> io::Result<intake::Answer<'a>> {
            crate::workspace_intake::reserve_reply(admission, reply)?;
            self.asked.borrow_mut().push(line.to_string());
            if self.refuse.is_some_and(|verb| line.starts_with(verb)) {
                return Ok(intake::Answer::Refused("refused here"));
            }
            if self.held && line.starts_with("create ") {
                return Ok(intake::Answer::Refused(intake::EXISTS));
            }
            Ok(intake::Answer::Ok(if line.starts_with("create ") {
                "98304\n"
            } else if line.starts_with("status ") {
                if self.held {
                    "held 98304\n"
                } else {
                    "free 98304\n"
                }
            } else {
                "added\n"
            }))
        }
    }

    #[test]
    fn profile_publication_uses_the_operation_allowance() -> io::Result<()> {
        let home = td_fs::TempDir::new("sandbox-profile-admission")?;
        let base = state::base(&UNLIMITED, &home)?;
        let profiles = state::profiles(&UNLIMITED, &base)?;
        for (name, held) in [("new", false), ("existing", true)] {
            let fake = Fake {
                held,
                ..Fake::default()
            };
            for attempts in 0..64 {
                let admission = td_alloc::Alloc::new(attempts);
                let result = td_alloc::with_reservation_limit(0, || {
                    if held {
                        adopt(&admission, &profiles, name, &fake)
                    } else {
                        create(&admission, &profiles, name, &fake).map(|(_, uid)| uid)
                    }
                });
                match result {
                    Ok(uid) => {
                        assert_eq!(uid, 98304);
                        break;
                    }
                    Err(e) => assert_eq!(e.kind(), io::ErrorKind::OutOfMemory),
                }
                assert!(!profiles.join(name).exists());
                assert!(fake
                    .asked
                    .borrow()
                    .iter()
                    .all(|line| line == "status existing\n"));
            }
            state::Profile::read(&profiles, name)?;
            if !held {
                assert_eq!(*fake.asked.borrow(), ["create new\n"]);
            }
        }
        Ok(())
    }

    #[test]
    fn resource_limits_preserve_profile_and_root_refusals() -> io::Result<()> {
        let home = td_fs::TempDir::new("sandbox-profile-refusals")?;
        let profiles = state::profiles(&UNLIMITED, &home)?;
        let _held = state::Profile::create(&UNLIMITED, &profiles, "tools", None, None)?;
        let without_message =
            |action: &dyn Fn(&td_alloc::Alloc) -> Option<io::Error>, kind| -> io::Result<()> {
                for attempts in 0..32 {
                    let policy = td_alloc::Alloc::new(attempts);
                    let error = td_alloc::with_reservation_limit(0, || action(&policy))
                        .ok_or_else(|| io::Error::other("unexpected success"))?;
                    if error.kind() != io::ErrorKind::OutOfMemory {
                        assert_eq!(error.kind(), kind);
                        assert!(error.get_ref().is_none(), "{error:?}");
                        return Ok(());
                    }
                }
                Err(io::Error::other("refusal never reached"))
            };
        without_message(
            &|policy| state::Profile::create(policy, &profiles, "tools", None, None).err(),
            io::ErrorKind::AlreadyExists,
        )?;
        without_message(
            &|policy| state::removal(policy, &profiles, "tools").err(),
            io::ErrorKind::WouldBlock,
        )?;
        without_message(
            &|policy| adopt(policy, &profiles, "free", &Fake::default()).err(),
            io::ErrorKind::Other,
        )?;
        Ok(())
    }

    #[test]
    fn fresh_seed_reserves_the_share_and_intake_before_publication() -> io::Result<()> {
        for attempts in 0..96 {
            let home = td_fs::TempDir::new("sandbox-fresh-seed")?;
            let base = state::base(&UNLIMITED, &home)?;
            fs::write(base.join(import::MARKER), "done\n")?;
            let budget = td_alloc::Alloc::new(attempts);
            let root = Fake::default();
            let result =
                td_alloc::with_reservation_limit(0, || init_default(&budget, &home, &root));
            if let Err(e) = result {
                assert_eq!(e.kind(), io::ErrorKind::OutOfMemory);
                assert!(!base.join(".profiles/default").exists());
                let seeded = !root.asked.borrow().is_empty();
                assert_eq!(home.join("sandbox").exists(), seeded);
                if seeded {
                    assert_eq!(
                        *root.asked.borrow(),
                        ["create default\n", "grant default rw sandbox\n"]
                    );
                }
                let retry = Fake {
                    held: seeded,
                    ..Fake::default()
                };
                td_alloc::with_reservation_limit(0, || init_default(&UNLIMITED, &home, &retry))?;
                if seeded {
                    assert_eq!(*retry.asked.borrow(), ["create default\n"]);
                }
            } else {
                assert_eq!(
                    *root.asked.borrow(),
                    ["create default\n", "grant default rw sandbox\n"]
                );
                return Ok(());
            }
        }
        Err(io::Error::other("seed never admitted"))
    }

    #[test]
    fn refusing_to_read_default_preserves_its_settings() -> io::Result<()> {
        let home = td_fs::TempDir::new("sandbox-seed-admission")?;
        let base = state::base(&UNLIMITED, &home)?;
        fs::write(base.join(import::MARKER), "done\n")?;
        let profiles = state::profiles(&UNLIMITED, &base)?;
        let old_home = home.join("original-home");
        drop(state::Profile::create(
            &UNLIMITED,
            &profiles,
            "default",
            None,
            Some(old_home.clone()),
        )?);
        let fake = Fake::default();
        for attempts in 0..64 {
            let policy = td_alloc::Alloc::new(attempts);
            let result =
                td_alloc::with_reservation_limit(0, || init_default(&policy, &home, &fake));
            assert_eq!(
                state::Profile::read(&profiles, "default")?
                    .old_home
                    .as_ref(),
                Some(&old_home)
            );
            assert!(fake.asked.borrow().is_empty());
            match result {
                Ok(()) => return Ok(()),
                Err(e) => assert_eq!(e.kind(), io::ErrorKind::OutOfMemory),
            }
        }
        Err(io::Error::other("default never admitted"))
    }

    /// init-default imports first, then creates default through root with
    /// a private ~/sandbox shared writable; a second run asks nothing.
    #[test]
    fn init_default_imports_then_seeds_default_through_root() -> io::Result<()> {
        let home = td_fs::TempDir::new("sandbox-init-default")?;
        let fake = Fake::default();
        init_default(&UNLIMITED, &home, &fake)?;
        assert_eq!(
            *fake.asked.borrow(),
            ["create default\n", "grant default rw sandbox\n"]
        );
        let base = state::base(&UNLIMITED, &home)?;
        assert!(base.join(import::MARKER).exists());
        let profiles = state::profiles(&UNLIMITED, &base)?;
        assert!(state::entry_exists(&profiles.join("default"))?);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(home.join("sandbox"))?.permissions().mode() & 0o777,
            0o700
        );
        let again = Fake::default();
        init_default(&UNLIMITED, &home, &again)?;
        assert!(again.asked.borrow().is_empty());
        Ok(())
    }

    /// A seed whose share root refuses writes no record, so the next run
    /// tries again, and that run's creation of the sandbox the first left
    /// free completes it; a creation root refuses leaves no record.
    #[test]
    fn a_seed_cut_short_is_completed_and_a_refused_creation_leaves_no_record() -> io::Result<()> {
        let home = td_fs::TempDir::new("sandbox-init-refused")?;
        let fake = Fake {
            refuse: Some("grant "),
            ..Fake::default()
        };
        assert!(init_default(&UNLIMITED, &home, &fake).is_err());
        assert_eq!(
            *fake.asked.borrow(),
            ["create default\n", "grant default rw sandbox\n"]
        );
        let profiles = state::profiles(&UNLIMITED, &state::base(&UNLIMITED, &home)?)?;
        assert!(!state::entry_exists(&profiles.join("default"))?);
        let again = Fake::default();
        init_default(&UNLIMITED, &home, &again)?;
        assert_eq!(
            *again.asked.borrow(),
            ["create default\n", "grant default rw sandbox\n"]
        );
        assert!(state::entry_exists(&profiles.join("default"))?);
        let refused = Fake {
            refuse: Some("create "),
            ..Fake::default()
        };
        assert!(create(&UNLIMITED, &profiles, "tools", &refused).is_err());
        assert!(!state::entry_exists(&profiles.join("tools"))?);
        let (_, uid) = create(&UNLIMITED, &profiles, "tools", &Fake::default())?;
        assert_eq!(uid, 98304);
        assert!(state::entry_exists(&profiles.join("tools"))?);
        Ok(())
    }

    /// A sandbox root already holds is never created over: `create`
    /// leaves no record and says to adopt or delete; `adopt` records it,
    /// and only a held one; init-default adopts a held default as it is,
    /// granting nothing, and takes an unreadable record of it as none.
    #[test]
    fn a_held_sandbox_is_adopted_never_created_over() -> io::Result<()> {
        let home = td_fs::TempDir::new("sandbox-held")?;
        let profiles = state::profiles(&UNLIMITED, &state::base(&UNLIMITED, &home)?)?;
        let held = Fake {
            held: true,
            ..Fake::default()
        };
        let refused = create(&UNLIMITED, &profiles, "tools", &held).err();
        let refused = refused.map(|e| e.to_string()).unwrap_or_default();
        assert!(refused.contains("td-sandbox adopt tools"), "{refused}");
        assert!(!state::entry_exists(&profiles.join("tools"))?);
        assert_eq!(adopt(&UNLIMITED, &profiles, "tools", &held)?, 98304);
        assert!(state::Profile::read(&profiles, "tools").is_ok());
        assert!(adopt(&UNLIMITED, &profiles, "tools", &held).is_err());
        assert!(adopt(&UNLIMITED, &profiles, "other", &Fake::default()).is_err());
        assert!(!state::entry_exists(&profiles.join("other"))?);
        init_default(&UNLIMITED, &home, &held)?;
        assert_eq!(
            *held.asked.borrow(),
            [
                "create tools\n",
                "status tools\n",
                "status tools\n",
                "create default\n"
            ]
        );
        assert!(state::Profile::read(&profiles, "default").is_ok());
        // An unreadable record of default is none: made again.
        fs::remove_file(profiles.join("default/record"))?;
        let again = Fake {
            held: true,
            ..Fake::default()
        };
        init_default(&UNLIMITED, &home, &again)?;
        assert_eq!(*again.asked.borrow(), ["create default\n"]);
        assert!(state::Profile::read(&profiles, "default").is_ok());
        Ok(())
    }

    /// init-default shares only a private directory of the home reached
    /// as itself: a link at ~/sandbox, to a directory in the home or out
    /// of it, is refused before root is asked anything.
    #[test]
    fn init_default_refuses_a_linked_sandbox_directory() -> io::Result<()> {
        let home = td_fs::TempDir::new("sandbox-init-link")?;
        let elsewhere = td_fs::TempDir::new("sandbox-init-elsewhere")?;
        std::os::unix::fs::symlink(elsewhere.path(), home.join("sandbox"))?;
        let fake = Fake::default();
        assert!(init_default(&UNLIMITED, &home, &fake).is_err());
        assert!(fake.asked.borrow().is_empty());
        fs::remove_file(home.join("sandbox"))?;
        fs::create_dir(home.join("inner"))?;
        std::os::unix::fs::symlink(home.join("inner"), home.join("sandbox"))?;
        assert!(init_default(&UNLIMITED, &home, &fake).is_err());
        assert!(fake.asked.borrow().is_empty());
        Ok(())
    }

    /// Only a directory below the home is shared, by its home-relative
    /// path; one to unshare may be gone, or given as `inspect` shows it.
    #[test]
    fn shares_are_home_relative() -> io::Result<()> {
        let home = td_fs::TempDir::new("sandbox-share")?;
        let canonical = fs::canonicalize(home.path())?;
        let admission = td_alloc::Alloc::UNLIMITED;
        fs::create_dir_all(canonical.join("src/my project"))?;
        assert_eq!(
            grant_path(&admission, &canonical, &canonical.join("src/my project"))?,
            "src/my project"
        );
        assert!(grant_path(&admission, &canonical, &canonical).is_err());
        assert!(grant_path(&admission, &canonical, Path::new("/")).is_err());
        assert!(grant_path(&admission, &canonical, &canonical.join("absent")).is_err());
        assert_eq!(
            unshare_path(&admission, &canonical, home.path(), &canonical.join("gone"))?,
            "gone"
        );
        assert_eq!(
            unshare_path(
                &admission,
                &canonical,
                home.path(),
                Path::new("~/src/my project")
            )?,
            "src/my project"
        );
        assert!(unshare_path(&admission, &canonical, home.path(), Path::new("/srv")).is_err());
        Ok(())
    }

    #[test]
    fn list_reuses_one_query_and_continues_after_a_bad_grant_row() -> io::Result<()> {
        use std::io::BufRead;
        use std::os::unix::net::{UnixListener, UnixStream};

        let dir = td_fs::TempDir::new("sandbox-list")?;
        let profiles = state::profiles(&UNLIMITED, &dir)?;
        let longest = "c".repeat(workload_accounts::MAX_NAME_BYTES);
        for name in [longest.as_str(), "a", "bb"] {
            drop(state::Profile::create(
                &UNLIMITED, &profiles, name, None, None,
            )?);
        }
        let socket = dir.join("intake");
        let root = intake::Root {
            socket: &socket,
            patience: Duration::ZERO,
        };
        let mut out = Vec::new();
        for attempts in 0..2 {
            let error = list(&td_alloc::Alloc::new(attempts), &profiles, &root, &mut out).err();
            assert_eq!(error.map(|e| e.kind()), Some(io::ErrorKind::OutOfMemory));
            assert!(out.is_empty());
        }
        let listener = UnixListener::bind(&socket)?;
        let last_request = format!("grants {longest}\n");
        std::thread::scope(|scope| -> io::Result<()> {
            let server = scope.spawn(|| -> io::Result<()> {
                for stream in listener.incoming() {
                    let mut stream = stream?;
                    let mut line = String::new();
                    if io::BufReader::new(&stream).read_line(&mut line)? == 0 {
                        break;
                    }
                    let answer = match line.as_str() {
                        "grants a\n" => "ok 98304 off 2\nro\ta\nrw\tb\n",
                        "grants bb\n" => "ok 98305 host 2\nro\ta\nrx\tb\n",
                        s if s == last_request => "ok 98306 host 0\n",
                        _ => "refused unexpected request\n",
                    };
                    stream.write_all(answer.as_bytes())?;
                }
                Ok(())
            });
            // One growth each for the name vector and the reply.
            let result = td_alloc::with_reservation_limit(0, || {
                list(&td_alloc::Alloc::new(2), &profiles, &root, &mut out)
            });
            drop(UnixStream::connect(&socket)?);
            server
                .join()
                .map_err(|_| io::Error::other("list server panicked"))??;
            result
        })?;
        assert_eq!(out, format!("a\ttdw98304\tnetwork off\nbb\t-\troot's workspace intake answered amiss\n{longest}\ttdw98306\tnetwork host\n").as_bytes());
        Ok(())
    }

    #[test]
    fn inspect_names_the_account_its_grants_and_the_old_home() -> io::Result<()> {
        let base = td_fs::TempDir::new("sandbox-inspect")?;
        let profiles = state::profiles(&UNLIMITED, &base)?;
        drop(state::Profile::create(
            &UNLIMITED,
            &profiles,
            "default",
            None,
            Some(PathBuf::from("/h/.local/share/td-sandbox/default/home")),
        )?);
        let profile = state::Profile::read(&profiles, "default")?;
        let grants = intake::grant_rows("98304 off 3\nro\tMy Pictures\nrw\tsandbox\nro\tbooks\n")?;
        let mut layout = sandbox_layout::Layout::default();
        layout.add_in(&UNLIMITED, "My Pictures", "/pictures")?;
        layout.add_in(&UNLIMITED, "books", "shelf")?;
        profile.set_kvm(&UNLIMITED, true)?;
        let mut output = Vec::new();
        let human = Path::new("/var/home/alice");
        for attempts in 0..3 {
            let result = td_alloc::with_reservation_limit(0, || {
                inspect(
                    &td_alloc::Alloc::new(attempts),
                    &profile,
                    &layout,
                    &grants,
                    human,
                    &mut output,
                )
            });
            assert_eq!(
                result.err().map(|e| e.kind()),
                Some(io::ErrorKind::OutOfMemory)
            );
            assert!(output.is_empty());
        }
        let admission = td_alloc::Alloc::new(3);
        td_alloc::with_reservation_limit(0, || {
            inspect(&admission, &profile, &layout, &grants, human, &mut output)
        })?;
        assert_eq!(
            output,
            b"Account: tdw98304\nHome: /var/lib/td/workloads/98304\nNetwork: off\n\
             Runtime: native\nRead: ~/My Pictures -> /pictures\nWrite: ~/sandbox\nRead: ~/books -> ~/shelf\nKVM: on\n\
             Old home: /h/.local/share/td-sandbox/default/home (from before sandbox \
             accounts; left as it was)\n"
        );
        Ok(())
    }

    /// td-sandbox runs nothing of its own outside the jail: every session
    /// goes through root's intake, and only the relay inside the jail
    /// starts a program.
    #[test]
    fn td_sandbox_never_launches_the_jail_itself() {
        for (file, source) in [
            ("lib.rs", include_str!("lib.rs")),
            ("client.rs", include_str!("client.rs")),
            ("relay.rs", include_str!("relay.rs")),
            ("intake.rs", include_str!("intake.rs")),
            ("import.rs", include_str!("import.rs")),
            ("state.rs", include_str!("state.rs")),
            ("sessions.rs", include_str!("sessions.rs")),
        ] {
            let production = source.split("#[cfg(test)]").next().unwrap_or_default();
            for absent in [
                "td-jail",
                "--workspace",
                "launch-spec",
                "host_path",
                "allocate-workload",
                "/var/lib/td/grants.tsv",
            ] {
                assert!(!production.contains(absent), "{file}: {absent}");
            }
            let spawns = production.matches("Command::new(").count();
            assert_eq!(
                spawns,
                usize::from(file == "relay.rs"),
                "{file} spawns a program"
            );
        }
        let relay = include_str!("relay.rs");
        let inside = relay.split("pub fn inside(").nth(1).unwrap_or_default();
        assert!(inside.contains("Command::new(program)"));
        assert!(inside.contains("\"/opt/workspace/bin/td-sandbox\""));
    }
}
