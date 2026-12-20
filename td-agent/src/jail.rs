//! The workspace jail's launch (DESIGN.md §8): the tool host as td-jail's
//! `workspace` kind (applications/jail.md), over one stream socket that is
//! both its frames and its lifetime.
//!
//! td-agent writes the kind's spec, one per instance, and td-jail admits
//! it: canonical directories, no overlap, nothing reserved. What td-agent
//! itself refuses on top of that (its own state, credential locations,
//! `workspace_root`) is the workspace's admission, before a spec exists.
//!
//! On a host the programs are the copies `./install-apps` built from the
//! checkout and installed: td-jail and td-txt beside td-agent, and td-net's
//! launch names them in `TD_AGENT_JAIL` and `TD_AGENT_TXT`
//! (net/src/launch.rs). Without them there is no jail, and tools are
//! refused by name; nothing falls back to running them unconfined, which
//! only a workspace the human made so does (DESIGN.md §8, Unconfined
//! workspaces; `launch_unjailed`).

use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::host::Client;
use crate::repo::{self, Task};

/// The variables td-net's launch names the installed td-jail and td-txt in.
pub const JAIL_VAR: &str = "TD_AGENT_JAIL";
pub const TXT_VAR: &str = "TD_AGENT_TXT";
/// Where td-jail binds the spec's programs, each under its file name.
const PROGRAM_DIR: &str = "/opt/workspace/bin";
pub(crate) const ALIAS_DIR: &str = "/opt/workspace/path";
/// The most of td-jail's own diagnostics kept for a report.
const DIAGNOSTIC_KEEP: usize = 4096;
/// The most a maintenance instance's answer may be.
const MAX_ANSWER: usize = 64 * 1024;

/// The programs a jailed tool host needs, outside the jail.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Programs {
    pub jail: PathBuf,
    /// This program, the instance's entry.
    pub agent: PathBuf,
    pub txt: PathBuf,
}

/// The programs an unconfined workspace's tool host needs (DESIGN.md §8,
/// Unconfined workspaces): this program, its entry, and td-txt when the
/// launch names it, without which `grep` and `sed` are refused by name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Unjailed {
    pub agent: PathBuf,
    pub txt: Option<PathBuf>,
}

impl Unjailed {
    /// From the launch's variables: td-txt only when `TD_AGENT_TXT` names
    /// one, which must then be an absolute path to an executable file.
    pub fn from_env() -> Result<Self, String> {
        let agent = std::env::current_exe().map_err(|e| format!("this program's path: {e}"))?;
        let agent = fs::canonicalize(&agent).map_err(|e| format!("{}: {e}", agent.display()))?;
        let txt = match std::env::var_os(TXT_VAR).filter(|value| !value.is_empty()) {
            None => None,
            Some(txt) => {
                let txt = PathBuf::from(txt);
                let resolved = fs::canonicalize(&txt)
                    .ok()
                    .filter(|_| txt.is_absolute())
                    .filter(|path| {
                        fs::metadata(path).is_ok_and(|meta| {
                            meta.is_file() && meta.permissions().mode() & 0o111 != 0
                        })
                    });
                Some(resolved.ok_or_else(|| {
                    format!(
                        "{TXT_VAR} {} is not an absolute path to an executable file",
                        txt.display()
                    )
                })?)
            }
        };
        Ok(Self { agent, txt })
    }

    /// The programs it runs.
    pub fn all(&self) -> Vec<&Path> {
        std::iter::once(self.agent.as_path())
            .chain(self.txt.as_deref())
            .collect()
    }
}

/// The host trees td-jail binds into every instance (applications/jail.md,
/// the `workspace` kind), which a `PATH` directory must resolve into.
pub(crate) const SYSTEM_TREES: &[&str] = &[
    "/bin", "/gnu", "/lib", "/lib32", "/lib64", "/libx32", "/nix", "/sbin", "/td", "/usr",
];

/// The most `PATH` directories named to td-jail, which refuses more.
const MAX_PATH_DIRECTORIES: usize = 16;

/// `path`'s directories as they resolve, those inside a tree every
/// instance binds, each once, in order, at most `MAX_PATH_DIRECTORIES`:
/// so a host whose tools are in a profile under the home, as Guix's and
/// Nix's are, finds them in the instance by name, where they lie in its
/// store. Nothing is bound for them; they are bound already.
pub fn system_path(path: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for directory in path.map(std::env::split_paths).into_iter().flatten() {
        if found.len() == MAX_PATH_DIRECTORIES {
            break;
        }
        let Ok(resolved) = fs::canonicalize(&directory) else {
            continue;
        };
        let inside = SYSTEM_TREES.iter().any(|tree| resolved.starts_with(tree));
        let named = resolved
            .to_str()
            .is_some_and(|name| !name.contains([':', '\n', '\r']));
        if directory.is_absolute()
            && inside
            && named
            && resolved.is_dir()
            && !found.contains(&resolved)
        {
            found.push(resolved);
        }
    }
    found
}

impl Programs {
    /// From the launch's variables, with this program as the entry.
    pub fn from_env() -> Result<Self, String> {
        let admission = td_alloc::Alloc::UNLIMITED;
        Self::from_env_in(&admission)
    }

    pub(crate) fn from_env_in(admission: &td_alloc::Alloc) -> Result<Self, String> {
        if crate::workspace_slot::product()
            .map_err(|e| crate::workspace_slot::io_error(admission, e))?
        {
            return Self::new(
                "/bin/td-jail".into(),
                "/bin/td-agent".into(),
                "/bin/td-txt".into(),
            );
        }
        let named = |var: &str| {
            std::env::var_os(var)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .ok_or_else(|| {
                    format!(
                        "no workspace jail: {var} is not set, so tools cannot run confined \
                         and are refused (td's launcher card sets it; on a host, ./install-apps \
                         installs td-jail and td-txt and the launch does)"
                    )
                })
        };
        let agent = std::env::current_exe().map_err(|e| format!("this program's path: {e}"))?;
        Self::new(named(JAIL_VAR)?, agent, named(TXT_VAR)?)
    }

    /// Each must be an absolute path to an executable file; td-jail must
    /// be named `td-jail`, since its argv[0] selects its kind, and the
    /// entry and td-txt need distinct file names, since they share one
    /// directory inside.
    pub fn new(jail: PathBuf, agent: PathBuf, txt: PathBuf) -> Result<Self, String> {
        // Named as they resolve, so what is checked, protected from the
        // model's writes and run is one file, never a link to it.
        let canonical = |what: &str, path: PathBuf| {
            if !path.is_absolute() {
                return Err(format!(
                    "the workspace jail's {what} {} is not an absolute path",
                    path.display()
                ));
            }
            fs::canonicalize(&path)
                .map_err(|e| format!("the workspace jail's {what} {}: {e}", path.display()))
        };
        let jail = canonical("td-jail", jail)?;
        let agent = canonical("td-agent", agent)?;
        let txt = canonical("td-txt", txt)?;
        for (what, path) in [("td-jail", &jail), ("td-agent", &agent), ("td-txt", &txt)] {
            let executable = fs::metadata(path)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
            if !path.is_absolute() || !executable {
                return Err(format!(
                    "the workspace jail's {what} {} is not an absolute path to an \
                     executable file",
                    path.display()
                ));
            }
        }
        if jail.file_name() != Some("td-jail".as_ref()) {
            return Err(format!(
                "the workspace jail {} is not named td-jail",
                jail.display()
            ));
        }
        if agent.file_name() == txt.file_name() {
            return Err("td-agent and td-txt share a file name".into());
        }
        Ok(Self { jail, agent, txt })
    }

    /// The programs td-agent runs, outside the jail or in it.
    pub fn all(&self) -> [&Path; 3] {
        [&self.jail, &self.agent, &self.txt]
    }

    fn inside(path: &Path) -> Result<PathBuf, String> {
        path.file_name()
            .map(|name| Path::new(PROGRAM_DIR).join(name))
            .ok_or_else(|| format!("{} has no file name", path.display()))
    }
}

/// What one instance binds (§8): its private home, the ready worktrees,
/// a repository workspace's checkouts and repositories with their git
/// mount chains, the store's objects they borrow, and the shared
/// directories, read-only or read-write.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Policy {
    /// A td conversation's persistent account or a review's leased account.
    /// Development hosts retain their caller-owned spec.
    pub account: Option<crate::workspace_slot::Account>,
    /// Host networking for ordinary development; reviews remain isolated.
    pub development: bool,
    pub scratch: Vec<PathBuf>,
    pub home: PathBuf,
    pub worktrees: Vec<PathBuf>,
    /// Linked worktrees of `repositories`, each with its `.git` bound
    /// read-only over it.
    pub checkouts: Vec<PathBuf>,
    pub repositories: Vec<PathBuf>,
    /// The store `objects/` directories the repositories' alternates
    /// name, read-only and no root of the tool host's.
    pub objects: Vec<PathBuf>,
    pub read: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
    /// The tool host's working directory when it is not the first root
    /// (`toolhost::Config::directory`).
    pub directory: Option<PathBuf>,
    /// The Flathub runtime td-jail binds at `/usr`, by td name (DESIGN.md
    /// §8, Runtime): a development instance's whose template names one,
    /// never a maintenance or review instance's.
    pub runtime: Option<String>,
    pub sandbox: Option<td_sandbox::client::Sandbox>,
}

impl Policy {
    /// The directories the tool host may act in: the worktrees, the
    /// checkouts and the shared directories, never the home, a
    /// repository or the store.
    pub fn roots(&self) -> Vec<PathBuf> {
        self.root_paths().cloned().collect()
    }

    pub(crate) fn root_paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.worktrees
            .iter()
            .chain(&self.checkouts)
            .chain(&self.read)
            .chain(&self.write)
    }
}

impl Policy {
    /// The directories the tool host may change: the worktrees, the
    /// checkouts and the shared directories made writable, never one
    /// shared read-only (DESIGN.md §8, Unconfined workspaces).
    pub fn writable_roots(&self) -> Vec<PathBuf> {
        self.worktrees
            .iter()
            .chain(&self.checkouts)
            .chain(&self.write)
            .cloned()
            .collect()
    }
}

/// The spec's text: td-jail's exact, ordered keyfile, with `path` the
/// directories put first on the instance's `PATH`.
pub fn spec_text(programs: &Programs, policy: &Policy, path: &[PathBuf]) -> Result<String, String> {
    spec_text_with_aliases(programs, policy, path, &[])
}

pub(crate) fn host_aliases() -> Vec<crate::host_path::Alias> {
    crate::host_path::aliases(std::env::var_os("PATH").as_deref(), |source| {
        SYSTEM_TREES.iter().any(|tree| source.starts_with(tree))
    })
}

pub(crate) fn host_spec_text(programs: &Programs, policy: &Policy) -> Result<String, String> {
    let path = std::env::var_os("PATH");
    spec_text_with_aliases(
        programs,
        policy,
        &system_path(path.as_deref()),
        &host_aliases(),
    )
}

/// Whether absolute `path` is or lies below one of
/// `WORKSPACE_RUNTIME_TREES`, by component.
fn in_workspace_runtime_tree(path: &Path) -> bool {
    path.strip_prefix("/").is_ok_and(|relative| {
        crate::flathub_app::WORKSPACE_RUNTIME_TREES
            .iter()
            .any(|tree| relative.starts_with(tree))
    })
}

fn spec_text_with_aliases(
    programs: &Programs,
    policy: &Policy,
    path: &[PathBuf],
    aliases: &[crate::host_path::Alias],
) -> Result<String, String> {
    if aliases.len() > crate::host_path::MAX_ALIASES {
        return Err("too many PATH aliases".into());
    }
    let mut text = String::from("format=1\n");
    if policy.development {
        text.push_str("profile=development\n");
    }
    // td-jail checks it is declared; a name kept to the syntax cannot
    // break a line.
    if let Some(runtime) = &policy.runtime {
        if !crate::flathub_app::valid_name(runtime) {
            return Err(format!("{runtime:?} is no runtime's td name"));
        }
        text.push_str("runtime=");
        text.push_str(runtime);
        text.push('\n');
    }
    // With a runtime, the host's `/usr`, `/lib` and `/lib64` are not
    // bound, and td-jail refuses a path directory or alias source there,
    // which inside the jail would be the runtime's: nothing there is named.
    let kept = |path: &Path| policy.runtime.is_none() || !in_workspace_runtime_tree(path);
    let mut line = |key: &str, path: &Path| -> Result<(), String> {
        let value = path
            .to_str()
            .filter(|value| path.is_absolute() && !value.contains(['\n', '\r', '\0']))
            .ok_or_else(|| format!("{} cannot be named to the jail", path.display()))?;
        if let Some(name) = key.strip_prefix("alias=") {
            text.push_str("alias=");
            text.push_str(name);
            text.push(' ');
        } else {
            text.push_str(key);
            text.push('=');
        }
        text.push_str(value);
        text.push('\n');
        Ok(())
    };
    line("entry", &programs.agent)?;
    line("program", &programs.txt)?;
    for alias in aliases.iter().filter(|alias| kept(&alias.source)) {
        if !crate::host_path::valid_name(&alias.name) {
            return Err("invalid PATH alias name".into());
        }
        line(&format!("alias={}", alias.name), &alias.source)?;
    }
    for directory in path.iter().filter(|directory| kept(directory)) {
        line("path", directory)?;
    }
    line("home", &policy.home)?;
    for tree in &policy.scratch {
        line("scratch", tree)?;
    }
    for tree in &policy.worktrees {
        line("worktree", tree)?;
    }
    for tree in &policy.checkouts {
        line("checkout", tree)?;
    }
    for tree in &policy.repositories {
        line("repository", tree)?;
    }
    for tree in policy.objects.iter().chain(&policy.read) {
        line("read", tree)?;
    }
    for tree in &policy.write {
        line("write", tree)?;
    }
    Ok(text)
}

/// `dir`, created if need be, made the caller's alone, and named as it
/// resolves, since td-jail takes only canonical paths.
fn private_dir(dir: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()))
}

/// Writes `text` as a fresh spec in `dir`, which only the caller can
/// write, and returns its path.
fn write_spec(dir: &Path, text: &str) -> Result<PathBuf, String> {
    let dir = private_dir(dir)?;
    let name = crate::store::random_hex(8).map_err(|e| format!("a spec name: {e}"))?;
    let path = dir.join(format!("spec-{name}"));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(text.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

/// Starts a tool host in a fresh instance of `policy`, its spec written
/// in `spec_dir`. The instance ends when the client is dropped, and with
/// this process: td-jail ties itself to the thread that starts it, so a
/// conversation launches from its main thread (§8).
pub fn launch(programs: &Programs, policy: &Policy, spec_dir: &Path) -> Result<Client, String> {
    launch_linked(programs, policy, spec_dir, None)
}

/// `launch`, the tool host serving the network proxy when `linked` is
/// given, whose links it judges and opens (DESIGN.md §10).
pub fn launch_linked(
    programs: &Programs,
    policy: &Policy,
    spec_dir: &Path,
    linked: Option<crate::egress::Linked>,
) -> Result<Client, String> {
    if policy.development && linked.is_some() {
        return Err("development commands use host networking, not the egress proxy".into());
    }
    if let Some(sandbox) = &policy.sandbox {
        if linked.is_some() {
            return Err("a named sandbox uses its own network policy".into());
        }
        // Keep root's bounded run request independent of the number and
        // length of grants. The unprivileged tool host receives its path
        // guidance over stdin; root alone decides which grants are mounted.
        let admission = td_alloc::Alloc::UNLIMITED;
        let word = |s| td_alloc::string_in(&admission, s).map_err(|_| String::new());
        let arguments = [word("/bin/td-agent")?, word("sandbox-tool-host")?];
        let (reader, mut writer, shutdown) = sandbox
            .launch(&admission, &arguments)
            .map_err(|e| crate::workspace_slot::io_error(&admission, e))?;
        if let Err(error) = crate::toolhost::write_sandbox_roots(
            &mut writer,
            std::iter::once(sandbox.home.as_path())
                .chain(sandbox.shares.iter().map(|(path, _)| path.as_path())),
        ) {
            let _ = shutdown.shutdown(std::net::Shutdown::Both);
            return Err(crate::workspace_slot::io_error(&admission, error));
        }
        return Ok(Client::over(reader, writer).owning_root(admission, shutdown));
    }
    if let Some(account) = &policy.account {
        let admission = td_alloc::Alloc::UNLIMITED;
        let arguments = host_arguments(&admission, policy, linked.is_some())
            .map_err(|e| crate::workspace_slot::io_error(&admission, e))?;
        let stream = account
            .launch(&admission, policy, &arguments)
            .map_err(|e| crate::workspace_slot::io_error(&admission, e))?;
        let reader = stream
            .try_clone()
            .map_err(|e| crate::workspace_slot::io_error(&admission, e))?;
        let shutdown = stream
            .try_clone()
            .map_err(|e| crate::workspace_slot::io_error(&admission, e))?;
        stream
            .set_write_timeout(Some(crate::egress::PIPE_STEP))
            .map_err(|e| crate::workspace_slot::io_error(&admission, e))?;
        return Ok(Client::linked(reader, stream, linked).owning_root(admission, shutdown));
    }
    let policy = Policy {
        home: private_dir(&policy.home)?,
        ..policy.clone()
    };
    let spec = write_spec(spec_dir, &host_spec_text(programs, &policy)?)?;
    let launched = start(programs, &policy, &spec, linked);
    if launched.is_err() {
        let _ = fs::remove_file(&spec);
    }
    launched
}

pub(crate) fn host_arguments(
    admission: &impl td_alloc::Reservations,
    policy: &Policy,
    linked: bool,
) -> io::Result<Vec<String>> {
    let mut words = Vec::new();
    let oom = |_| io::Error::from(io::ErrorKind::OutOfMemory);
    let mut add = |word: &str| -> io::Result<()> {
        let word = td_alloc::string_in(admission, word).map_err(oom)?;
        td_alloc::push_in(admission, &mut words, word).map_err(oom)
    };
    add("tool-host")?;
    add("--txt")?;
    add("/opt/workspace/bin/td-txt")?;
    if linked {
        add("--proxy")?;
    }
    if let Some(dir) = &policy.directory {
        add("--directory")?;
        add(dir
            .to_str()
            .ok_or_else(|| io::Error::other("workspace path is not UTF-8"))?)?;
    }
    for path in policy
        .worktrees
        .iter()
        .chain(&policy.checkouts)
        .chain(&policy.read)
        .chain(&policy.write)
    {
        add("--root")?;
        add(path
            .to_str()
            .ok_or_else(|| io::Error::other("workspace path is not UTF-8"))?)?;
    }
    Ok(words)
}

fn start(
    programs: &Programs,
    policy: &Policy,
    spec: &Path,
    linked: Option<crate::egress::Linked>,
) -> Result<Client, String> {
    let (ours, theirs) = UnixStream::pair().map_err(|e| format!("the jail's channel: {e}"))?;
    let channel = |e: io::Error| format!("the jail's channel: {e}");
    let theirs_in = theirs.try_clone().map_err(channel)?;
    let reader = ours.try_clone().map_err(channel)?;
    // Each write returns within a step, so `egress::Pipe` holds a frame to
    // its deadline however slowly a tool host reads.
    ours.set_write_timeout(Some(crate::egress::PIPE_STEP))
        .map_err(channel)?;
    let mut command = Command::new(&programs.jail);
    // td-jail gives the instance its own fixed environment; nothing of
    // this process's reaches even its outer stages.
    command
        .env_clear()
        .arg("--workspace")
        .arg(std::process::id().to_string())
        .arg(spec)
        .arg("tool-host")
        .arg("--txt")
        .arg(Programs::inside(&programs.txt)?);
    if linked.is_some() {
        command.arg("--proxy");
    }
    if let Some(directory) = &policy.directory {
        command.arg("--directory").arg(directory);
    }
    for root in policy.roots() {
        command.arg("--root").arg(root);
    }
    let mut child = command
        .stdin(Stdio::from(OwnedFd::from(theirs_in)))
        .stdout(Stdio::from(OwnedFd::from(theirs)))
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{}: {e}", programs.jail.display()))?;
    drop(command);
    let tail = Arc::new(Tail::default());
    let reading = child.stderr.take().and_then(|mut stderr| {
        let kept = Arc::clone(&tail);
        std::thread::Builder::new()
            .name("td-jail-stderr".into())
            .spawn(move || kept.keep(&mut stderr))
            .ok()
    });
    if reading.is_none() {
        tail.end();
    }
    Ok(Client::linked(reader, ours, linked).owning(child, spec.to_path_buf(), tail))
}

/// Why an unconfined workspace runs no runtime (DESIGN.md §8, Runtime):
/// only td-jail binds one, and only a template's workspace, always
/// jailed, names one.
pub(crate) fn unconfined_runtime(runtime: &str) -> String {
    format!(
        "an unconfined workspace runs outside any jail, so it cannot bind the runtime {runtime:?}"
    )
}

/// Starts a tool host for an unconfined workspace (DESIGN.md §8,
/// Unconfined workspaces): this program as `tool-host`, outside any jail,
/// its roots and td-txt named as they are, with the whole of this process's
/// environment, and in a process group of its own. Dropping the client shuts its channel, which the
/// host ends on, cancelling its calls and so killing each command's `sh`,
/// and kills it only if it has not ended within a few seconds; what a
/// command started beside its `sh` is not ended.
pub fn launch_unjailed(programs: &Unjailed, policy: &Policy) -> Result<Client, String> {
    if policy.sandbox.is_some() {
        return Err("a named sandbox cannot run unconfined".into());
    }
    if let Some(runtime) = &policy.runtime {
        return Err(unconfined_runtime(runtime));
    }
    let (ours, theirs) = UnixStream::pair().map_err(|e| format!("the tool host's channel: {e}"))?;
    let channel = |e: io::Error| format!("the tool host's channel: {e}");
    let theirs_in = theirs.try_clone().map_err(channel)?;
    let reader = ours.try_clone().map_err(channel)?;
    let shut = ours.try_clone().map_err(channel)?;
    ours.set_write_timeout(Some(crate::egress::PIPE_STEP))
        .map_err(channel)?;
    let mut command = Command::new(&programs.agent);
    command.arg("tool-host").arg("--whole-environment");
    if let Some(txt) = &programs.txt {
        command.arg("--txt").arg(txt);
    }
    if let Some(directory) = &policy.directory {
        command.arg("--directory").arg(directory);
    }
    let roots = policy.roots();
    for root in &roots {
        command.arg("--root").arg(root);
    }
    if let Some(first) = roots.first() {
        command.current_dir(first);
    }
    {
        use std::os::unix::process::CommandExt;
        // A terminal's signals for the window are not its.
        command.process_group(0);
    }
    let mut child = command
        .stdin(Stdio::from(OwnedFd::from(theirs_in)))
        .stdout(Stdio::from(OwnedFd::from(theirs)))
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{}: {e}", programs.agent.display()))?;
    drop(command);
    let tail = Arc::new(Tail::default());
    let reading = child.stderr.take().and_then(|mut stderr| {
        let kept = Arc::clone(&tail);
        std::thread::Builder::new()
            .name("tool-host-stderr".into())
            .spawn(move || kept.keep(&mut stderr))
            .ok()
    });
    if reading.is_none() {
        tail.end();
    }
    Ok(Client::linked(reader, ours, None).owning_unjailed(child, tail, shut))
}

/// Runs `task` in a maintenance instance of `policy` (DESIGN.md §9), its
/// spec written in `spec_dir`, and returns its answer. It blocks its
/// thread, to which td-jail ties itself, for at most `time`; past it the
/// instance is killed, which takes every process in it.
pub fn maintain(
    programs: &Programs,
    policy: &Policy,
    spec_dir: &Path,
    task: &Task,
    time: Duration,
) -> Result<String, String> {
    if let Some(account) = &policy.account {
        let admission = td_alloc::Alloc::UNLIMITED;
        return root_maintenance(
            &admission,
            account,
            policy,
            task,
            time,
            &mut |ours, deadline| raw_answer(ours, deadline, time),
        );
    }
    let policy = Policy {
        home: private_dir(&policy.home)?,
        ..policy.clone()
    };
    let spec = write_spec(spec_dir, &host_spec_text(programs, &policy)?)?;
    let answered = run_maintenance(programs, &spec, task, time, &mut |ours, deadline| {
        raw_answer(ours, deadline, time)
    });
    let _ = fs::remove_file(&spec);
    answered
}

/// Runs `task`, an export, in a maintenance instance of `policy`, as
/// `maintain` does, writing the pack it sends to a new file at `pack`
/// (DESIGN.md §9), which is removed when the export fails; its answer
/// is the commit exported. `pack`'s directory must be one no jail can
/// write, so the file removed is the one made.
pub fn export(
    programs: &Programs,
    policy: &Policy,
    spec_dir: &Path,
    task: &Task,
    time: Duration,
    pack: &Path,
) -> Result<String, String> {
    if let Some(account) = &policy.account {
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(pack)
            .map_err(|e| crate::workspace_slot::io_error(&admission, e))?;
        let answer = root_maintenance(
            &admission,
            account,
            policy,
            task,
            time,
            &mut |ours, deadline| framed_answer(ours, deadline, time, &mut file, pack),
        );
        if answer.is_err() {
            let _ = fs::remove_file(pack);
        }
        return answer;
    }
    let policy = Policy {
        home: private_dir(&policy.home)?,
        ..policy.clone()
    };
    // Checked before the file is made, so no failure leaves it.
    let text = host_spec_text(programs, &policy)?;
    // Made here, new, so a file that was there is neither written over
    // nor removed.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(pack)
        .map_err(|e| format!("{}: {e}", pack.display()))?;
    let answered = write_spec(spec_dir, &text).and_then(|spec| {
        let answered = run_maintenance(programs, &spec, task, time, &mut |ours, deadline| {
            framed_answer(ours, deadline, time, &mut file, pack)
        });
        let _ = fs::remove_file(&spec);
        answered
    });
    if answered.is_err() {
        let _ = fs::remove_file(pack);
    }
    answered
}

/// The answer the channel gives until every end of it closes, as the
/// instance's last process exits.
fn raw_answer(ours: &mut UnixStream, deadline: Instant, time: Duration) -> Result<Vec<u8>, String> {
    let mut answer = Vec::new();
    let mut buffer = [0u8; 4096];
    let read = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break Err(format!("maintenance took more than {time:?}"));
        }
        if let Err(e) = ours.set_read_timeout(Some(left)) {
            break Err(format!("the jail's channel: {e}"));
        }
        match ours.read(&mut buffer) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                answer.extend_from_slice(buffer.get(..n).unwrap_or_default());
                if answer.len() > MAX_ANSWER {
                    break Err("the maintenance instance said too much".into());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => break Err(format!("the jail's channel: {e}")),
        }
    };
    read.map(|()| answer)
}

#[cfg(test)]
mod export_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// What an instance sends, read as an export's answer: the pack
    /// written to its file, then the answer line; anything out of place,
    /// or no answer, refused.
    #[test]
    fn an_exports_frames_become_its_pack_and_answer() {
        // Under /dev/shm (TESTING.md, "Synced fixture state on a loaded
        // host"): the whole pack is written and synced within 5 s.
        let dir = td_fs::TempDir::new_in(Path::new("/dev/shm"), "jail-export").unwrap();
        let read = |frames: &[&[u8]], name: &str| {
            let (mut ours, mut theirs) = UnixStream::pair().unwrap();
            for frame in frames {
                crate::frame::write(&mut theirs, frame).unwrap();
            }
            drop(theirs);
            let pack = dir.path().join(name);
            let mut file = fs::File::create(&pack).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let time = Duration::from_secs(5);
            let answer = framed_answer(&mut ours, deadline, time, &mut file, &pack);
            (answer, fs::read(&pack).ok())
        };
        let (answer, pack) = read(&[b"pPACK", b"p-more", b"aok abc\n"], "whole");
        // Bytes that trickle in, or none after a frame's length, hold a
        // frame no longer than the deadline.
        for (name, pause) in [("trickle", 0), ("silent", 1500)] {
            let trickled = dir.path().join(name);
            let mut file = fs::File::create(&trickled).unwrap();
            let (mut ours, mut theirs) = UnixStream::pair().unwrap();
            // The clock starts before the writer does, so the deadline
            // passes while the writer is still sending: a read this thread
            // makes late meets the deadline, not the writer's close.
            let started = Instant::now();
            let writer = std::thread::spawn(move || {
                let _ = theirs.write_all(&64u32.to_be_bytes());
                std::thread::sleep(Duration::from_millis(pause));
                for _ in 0..40 {
                    std::thread::sleep(Duration::from_millis(50));
                    if theirs.write_all(b"p").is_err() {
                        break;
                    }
                }
            });
            let time = Duration::from_millis(300);
            let late = framed_answer(&mut ours, started + time, time, &mut file, &trickled);
            let late = late.unwrap_err();
            assert!(
                late.starts_with("maintenance took more than"),
                "{name}: {late}"
            );
            let elapsed = started.elapsed();
            assert!(elapsed < Duration::from_secs(1), "{name}: {elapsed:?}");
            drop(ours);
            writer.join().unwrap();
        }
        // A spec that cannot be written fails before any file is made.
        let programs = Programs {
            jail: "/bin/td-jail".into(),
            agent: "/bin/td-agent".into(),
            txt: "/bin/td-txt".into(),
        };
        let policy = Policy {
            home: dir.path().join("home\nhidden"),
            ..Policy::default()
        };
        let task = Task::Survey {
            git: "/usr/bin/git".into(),
            repository: "/r".into(),
            id: "r".into(),
            checkout: "/c".into(),
            bases: vec!["a".repeat(40)],
        };
        let unmade = dir.path().join("unmade.pack");
        let time = Duration::from_secs(1);
        assert!(export(&programs, &policy, dir.path(), &task, time, &unmade).is_err());
        assert!(!unmade.exists());
        assert_eq!(answer.unwrap(), b"ok abc\n");
        assert_eq!(pack.unwrap(), b"PACK-more");
        let mut long = vec![b'a'];
        long.extend(std::iter::repeat_n(b'x', MAX_ANSWER + 1));
        for (frames, name) in [
            (&[long.as_slice()][..], "long"),
            (&[b"pPACK".as_slice()][..], "unanswered"),
            (&[b"aok abc\n".as_slice(), b"pPACK"][..], "after"),
            (&[b"xwhat".as_slice(), b"aok abc\n"][..], "untagged"),
        ] {
            assert!(read(frames, name).0.is_err(), "{name}");
        }
    }
}

/// A stream read only until `deadline`: each read is given what is left
/// of it, so bytes that trickle in cannot hold a frame past it.
struct Until<'a> {
    stream: &'a mut UnixStream,
    deadline: Instant,
}

impl Read for Until<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buffer)
    }
}

/// An export's answer: its pack frames (`p`) written to `file`, the
/// one at `pack`, at most `git::MAX_PACK` bytes of them, then its answer
/// line (`a`), and then nothing until the channel closes.
fn framed_answer(
    ours: &mut UnixStream,
    deadline: Instant,
    time: Duration,
    file: &mut fs::File,
    pack: &Path,
) -> Result<Vec<u8>, String> {
    let mut size = 0u64;
    let mut answer = None;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(format!("maintenance took more than {time:?}"));
        }
        let payload = match crate::frame::read(&mut Until {
            stream: ours,
            deadline,
        }) {
            Ok(Some(payload)) => payload,
            Ok(None) => break,
            Err(crate::frame::Error::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(format!("maintenance took more than {time:?}"));
            }
            Err(e) => return Err(format!("the jail's channel: {e}")),
        };
        match (payload.split_first(), &answer) {
            (Some((b'p', chunk)), None) => {
                size = size.saturating_add(chunk.len() as u64);
                if size > crate::git::MAX_PACK {
                    return Err(format!(
                        "the export is past the {}-byte bound",
                        crate::git::MAX_PACK
                    ));
                }
                file.write_all(chunk)
                    .map_err(|e| format!("{}: {e}", pack.display()))?;
            }
            (Some((b'a', line)), None) if line.len() <= MAX_ANSWER => {
                answer = Some(line.to_vec());
            }
            _ => return Err("the maintenance instance said something out of place".into()),
        }
    }
    file.sync_all()
        .map_err(|e| format!("{}: {e}", pack.display()))?;
    answer.ok_or_else(|| "the maintenance instance gave no answer".to_string())
}

/// What makes a maintenance instance's answer of its channel, by a
/// deadline.
type Reader<'a> = dyn FnMut(&mut UnixStream, Instant) -> Result<Vec<u8>, String> + 'a;

fn root_maintenance(
    admission: &td_alloc::Alloc,
    account: &crate::workspace_slot::Account,
    policy: &Policy,
    task: &Task,
    time: Duration,
    read: &mut Reader,
) -> Result<String, String> {
    let deadline = Instant::now().checked_add(time).ok_or_else(|| {
        crate::workspace_slot::error_in(admission, "invalid maintenance deadline")
    })?;
    let task_args = task.args();
    let mut args = td_alloc::with_capacity_in(admission, task_args.len().saturating_add(1))
        .map_err(|_| String::new())?;
    td_alloc::push_in(
        admission,
        &mut args,
        td_alloc::string_in(admission, repo::MAINTAIN).map_err(|_| String::new())?,
    )
    .map_err(|_| String::new())?;
    for arg in task_args {
        td_alloc::push_in(
            admission,
            &mut args,
            arg.into_string().map_err(|_| {
                crate::workspace_slot::error_in(admission, "maintenance argument is not UTF-8")
            })?,
        )
        .map_err(|_| String::new())?;
    }
    let mut stream = account
        .launch(admission, policy, &args)
        .map_err(|e| crate::workspace_slot::io_error(admission, e))?;
    let answered = read(&mut stream, deadline).and_then(|bytes| repo::read_answer(&bytes));
    let _ = stream.shutdown(std::net::Shutdown::Both);
    answered.map_err(|why| crate::host::with_root_log(admission, why))
}

/// Runs `task` in a maintenance instance from `spec`, its answer what
/// `read` makes of the channel by the deadline.
fn run_maintenance(
    programs: &Programs,
    spec: &Path,
    task: &Task,
    time: Duration,
    read: &mut Reader,
) -> Result<String, String> {
    let now = Instant::now();
    let deadline = now.checked_add(time).unwrap_or(now);
    let (mut ours, theirs) = UnixStream::pair().map_err(|e| format!("the jail's channel: {e}"))?;
    let theirs_in = theirs
        .try_clone()
        .map_err(|e| format!("the jail's channel: {e}"))?;
    let mut child = Command::new(&programs.jail)
        .env_clear()
        .arg("--workspace")
        .arg(std::process::id().to_string())
        .arg(spec)
        .arg(repo::MAINTAIN)
        .args(task.args())
        .stdin(Stdio::from(OwnedFd::from(theirs_in)))
        .stdout(Stdio::from(OwnedFd::from(theirs)))
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{}: {e}", programs.jail.display()))?;
    let tail = Arc::new(Tail::default());
    let reading = child.stderr.take().and_then(|mut stderr| {
        let kept = Arc::clone(&tail);
        std::thread::Builder::new()
            .name("td-jail-stderr".into())
            .spawn(move || kept.keep(&mut stderr))
            .ok()
    });
    if reading.is_none() {
        tail.end();
    }
    let said = |what: String| match tail.text(Duration::from_secs(2)) {
        Some(text) if !text.trim().is_empty() => format!("{what}; td-jail said: {}", text.trim()),
        _ => what,
    };
    let read = read(&mut ours, deadline);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if read.is_ok() && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let answer = read.map_err(said)?;
    let answered = repo::read_answer(&answer);
    match status {
        Some(status) if status.success() => answered,
        Some(status) => Err(said(match answered {
            Err(why) => why,
            Ok(_) => format!("td-jail ended with {status}"),
        })),
        None => Err(said(format!("maintenance took more than {time:?}"))),
    }
}

/// td-jail's standard error as it is read: its last `DIAGNOSTIC_KEEP`
/// bytes, and whether it has ended.
#[derive(Default)]
pub struct Tail {
    state: Mutex<(Vec<u8>, bool)>,
    ended: Condvar,
}

impl Tail {
    /// Reads `input` to its end, keeping its tail.
    fn keep(&self, input: &mut impl Read) {
        let mut buffer = [0u8; 1024];
        loop {
            let read = match input.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let Ok(mut state) = self.state.lock() else {
                break;
            };
            let bytes = &mut state.0;
            bytes.extend_from_slice(buffer.get(..read).unwrap_or_default());
            let over = bytes.len().saturating_sub(DIAGNOSTIC_KEEP);
            bytes.drain(..over);
        }
        self.end();
    }

    fn end(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.1 = true;
        }
        self.ended.notify_all();
    }

    /// The tail as text once it has ended, or as it stands after `wait`;
    /// none when there is none. Decoded whole, so a character split
    /// between reads survives; one the bound cut into is dropped.
    pub fn text(&self, wait: Duration) -> Option<String> {
        let state = self.state.lock().ok()?;
        let (state, _) = self
            .ended
            .wait_timeout_while(state, wait, |state| !state.1)
            .ok()?;
        let bytes = &state.0;
        let start = bytes
            .iter()
            .position(|byte| byte & 0xC0 != 0x80)
            .unwrap_or(bytes.len());
        let text = String::from_utf8_lossy(bytes.get(start..).unwrap_or_default());
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_string())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// A workspace runtime replaces `/usr`, `/lib` and `/lib64`, each
    /// whole, and nothing that merely shares a prefix.
    #[test]
    fn a_workspace_runtime_replaces_three_trees_by_component() {
        for path in [
            "/usr",
            "/usr/bin",
            "/lib",
            "/lib64/ld.so",
            "/lib/x",
            "//usr/lib",
            "/./lib64",
        ] {
            assert!(in_workspace_runtime_tree(path.as_ref()), "{path}");
        }
        for path in [
            "usr/bin",
            "/usrx/bin",
            "/lib32",
            "/libx32",
            "/bin",
            "/td/store/usr",
            "/",
        ] {
            assert!(!in_workspace_runtime_tree(path.as_ref()), "{path}");
        }
    }

    #[test]
    fn host_arguments_charge_the_callers_allowance() -> io::Result<()> {
        let policy = Policy {
            directory: Some("/src".into()),
            read: vec!["/read".into()],
            ..Default::default()
        };
        for attempts in 0..32 {
            match host_arguments(&td_alloc::Alloc::new(attempts), &policy, true) {
                Ok(words) => {
                    assert!(attempts > 0);
                    assert_eq!(
                        words,
                        [
                            "tool-host",
                            "--txt",
                            "/opt/workspace/bin/td-txt",
                            "--proxy",
                            "--directory",
                            "/src",
                            "--root",
                            "/read"
                        ]
                    );
                    return Ok(());
                }
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::OutOfMemory),
            }
        }
        Err(io::Error::other("host arguments did not fit"))
    }

    #[test]
    fn root_maintenance_validates_deadline_and_arguments_before_launch() {
        let policy = Policy::default();
        let account = crate::workspace_slot::Account::test_review(Path::new("/unused"));
        let task = Task::Survey {
            git: "/bin/git".into(),
            repository: "/repo".into(),
            id: "id".into(),
            checkout: "/work".into(),
            bases: Vec::new(),
        };
        {
            let mut read = |_: &mut UnixStream, _: Instant| -> Result<Vec<u8>, String> {
                Err("unexpected connection".into())
            };
            let denied = root_maintenance(
                &td_alloc::Alloc::new(0),
                &account,
                &policy,
                &task,
                Duration::from_secs(1),
                &mut read,
            )
            .unwrap_err();
            assert!(denied.is_empty());
            let invalid = root_maintenance(
                &td_alloc::Alloc::new(4),
                &account,
                &policy,
                &task,
                Duration::MAX,
                &mut read,
            )
            .unwrap_err();
            assert_eq!(invalid, "invalid maintenance deadline");
        }
    }

    #[test]
    fn path_aliases_preserve_first_matches_without_importing_private_tools() {
        let owned = td_fs::TempDir::new("td-path-aliases").unwrap();
        let root = fs::canonicalize(owned.path()).unwrap();
        let system = root.join("system");
        let local = root.join("local");
        let earlier = root.join("earlier");
        for dir in [&system, &local, &earlier] {
            fs::create_dir(dir).unwrap();
        }
        let executable = |path: &Path| {
            fs::write(path, b"#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        };
        executable(&system.join("driver"));
        executable(&earlier.join("shadowed"));
        executable(&local.join("private-script"));
        std::os::unix::fs::symlink(system.join("driver"), local.join("cc")).unwrap();
        std::os::unix::fs::symlink(system.join("driver"), local.join("shadowed")).unwrap();
        std::os::unix::fs::symlink(local.join("private-script"), local.join("outside")).unwrap();
        std::os::unix::fs::symlink(system.join("missing"), local.join("broken")).unwrap();
        let path = std::env::join_paths([&earlier, &local, &system]).unwrap();
        let aliases = crate::host_path::aliases(Some(&path), |path| path.starts_with(&system));
        assert_eq!(
            aliases,
            vec![crate::host_path::Alias {
                name: "cc".into(),
                source: system.join("driver")
            }]
        );
        let policy = Policy {
            home: root.join("home"),
            ..Policy::default()
        };
        let text = spec_text_with_aliases(&programs(), &policy, &[], &aliases).unwrap();
        assert!(text.contains(&format!(
            "program=/w/target/td-txt\nalias=cc {}\nhome=",
            system.join("driver").display()
        )));
        for name in ["", ".", "..", "../cc", "a b", "a:b", "a\ncc"] {
            assert!(!crate::host_path::valid_name(name));
        }
    }

    #[test]
    fn alias_limits_do_not_disable_workspace_launches() {
        let owned = td_fs::TempDir::new("td-path-alias-limits").unwrap();
        let root = fs::canonicalize(owned.path()).unwrap();
        let system = root.join("system");
        let local = root.join("local");
        fs::create_dir(&system).unwrap();
        fs::create_dir(&local).unwrap();
        let source = system.join("driver");
        fs::write(&source, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
        for n in 0..=crate::host_path::MAX_ALIASES {
            std::os::unix::fs::symlink(&source, local.join(format!("alias{n}"))).unwrap();
        }
        let path = std::env::join_paths([&local, &system]).unwrap();
        let aliases = crate::host_path::aliases(Some(&path), |path| path.starts_with(&system));
        assert_eq!(aliases.len(), crate::host_path::MAX_ALIASES);
        let long_path = std::env::join_paths(std::iter::repeat_n(&local, 65)).unwrap();
        assert!(
            crate::host_path::aliases(Some(&long_path), |path| path.starts_with(&system))
                .is_empty()
        );
    }

    fn programs() -> Programs {
        Programs {
            jail: "/w/target/td-jail".into(),
            agent: "/w/target/td-agent".into(),
            txt: "/w/target/td-txt".into(),
        }
    }

    #[test]
    fn the_spec_is_td_jails_ordered_keyfile() {
        let policy = Policy {
            account: None,
            development: false,
            scratch: Vec::new(),
            home: "/s/jail/a/home".into(),
            worktrees: vec!["/w/a".into(), "/w/b".into()],
            checkouts: vec!["/t/r".into()],
            repositories: vec!["/ws/r.git".into()],
            objects: vec!["/store/r.git/objects".into()],
            directory: None,
            read: vec!["/d".into()],
            write: vec!["/e".into()],
            runtime: None,
            sandbox: None,
        };
        assert_eq!(
            spec_text(&programs(), &policy, &["/gnu/store/x-profile/bin".into()]).unwrap(),
            "format=1\nentry=/w/target/td-agent\nprogram=/w/target/td-txt\n\
             path=/gnu/store/x-profile/bin\nhome=/s/jail/a/home\nworktree=/w/a\nworktree=/w/b\ncheckout=/t/r\n\
             repository=/ws/r.git\nread=/store/r.git/objects\nread=/d\nwrite=/e\n"
        );
        // Neither a repository nor the store is the tool host's to act in.
        assert_eq!(
            policy.roots(),
            [
                PathBuf::from("/w/a"),
                "/w/b".into(),
                "/t/r".into(),
                "/d".into(),
                "/e".into()
            ]
        );
        for bad in ["relative", "/a\nworktree=/", "/a\rb"] {
            let policy = Policy {
                home: "/h".into(),
                worktrees: vec![bad.into()],
                ..Policy::default()
            };
            assert!(spec_text(&programs(), &policy, &[]).is_err(), "{bad:?}");
        }
    }

    /// A runtime is the line td-jail takes after the profile and before
    /// the entry, and with one nothing in `/usr`, `/lib` or `/lib64`,
    /// which it replaces, is named as a path directory or alias source
    /// (DESIGN.md §8, Runtime).
    #[test]
    fn a_runtime_is_named_where_td_jail_reads_it_and_its_trees_are_not() {
        let policy = Policy {
            account: None,
            development: true,
            home: "/s/jail/a/home".into(),
            worktrees: vec!["/w/a".into()],
            runtime: Some("freedesktop-sdk-25-08".into()),
            sandbox: None,
            ..Policy::default()
        };
        let path: Vec<PathBuf> = ["/td/store/x-git/bin", "/usr/bin", "/lib64/x", "/usrx/bin"]
            .iter()
            .map(PathBuf::from)
            .collect();
        let alias = |name: &str, source: &str| crate::host_path::Alias {
            name: name.into(),
            source: source.into(),
        };
        let aliases = [
            alias("cc", "/td/store/x-td-link/bin/td-link"),
            alias("gcc", "/usr/bin/gcc"),
            alias("ld", "/lib/ld"),
        ];
        assert_eq!(
            spec_text_with_aliases(&programs(), &policy, &path, &aliases).unwrap(),
            "format=1\nprofile=development\nruntime=freedesktop-sdk-25-08\n\
             entry=/w/target/td-agent\nprogram=/w/target/td-txt\n\
             alias=cc /td/store/x-td-link/bin/td-link\n\
             path=/td/store/x-git/bin\npath=/usrx/bin\nhome=/s/jail/a/home\nworktree=/w/a\n"
        );
        // Native, the same trees are named as they were.
        let native = Policy {
            runtime: None,
            sandbox: None,
            ..policy.clone()
        };
        let text = spec_text_with_aliases(&programs(), &native, &path, &aliases).unwrap();
        assert!(
            text.starts_with("format=1\nprofile=development\nentry="),
            "{text}"
        );
        assert!(
            text.contains("alias=gcc /usr/bin/gcc\nalias=ld /lib/ld\n"),
            "{text}"
        );
        assert!(text.contains("path=/usr/bin\npath=/lib64/x\n"), "{text}");
        // An isolated instance would carry it first; td-agent gives one
        // none, but td-jail takes it there.
        let isolated = Policy {
            development: false,
            ..policy.clone()
        };
        assert!(spec_text(&programs(), &isolated, &[])
            .unwrap()
            .starts_with("format=1\nruntime=freedesktop-sdk-25-08\nentry="));
        // A name that is no td name never reaches a line.
        for bad in ["", "Sdk", "a\nentry=/x", "../x", &"a".repeat(65)] {
            let policy = Policy {
                runtime: Some(bad.to_string()),
                sandbox: None,
                ..policy.clone()
            };
            assert!(spec_text(&programs(), &policy, &[]).is_err(), "{bad:?}");
        }
        // Nor does an unconfined workspace run one.
        let unjailed = Unjailed {
            agent: "/bin/true".into(),
            txt: None,
        };
        let refused = launch_unjailed(&unjailed, &policy).err().unwrap();
        assert_eq!(refused, unconfined_runtime("freedesktop-sdk-25-08"));
    }

    #[test]
    fn the_path_named_is_the_hosts_as_it_resolves_into_a_bound_tree() {
        let scratch = td_fs::TempDir::new("system-path").unwrap();
        let link = scratch.join("profile-bin");
        std::os::unix::fs::symlink("/bin", &link).unwrap();
        let file = scratch.join("file");
        fs::write(&file, "").unwrap();
        let path = std::env::join_paths([
            link.as_path(),
            scratch.path(),
            Path::new("/bin"),
            Path::new("bin"),
            Path::new("/bin/no-such-directory-here"),
            file.as_path(),
        ])
        .unwrap();
        // The link as it resolves, once; a directory outside the bound
        // trees, a relative one, one missing and a file left out.
        assert_eq!(
            system_path(Some(&path)),
            [fs::canonicalize("/bin").unwrap()]
        );
        assert!(system_path(None).is_empty());
        let many = std::env::join_paths(
            std::iter::repeat_n(link.as_path(), 2).chain(std::iter::once(Path::new("/bin"))),
        )
        .unwrap();
        assert_eq!(system_path(Some(&many)).len(), 1);
    }

    #[test]
    fn the_programs_are_named_inside_by_file_name() {
        assert_eq!(
            Programs::inside(Path::new("/w/target/td-txt")).unwrap(),
            Path::new("/opt/workspace/bin/td-txt")
        );
        let file = std::env::current_exe().unwrap();
        assert!(Programs::new(file.clone(), file.clone(), file.clone()).is_err());
        assert!(Programs::new("relative".into(), file.clone(), "/x".into()).is_err());
        let dir = std::env::temp_dir().join(format!(
            "td-agent-jail-programs-{}-{}",
            std::process::id(),
            crate::store::random_hex(4).unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let jail = dir.join("td-jail");
        let txt = dir.join("td-txt");
        fs::copy(&file, &jail).unwrap();
        fs::copy(&file, &txt).unwrap();
        assert!(Programs::new(jail.clone(), file.clone(), txt.clone()).is_ok());
        // Named otherwise, td-jail would take its argv[0] as an application.
        let renamed = dir.join("td-jail2");
        fs::copy(&file, &renamed).unwrap();
        let refused = Programs::new(renamed.clone(), file.clone(), txt.clone()).unwrap_err();
        assert!(refused.contains("not named td-jail"), "{refused}");
        // A link named td-jail is taken as what it names.
        let link = dir.join("link/td-jail");
        fs::create_dir_all(dir.join("link")).unwrap();
        std::os::unix::fs::symlink(&renamed, &link).unwrap();
        assert!(Programs::new(link, file.clone(), txt.clone()).is_err());
        let through = dir.join("through");
        std::os::unix::fs::symlink(&dir, &through).unwrap();
        assert_eq!(
            Programs::new(through.join("td-jail"), file.clone(), txt.clone())
                .unwrap()
                .jail,
            jail
        );
        fs::set_permissions(&txt, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Programs::new(jail, file, txt).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_spec_is_private_and_fresh() {
        let dir = std::env::temp_dir().join(format!(
            "td-agent-jail-spec-{}-{}",
            std::process::id(),
            crate::store::random_hex(4).unwrap()
        ));
        let one = write_spec(&dir, "format=1\n").unwrap();
        let two = write_spec(&dir, "format=1\n").unwrap();
        assert_ne!(one, two);
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(&one).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::read_to_string(&one).unwrap(), "format=1\n");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_diagnostic_keeps_its_tail() {
        // A character across a read boundary, and one the bound cuts.
        let text = format!(
            "{}é{}é{}",
            "a".repeat(1023),
            "b".repeat(2000),
            "c".repeat(DIAGNOSTIC_KEEP - 1)
        );
        let tail = Tail::default();
        tail.keep(&mut text.as_bytes());
        let kept = tail.text(Duration::ZERO).unwrap();
        assert!(kept.len() < DIAGNOSTIC_KEEP);
        assert!(!kept.contains('\u{FFFD}'), "{kept}");
        assert_eq!(kept, "c".repeat(DIAGNOSTIC_KEEP - 1));
        let whole = Tail::default();
        whole.keep(&mut format!("{}é{}", "a".repeat(1023), "b".repeat(10)).as_bytes());
        assert!(whole.text(Duration::ZERO).unwrap().contains("aéb"));
        // An unended tail is read as it stands once the wait is over.
        let open = Tail::default();
        assert_eq!(open.text(Duration::from_millis(10)), None);
    }
}
