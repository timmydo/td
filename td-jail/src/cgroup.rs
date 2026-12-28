//! Per-instance cgroup-v2 enforcement below td-svc's delegated subtree.

use crate::authority::{self, ResolvedResourceLimits, CGROUP_ROOT};
use crate::transition::STAGE2_APPLICATION_FILTER_ARG;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DELEGATE_COMPONENT: &str = "td-user-1000";
// A ledger account's delegation is the ledger's one spelling, by its range
// (td-authd/DESIGN.md, "Workload account ledger"): `td-app-UID` for an
// application, `td-workload-UID` for a sandbox or workspace.
use crate::workload_accounts::{
    delegation, APPLICATION_DELEGATION_PREFIX, WORKLOAD_DELEGATION_PREFIX,
};

struct Delegation<'a> {
    uid: u32,
    component: &'a str,
}

// Either ledger prefix and the ten decimal digits of a u32 fit.
const COMPONENT_BYTES: usize = 32;

impl<'a> Delegation<'a> {
    fn for_uid(uid: u32, scratch: &'a mut [u8; COMPONENT_BYTES]) -> io::Result<Self> {
        let component = if uid == 1000 {
            DELEGATE_COMPONENT
        } else {
            let name = delegation(uid).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "identity has no configured cgroup delegation",
                )
            })?;
            crate::allocation::format_into(scratch, format_args!("{name}"))
                .map_err(|_| io::ErrorKind::InvalidData)?
        };
        Ok(Self { uid, component })
    }

    fn root(&self) -> PathBuf {
        Path::new(CGROUP_ROOT).with_file_name(self.component)
    }

    fn membership(&self, instance: &str) -> io::Result<String> {
        validate_instance_name(instance)?;
        Ok(format!("/{}/{instance}", self.component))
    }

    fn parse_membership(membership: &'a str) -> io::Result<(Self, &'a str)> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "application cgroup membership is outside the delegated subtree",
            )
        };
        let (component, instance) = membership
            .strip_prefix('/')
            .and_then(|rest| rest.split_once('/'))
            .ok_or_else(invalid)?;
        let uid = if component == DELEGATE_COMPONENT {
            1000
        } else {
            component
                .strip_prefix(APPLICATION_DELEGATION_PREFIX)
                .or_else(|| component.strip_prefix(WORKLOAD_DELEGATION_PREFIX))
                .ok_or_else(invalid)?
                .parse::<u32>()
                .map_err(|_| invalid())?
        };
        if Delegation::for_uid(uid, &mut [0; COMPONENT_BYTES])?.component != component {
            return Err(invalid());
        }
        if instance.contains('/') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "application cgroup membership is not one direct child",
            ));
        }
        validate_instance_name(instance)?;
        Ok((Self { uid, component }, instance))
    }

    fn require_uid(&self, uid: u32) -> io::Result<()> {
        if self.uid != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "application cgroup belongs to a different external identity",
            ));
        }
        Ok(())
    }
}
const MAX_CONTROL_BYTES: u64 = 4096;
const MAX_ACTIVE_SCAN: usize = 256;
const MAX_PROCESS_TOKEN_BYTES: usize = 64;
const MAX_PROCESS_CMDLINE_BYTES: u64 = 64 * 1024;
const MAX_PROCESS_STATUS_BYTES: u64 = 64 * 1024;
const MAX_FIREFOX_CHILDREN: usize = 256;
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);
/// `ESRCH`. Named because `std` gives it no `ErrorKind`, so the only way to
/// recognise it is the raw number.
const ESRCH: i32 = 3;
/// What a file of a removed leaf answers when it was opened before.
const ENODEV: i32 = 19;
const CLEANUP_POLL: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct MemoryEvents {
    pub(crate) high: u64,
    pub(crate) max: u64,
    pub(crate) oom: u64,
    pub(crate) oom_kill: u64,
    pub(crate) oom_group_kill: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CpuStat {
    pub(crate) periods: u64,
    pub(crate) throttled: u64,
    pub(crate) throttled_usec: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Report {
    pub(crate) events: MemoryEvents,
    pub(crate) peak: u64,
    pub(crate) cpu: CpuStat,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ProcessSandbox {
    pub(crate) namespace_pid: u32,
    pub(crate) no_new_privileges: u32,
    pub(crate) seccomp: u32,
    pub(crate) filters: u32,
}

impl Report {
    /// Why the kernel ended the application, for the person reading its log:
    /// it reached `limit`, its memory-max.
    pub(crate) fn ended_by_memory(self, limit: u64) -> Option<String> {
        (self.events.oom_group_kill > 0 || self.events.oom_kill > 0).then(|| {
            format!(
                "the application was ended because it used all the memory it may, {} MiB; \
                 keep fewer windows, tabs or documents open in it",
                limit >> 20
            )
        })
    }

    pub(crate) fn diagnostic(self) -> String {
        format!(
            "memory.events high={} max={} oom={} oom_kill={} oom_group_kill={}; memory.peak={}; cpu.stat nr_periods={} nr_throttled={} throttled_usec={}",
            self.events.high,
            self.events.max,
            self.events.oom,
            self.events.oom_kill,
            self.events.oom_group_kill,
            self.peak,
            self.cpu.periods,
            self.cpu.throttled,
            self.cpu.throttled_usec,
        )
    }
}

pub(crate) struct Instance {
    directory: PathBuf,
    membership: String,
    remove_on_drop: bool,
    /// Held when stage 1 leaves the host's root before the report is due.
    report: Option<ReportFiles>,
}

impl Instance {
    pub(crate) fn create(
        instance: &str,
        limits: ResolvedResourceLimits,
        uid: u32,
        gid: u32,
    ) -> io::Result<Self> {
        validate_instance_name(instance)?;
        let root = Delegation::for_uid(uid, &mut [0; COMPONENT_BYTES])?.root();
        require_delegation(&root, uid, gid)?;
        let directory = root.join(instance);
        fs::create_dir(&directory).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("create application cgroup {}: {error}", directory.display()),
            )
        })?;
        let mut cgroup = Self {
            directory,
            membership: membership_for_instance(instance, uid)?,
            remove_on_drop: true,
            report: None,
        };
        if let Err(error) = configure(&cgroup.directory, limits) {
            let cleanup = cgroup.remove();
            return match cleanup {
                Ok(()) => Err(error),
                Err(cleanup) => Err(io::Error::other(format!(
                    "{error}; remove refused application cgroup: {cleanup}"
                ))),
            };
        }
        Ok(cgroup)
    }

    pub(crate) fn membership(&self) -> &str {
        &self.membership
    }

    pub(crate) fn attach(&self, pid: u32) -> io::Result<()> {
        let expected = pid.to_string();
        write_control(&self.directory.join("cgroup.procs"), &expected)?;
        let members = read_control(&self.directory.join("cgroup.procs"))?;
        if members != expected {
            return Err(io::Error::other(format!(
                "application cgroup membership readback is {members:?}, expected only PID {pid}"
            )));
        }
        let proc_path = format!("/proc/{pid}/cgroup");
        let actual = read_bounded(Path::new(&proc_path))?;
        require_membership_text(&actual, &self.membership).map_err(|error| {
            io::Error::other(format!("stage-2 cgroup membership at {proc_path}: {error}"))
        })
    }

    /// Opens the report's files now, for a caller that will not see the
    /// cgroup filesystem when the report is due.
    pub(crate) fn hold_report(&mut self) -> io::Result<()> {
        self.report = Some(ReportFiles::open(&self.directory)?);
        Ok(())
    }

    pub(crate) fn report_and_release(mut self) -> io::Result<Option<Report>> {
        // A short-lived application can exit and be reaped, and its leaf
        // removed by the independent cleanup, before this read runs. The
        // report is observability, discarded when the launch succeeded and
        // only enriching the error when it failed, so a leaf already gone is
        // not itself a failure -- `None`, the same answer the rest of this
        // module gives a leaf that vanished mid-read. A live probe reads the
        // leaf directly and still requires it; this is the post-exit path.
        let report = match self
            .report
            .as_ref()
            .map_or_else(|| report(&self.directory), ReportFiles::read)
        {
            Ok(report) => Some(report),
            Err(error) if leaf_is_gone(&error) => None,
            Err(error) => {
                self.remove_on_drop = false;
                return Err(io::Error::new(
                    error.kind(),
                    format!("read application cgroup diagnostics: {error}"),
                ));
            }
        };
        self.remove_on_drop = false;
        Ok(report)
    }

    fn remove(&mut self) -> io::Result<()> {
        if !self.remove_on_drop {
            return Ok(());
        }
        fs::remove_dir(&self.directory)?;
        self.remove_on_drop = false;
        Ok(())
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if self.remove_on_drop {
            let _ = fs::remove_dir(&self.directory);
        }
    }
}

pub(crate) fn require_current_membership(expected: &str) -> io::Result<()> {
    validate_membership(expected)?;
    let actual = read_bounded(Path::new("/proc/self/cgroup"))?;
    require_membership_text(&actual, expected)
}

pub(crate) fn require_process_membership(pid: u32, expected: &str) -> io::Result<()> {
    if pid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a cgroup membership probe requires a positive pid",
        ));
    }
    validate_membership(expected)?;
    let path = PathBuf::from(format!("/proc/{pid}/cgroup"));
    let actual = read_bounded(&path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("read cgroup membership for process {pid}: {error}"),
        )
    })?;
    require_membership_text(&actual, expected).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("process {pid} cgroup membership: {error}"),
        )
    })
}

pub(crate) fn validate_expected_membership(expected: &str) -> io::Result<()> {
    validate_membership(expected)
}

pub(crate) fn membership_for_instance(instance: &str, uid: u32) -> io::Result<String> {
    Delegation::for_uid(uid, &mut [0; COMPONENT_BYTES])?.membership(instance)
}

pub(crate) fn validate_instance_for_application(
    instance: &str,
    application: &str,
) -> io::Result<()> {
    validate_instance_name(instance)?;
    authority::validate_application_name(application)?;
    if !instance_belongs_to(instance, application) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("application cgroup instance {instance:?} does not belong to {application:?}"),
        ));
    }
    Ok(())
}

pub(crate) fn wait_until_removed(expected: &str, timeout: Duration) -> io::Result<()> {
    let (delegation, instance) = Delegation::parse_membership(expected)?;
    let directory = delegation.root().join(instance);
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| io::Error::other("cgroup removal deadline overflow"))?;
    loop {
        match fs::symlink_metadata(&directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!(
                        "observe application cgroup removal {}: {error}",
                        directory.display()
                    ),
                ));
            }
            Ok(_) if Instant::now() >= deadline => {
                return Err(io::Error::other(format!(
                    "application cgroup {} remained after its removal deadline",
                    directory.display()
                )));
            }
            Ok(_) => std::thread::sleep(CLEANUP_POLL),
        }
    }
}

fn owned_membership(expected: &str, uid: u32) -> io::Result<(Delegation<'_>, &str)> {
    let (delegation, instance) = Delegation::parse_membership(expected)?;
    delegation.require_uid(uid)?;
    Ok((delegation, instance))
}

pub(crate) fn remove_abandoned(expected: &str, uid: u32, gid: u32) -> io::Result<()> {
    let (delegation, instance) = owned_membership(expected, uid)?;
    let root = delegation.root();
    match fs::symlink_metadata(&root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    let directory = root.join(instance);
    match fs::symlink_metadata(&directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
        Ok(metadata) if !metadata.file_type().is_dir() => {
            return Err(io::Error::other(format!(
                "abandoned application cgroup {} is not a directory",
                directory.display()
            )));
        }
        Ok(_) => {}
    }
    require_delegation(&root, uid, gid)?;
    if let Err(error) = wait_until_empty(&directory) {
        if error.kind() == io::ErrorKind::NotFound {
            return Ok(());
        }
        return Err(error);
    }
    match fs::remove_dir(&directory) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!(
                "remove abandoned application cgroup {}: {error}",
                directory.display()
            ),
        )),
    }
}

pub(crate) fn probe_active(
    application: &str,
    limits: ResolvedResourceLimits,
    uid: u32,
    gid: u32,
) -> io::Result<String> {
    let (instance, _, report) = active_instance(application, limits, uid, gid)?;
    // The limits resolved for this probe and read back against the leaf.
    // A scaled policy resolves against MemTotal now, so a leaf launched
    // before memory hotplug or a balloon changed it reads as a mismatch.
    Ok(format!(
        "TD-JAIL-RESOURCE-CAPS-OK instance={instance} memory.high={} memory.max={} {}",
        limits.memory_high_bytes,
        limits.memory_max_bytes,
        report.diagnostic()
    ))
}

fn active_instance(
    application: &str,
    limits: ResolvedResourceLimits,
    uid: u32,
    gid: u32,
) -> io::Result<(String, PathBuf, Report)> {
    authority::validate_application_name(application)?;
    let root = Delegation::for_uid(uid, &mut [0; COMPONENT_BYTES])?.root();
    require_delegation(&root, uid, gid)?;
    let entries = fs::read_dir(&root)?;
    let mut active: Option<(String, PathBuf, Report)> = None;
    let mut seen = 0usize;
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        seen = seen.saturating_add(1);
        if seen > MAX_ACTIVE_SCAN {
            return Err(io::Error::other(format!(
                "delegated cgroup contains more than {MAX_ACTIVE_SCAN} child cgroups"
            )));
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !instance_belongs_to(&name, application) {
            continue;
        }
        let directory = entry.path();
        if !event_value(&directory.join("cgroup.events"), "populated")? {
            continue;
        }
        require_configuration(&directory, limits)?;
        if read_control(&directory.join("cgroup.procs"))?.is_empty() {
            return Err(io::Error::other(format!(
                "populated application cgroup {name:?} has no process-group leaders"
            )));
        }
        let candidate = (name, directory.clone(), report(&directory)?);
        if active.replace(candidate).is_some() {
            return Err(io::Error::other(format!(
                "more than one active cgroup exists for application {application:?}"
            )));
        }
    }
    let Some(active) = active else {
        return Err(io::Error::other(format!(
            "no active cgroup exists for application {application:?}"
        )));
    };
    Ok(active)
}

pub(crate) fn valid_process_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_PROCESS_TOKEN_BYTES
        && token.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b':' | b'-')
        })
}

/// A token names a process one of two ways, told apart by its first byte.
/// One that begins with `-` is a flag and names a process by an exact argv
/// word after argv[0]; any other is a program and names a process by the
/// final path component of argv[0], which for a td-jail launch is the entry
/// path (`/app/bin/td-mail` runs as `td-mail`). Neither reads the other's
/// field, so a wrapper carrying the program's name as an argument is not
/// the program, a path component such as `bin` names nothing, and a word
/// matches only whole.
fn command_has_token(command: &[u8], token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let token = token.as_bytes();
    let mut arguments = command.split(|byte| *byte == 0);
    let program = arguments.next().unwrap_or_default();
    if token.starts_with(b"-") {
        return arguments.any(|argument| argument == token);
    }
    let program_name = program
        .rsplit(|byte| *byte == b'/')
        .next()
        .unwrap_or_default();
    program_name == token
}

fn read_process_command(path: &Path) -> Option<Vec<u8>> {
    let mut command = Vec::new();
    if fs::File::open(path)
        .and_then(|file| {
            file.take(MAX_PROCESS_CMDLINE_BYTES.saturating_add(1))
                .read_to_end(&mut command)
        })
        .is_err()
        || command.len() as u64 > MAX_PROCESS_CMDLINE_BYTES
    {
        return None;
    }
    Some(command)
}

fn process_token_evidence(instance: &str, token: &str, pid: u32, starttime: u64) -> String {
    format!(
        "TD-JAIL-PROCESS-TOKEN-OK instance={instance} token={token} pid={pid} \
         starttime={starttime}"
    )
}

fn revalidated_process_starttime(path: &Path, initial: u64) -> Option<u64> {
    let observed = read_process_stat(path)
        .and_then(|stat| process_starttime(&stat))
        .ok()?;
    (observed == initial).then_some(observed)
}

/// The namespace-init td-jail stage is in the instance's cgroup under the
/// same sandbox, runs as `td-jail`, and carries the entry path after
/// `--launch`; a namespace PID above 1 is what every token requires of the
/// process that answers for it, so that stage answers for none.
fn token_process_sandbox(command: &[u8], token: &str, status: &str) -> Option<ProcessSandbox> {
    if !command_has_token(command, token) {
        return None;
    }
    let sandbox = sandbox_status(status).ok()?;
    (sandbox.no_new_privileges == 1
        && sandbox.seccomp == 2
        && sandbox.filters > 0
        && sandbox.namespace_pid > 1)
        .then_some(sandbox)
}

pub(crate) fn probe_process_token(
    application: &str,
    token: &str,
    limits: ResolvedResourceLimits,
    uid: u32,
    gid: u32,
) -> io::Result<String> {
    if !valid_process_token(token) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "process token must be 1..=64 restricted ASCII bytes",
        ));
    }
    let (instance, found) = find_member(application, limits, uid, gid, |command, status| {
        token_process_sandbox(command, token, status).is_some()
    })?;
    match found {
        Some((pid, starttime)) => Ok(process_token_evidence(&instance, token, pid, starttime)),
        None => Err(io::Error::other(format!(
            "no process in active application cgroup {instance:?} runs as or has argument {token:?}"
        ))),
    }
}

/// Whether this is the instance's namespace-init stage, under its sandbox,
/// told to install `filter`. The first such argument is the launch's own: an
/// application's arguments come after it.
fn stage2_holds_filter(command: &[u8], filter: &str, status: &str) -> bool {
    let mut arguments = command.split(|byte| *byte == 0);
    if !arguments.any(|argument| argument == STAGE2_APPLICATION_FILTER_ARG.as_bytes())
        || arguments.next() != Some(filter.as_bytes())
    {
        return false;
    }
    sandbox_status(status).is_ok_and(|sandbox| {
        sandbox.no_new_privileges == 1
            && sandbox.seccomp == 2
            && sandbox.filters > 0
            && sandbox.namespace_pid == 1
    })
}

/// Which program a running instance's stage 2 was told to install. An
/// application that fell back to the standard program runs as well as ever, so
/// nothing else on a booted system would notice.
pub(crate) fn probe_application_filter(
    application: &str,
    filter: &str,
    limits: ResolvedResourceLimits,
    uid: u32,
    gid: u32,
) -> io::Result<String> {
    let (instance, found) = find_member(application, limits, uid, gid, |command, status| {
        stage2_holds_filter(command, filter, status)
    })?;
    match found {
        Some((pid, starttime)) => Ok(format!(
            "TD-JAIL-APPLICATION-FILTER-OK instance={instance} filter={filter} pid={pid} \
             starttime={starttime}"
        )),
        None => Err(io::Error::other(format!(
            "no stage 2 in active application cgroup {instance:?} holds filter {filter:?}"
        ))),
    }
}

/// The first process of the application's active instance that `accepts` its
/// command line and status, confirmed a member and the same process afterward.
fn find_member(
    application: &str,
    limits: ResolvedResourceLimits,
    uid: u32,
    gid: u32,
    accepts: impl Fn(&[u8], &str) -> bool,
) -> io::Result<(String, Option<(u32, u64)>)> {
    let (instance, directory, _) = active_instance(application, limits, uid, gid)?;
    let membership = membership_for_instance(&instance, uid)?;
    let processes = read_control(&directory.join("cgroup.procs"))?;
    for line in processes.lines() {
        let pid = line.parse::<u32>().map_err(|error| {
            io::Error::other(format!(
                "application cgroup {instance:?} has invalid process id {line:?}: {error}"
            ))
        })?;
        let proc_directory = PathBuf::from(format!("/proc/{pid}"));
        let stat_path = proc_directory.join("stat");
        let Ok(starttime) = read_process_stat(&stat_path).and_then(|stat| process_starttime(&stat))
        else {
            continue;
        };
        let Some(command) = read_process_command(&proc_directory.join("cmdline")) else {
            continue;
        };
        let Ok(status) = read_bounded(&proc_directory.join("status")) else {
            continue;
        };
        if !accepts(&command, &status) {
            continue;
        }
        let membership_path = format!("/proc/{pid}/cgroup");
        let Ok(observed) = read_bounded(Path::new(&membership_path)) else {
            continue;
        };
        if require_membership_text(&observed, &membership).is_err() {
            continue;
        }
        if revalidated_process_starttime(&stat_path, starttime).is_none() {
            continue;
        }
        return Ok((instance, Some((pid, starttime))));
    }
    Ok((instance, None))
}

pub(crate) fn process_sandboxes(
    application: &str,
    namespace_pids: &[u32],
    limits: ResolvedResourceLimits,
    uid: u32,
    gid: u32,
) -> io::Result<Vec<ProcessSandbox>> {
    if namespace_pids.is_empty()
        || namespace_pids.len() > MAX_FIREFOX_CHILDREN
        || namespace_pids
            .iter()
            .any(|pid| *pid == 0 || namespace_pids.iter().filter(|seen| *seen == pid).count() != 1)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Firefox namespace PID set is empty, repeated, or over limit",
        ));
    }
    let (instance, directory, _) = active_instance(application, limits, uid, gid)?;
    let membership = membership_for_instance(&instance, uid)?;
    let processes = read_control(&directory.join("cgroup.procs"))?;
    let mut sandboxes = Vec::new();
    for line in processes.lines() {
        let host_pid = line.parse::<u32>().map_err(|error| {
            io::Error::other(format!(
                "application cgroup {instance:?} has invalid process id {line:?}: {error}"
            ))
        })?;
        let proc_directory = PathBuf::from(format!("/proc/{host_pid}"));
        let status_path = proc_directory.join("status");
        let stat_path = proc_directory.join("stat");
        let Ok(starttime) = read_process_stat(&stat_path).and_then(|stat| process_starttime(&stat))
        else {
            continue;
        };
        let Ok(status) = read_process_status(&status_path) else {
            continue;
        };
        let Ok(initial) = sandbox_status(&status) else {
            continue;
        };
        let namespace_pid = initial.namespace_pid;
        if !namespace_pids.contains(&namespace_pid) {
            continue;
        }
        let membership_path = format!("/proc/{host_pid}/cgroup");
        let Ok(observed) = read_bounded(Path::new(&membership_path)) else {
            continue;
        };
        if require_membership_text(&observed, &membership).is_err() {
            continue;
        }
        let Ok(revalidated_status) = read_process_status(&status_path) else {
            continue;
        };
        let Ok(revalidated) = sandbox_status(&revalidated_status) else {
            continue;
        };
        let Ok(revalidated_starttime) =
            read_process_stat(&stat_path).and_then(|stat| process_starttime(&stat))
        else {
            continue;
        };
        let Some(revalidated) =
            revalidated_sandbox(initial, revalidated, starttime, revalidated_starttime)
        else {
            continue;
        };
        if sandboxes
            .iter()
            .any(|sandbox: &ProcessSandbox| sandbox.namespace_pid == namespace_pid)
        {
            return Err(io::Error::other(format!(
                "application cgroup {instance:?} repeats Firefox namespace PID {namespace_pid}"
            )));
        }
        sandboxes.push(revalidated);
    }
    if let Some(missing) = namespace_pids.iter().find(|pid| {
        !sandboxes
            .iter()
            .any(|sandbox| sandbox.namespace_pid == **pid)
    }) {
        return Err(io::Error::other(format!(
            "Firefox namespace PID {missing} is not a revalidated process in cgroup {instance:?}"
        )));
    }
    Ok(sandboxes)
}

fn read_process_status(path: &Path) -> io::Result<String> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_PROCESS_STATUS_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PROCESS_STATUS_BYTES {
        return Err(io::Error::other(format!(
            "{} exceeds {MAX_PROCESS_STATUS_BYTES} bytes",
            path.display()
        )));
    }
    String::from_utf8(bytes)
        .map_err(|error| io::Error::other(format!("{} is not UTF-8: {error}", path.display())))
}

fn read_process_stat(path: &Path) -> io::Result<String> {
    read_bounded(path)
}

/// One host process's identity, for a caller that has to tell "this exact
/// process is gone" from "its pid came back as something else".
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HostProcess {
    pub(crate) parent: u32,
    pub(crate) starttime: u64,
    /// `/proc/<pid>/stat`'s state character. `Z` matters to a caller
    /// proving a teardown: a zombie has exited and holds nothing, but its
    /// `/proc` entry stays until someone waits for it, so a reader that
    /// only asked "does this path exist" would call a dead process live.
    pub(crate) state: char,
    /// The pid it answers to in the INNERMOST namespace it belongs to. For a
    /// process outside every nested pid namespace this is its host pid; for
    /// one inside a jail it is the jail's number for it, which is how a
    /// reader in the outer namespace tells the two apart.
    pub(crate) namespace_pid: u32,
}

/// Whether an error from reading a process's `/proc` files means it is gone.
///
/// Two errnos, and the second is the one that catches people out. A path
/// that has already vanished gives `ENOENT`, which `std` maps to
/// `NotFound`. But a task being REAPED between the open and the read gives
/// `ESRCH`, and `std` has no `ErrorKind` for that -- it arrives as
/// `Uncategorized`, indistinguishable by kind from a permission problem or
/// a bad read.
///
/// Getting this wrong is not academic. A caller watching for a teardown
/// polls exactly while tasks are being reaped, so `ESRCH` is not an
/// unlucky edge: it is the single most likely error, and it is the
/// STRONGEST evidence the process is gone. Treating it as "unreadable,
/// therefore fail" makes the proof fail on the very thing it was looking
/// for. `killing_the_waiting_parent_kills_the_detached_application_session`
/// has been seen failing with exactly `No such process (os error 3)` from
/// its own reader for this reason.
fn reads_as_gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(ESRCH)
}

fn leaf_is_gone(error: &io::Error) -> bool {
    reads_as_gone(error) || error.raw_os_error() == Some(ENODEV)
}

/// Read one, or `None` if it is already gone.
///
/// Two files, so the process can exit between them; that is a `None`, not an
/// error. Every other failure is real and propagates, because a caller using
/// this to prove a teardown must not read "unreadable" as "reaped".
pub(crate) fn host_process(pid: u32) -> io::Result<Option<HostProcess>> {
    let stat = match read_process_stat(&PathBuf::from(format!("/proc/{pid}/stat"))) {
        Ok(stat) => stat,
        Err(error) if reads_as_gone(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let status = match read_process_status(&PathBuf::from(format!("/proc/{pid}/status"))) {
        Ok(status) => status,
        Err(error) if reads_as_gone(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(Some(HostProcess {
        parent: process_parent(&stat)?,
        starttime: process_starttime(&stat)?,
        state: process_state(&stat)?,
        namespace_pid: namespace_process_id(&status)?,
    }))
}

/// The parent pid from a `/proc/<pid>/stat`, in the READER's pid namespace.
///
/// Split after the LAST `") "` for the same reason `process_starttime` does:
/// a process chooses its own comm and may put spaces and parentheses in it,
/// so nothing before that terminator can be counted from the left.
fn process_parent(stat: &str) -> io::Result<u32> {
    let fields = stat
        .rsplit_once(") ")
        .map(|(_, fields)| fields)
        .ok_or_else(|| io::Error::other("process stat has no command-field terminator"))?;
    fields
        .split_ascii_whitespace()
        .nth(1)
        .ok_or_else(|| io::Error::other("process stat has no parent pid"))?
        .parse::<u32>()
        .map_err(|error| io::Error::other(format!("process stat has invalid parent pid: {error}")))
}

/// The state character, the first field after the command terminator.
fn process_state(stat: &str) -> io::Result<char> {
    stat.rsplit_once(") ")
        .map(|(_, fields)| fields)
        .ok_or_else(|| io::Error::other("process stat has no command-field terminator"))?
        .split_ascii_whitespace()
        .next()
        .and_then(|field| field.chars().next())
        .ok_or_else(|| io::Error::other("process stat has no state"))
}

fn process_starttime(stat: &str) -> io::Result<u64> {
    let fields = stat
        .rsplit_once(") ")
        .map(|(_, fields)| fields)
        .ok_or_else(|| io::Error::other("process stat has no command-field terminator"))?;
    fields
        .split_ascii_whitespace()
        .nth(19)
        .ok_or_else(|| io::Error::other("process stat has no starttime"))?
        .parse::<u64>()
        .map_err(|error| io::Error::other(format!("process stat has invalid starttime: {error}")))
}

fn sandbox_status(status: &str) -> io::Result<ProcessSandbox> {
    Ok(ProcessSandbox {
        namespace_pid: namespace_process_id(status)?,
        no_new_privileges: decimal_status_field(status, "NoNewPrivs:")?,
        seccomp: decimal_status_field(status, "Seccomp:")?,
        filters: decimal_status_field(status, "Seccomp_filters:")?,
    })
}

fn revalidated_sandbox(
    initial: ProcessSandbox,
    revalidated: ProcessSandbox,
    starttime: u64,
    revalidated_starttime: u64,
) -> Option<ProcessSandbox> {
    (initial.namespace_pid == revalidated.namespace_pid && starttime == revalidated_starttime)
        .then_some(revalidated)
}

fn namespace_process_id(status: &str) -> io::Result<u32> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:"))
        .and_then(|value| value.split_ascii_whitespace().next_back())
        .ok_or_else(|| io::Error::other("process status has no terminal NSpid"))?
        .parse::<u32>()
        .map_err(|error| io::Error::other(format!("process status has invalid NSpid: {error}")))
}

fn decimal_status_field(status: &str, name: &str) -> io::Result<u32> {
    status
        .lines()
        .find_map(|line| line.strip_prefix(name))
        .ok_or_else(|| io::Error::other(format!("process status omitted {name}")))?
        .trim()
        .parse::<u32>()
        .map_err(|error| io::Error::other(format!("process status has invalid {name} {error}")))
}

fn configure(directory: &Path, limits: ResolvedResourceLimits) -> io::Result<()> {
    write_control(
        &directory.join("memory.high"),
        &limits.memory_high_bytes.to_string(),
    )?;
    write_control(
        &directory.join("memory.max"),
        &limits.memory_max_bytes.to_string(),
    )?;
    // zram's pool is charged to no cgroup, so swap takes the same ceiling
    // as memory rather than the kernel's unbounded default
    // (applications/resource-caps.md).
    write_control(
        &directory.join("memory.swap.max"),
        &limits.memory_max_bytes.to_string(),
    )?;
    write_control(&directory.join("memory.oom.group"), "1")?;
    write_control(&directory.join("pids.max"), &limits.pids_max.to_string())?;
    write_control(
        &directory.join("cpu.max"),
        &format!("{} {}", limits.cpu_quota_usec, limits.cpu_period_usec),
    )?;
    require_configuration(directory, limits)
}

fn require_configuration(directory: &Path, limits: ResolvedResourceLimits) -> io::Result<()> {
    for (name, expected) in [
        ("memory.high", limits.memory_high_bytes.to_string()),
        ("memory.max", limits.memory_max_bytes.to_string()),
        ("memory.swap.max", limits.memory_max_bytes.to_string()),
        ("memory.oom.group", "1".to_string()),
        ("pids.max", limits.pids_max.to_string()),
        (
            "cpu.max",
            format!("{} {}", limits.cpu_quota_usec, limits.cpu_period_usec),
        ),
    ] {
        let actual = read_control(&directory.join(name))?;
        if actual != expected {
            return Err(io::Error::other(format!(
                "application cgroup {name} read back as {actual:?}, expected {expected:?}"
            )));
        }
    }
    Ok(())
}

fn require_delegation(root: &Path, uid: u32, gid: u32) -> io::Result<()> {
    let canonical = fs::canonicalize(root).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "resolve delegated application cgroup {}: {error}",
                root.display()
            ),
        )
    })?;
    if canonical != root {
        return Err(io::Error::other(format!(
            "delegated application cgroup resolves to {}, expected {}",
            canonical.display(),
            root.display()
        )));
    }
    let metadata = fs::symlink_metadata(root)?;
    if !metadata.file_type().is_dir() {
        return Err(io::Error::other(format!(
            "delegated application cgroup {} is not a directory",
            root.display()
        )));
    }
    require_owner(root, uid, gid)?;
    for name in ["cgroup.procs", "cgroup.subtree_control", "cgroup.threads"] {
        require_owner(&root.join(name), uid, gid)?;
    }
    require_words(
        &read_control(&root.join("cgroup.controllers"))?,
        &["cpu", "memory", "pids"],
        "delegated cgroup controllers",
    )?;
    require_words(
        &read_control(&root.join("cgroup.subtree_control"))?,
        &["cpu", "memory", "pids"],
        "delegated cgroup subtree control",
    )
}

fn wait_until_empty(directory: &Path) -> io::Result<()> {
    let deadline = Instant::now()
        .checked_add(CLEANUP_TIMEOUT)
        .ok_or_else(|| io::Error::other("cgroup cleanup deadline overflow"))?;
    loop {
        let procs = read_control(&directory.join("cgroup.procs"))?;
        let populated = event_value(&directory.join("cgroup.events"), "populated")?;
        if procs.is_empty() && !populated {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "cgroup remained populated past the cleanup deadline: \
                 cgroup.procs={procs:?}, populated={populated}"
            )));
        }
        std::thread::sleep(CLEANUP_POLL);
    }
}

/// The files of a leaf that a report reads. Once open they answer for that
/// leaf from any root, and do not keep it from being removed.
struct ReportFiles {
    events: fs::File,
    peak: fs::File,
    cpu: fs::File,
}

impl ReportFiles {
    fn open(directory: &Path) -> io::Result<Self> {
        let open = |name: &str| fs::File::open(directory.join(name));
        Ok(Self {
            events: open("memory.events")?,
            peak: open("memory.peak")?,
            cpu: open("cpu.stat")?,
        })
    }

    fn read(&self) -> io::Result<Report> {
        Ok(Report {
            events: parse_memory_events(read_open(&self.events, &"memory.events")?.trim())?,
            peak: read_open(&self.peak, &"memory.peak")?
                .trim()
                .parse()
                .map_err(|error| io::Error::other(format!("invalid memory.peak: {error}")))?,
            cpu: parse_cpu_stat(read_open(&self.cpu, &"cpu.stat")?.trim())?,
        })
    }
}

fn report(directory: &Path) -> io::Result<Report> {
    ReportFiles::open(directory)?.read()
}

fn parse_cpu_stat(text: &str) -> io::Result<CpuStat> {
    let mut stat = CpuStat::default();
    let mut found_periods = false;
    let mut found_throttled = false;
    let mut found_throttled_usec = false;
    for line in text.lines() {
        let mut fields = line.split_ascii_whitespace();
        let name = fields
            .next()
            .ok_or_else(|| io::Error::other("empty cpu.stat row"))?;
        let value: u64 = fields
            .next()
            .ok_or_else(|| io::Error::other(format!("cpu.stat {name} has no value")))?
            .parse()
            .map_err(|error| io::Error::other(format!("cpu.stat {name} is invalid: {error}")))?;
        if fields.next().is_some() {
            return Err(io::Error::other(format!(
                "cpu.stat {name} has trailing fields"
            )));
        }
        match name {
            "nr_periods" => {
                stat.periods = value;
                found_periods = true;
            }
            "nr_throttled" => {
                stat.throttled = value;
                found_throttled = true;
            }
            "throttled_usec" => {
                stat.throttled_usec = value;
                found_throttled_usec = true;
            }
            _ => {}
        }
    }
    if !(found_periods && found_throttled && found_throttled_usec) {
        return Err(io::Error::other(
            "cpu.stat lacks nr_periods, nr_throttled or throttled_usec",
        ));
    }
    Ok(stat)
}

fn parse_memory_events(text: &str) -> io::Result<MemoryEvents> {
    let mut events = MemoryEvents::default();
    let mut found_high = false;
    let mut found_max = false;
    let mut found_oom = false;
    let mut found_oom_kill = false;
    let mut found_oom_group_kill = false;
    for line in text.lines() {
        let mut fields = line.split_ascii_whitespace();
        let name = fields
            .next()
            .ok_or_else(|| io::Error::other("empty memory.events row"))?;
        let value: u64 = fields
            .next()
            .ok_or_else(|| io::Error::other(format!("memory.events {name} has no value")))?
            .parse()
            .map_err(|error| {
                io::Error::other(format!("memory.events {name} is invalid: {error}"))
            })?;
        if fields.next().is_some() {
            return Err(io::Error::other(format!(
                "memory.events {name} has trailing fields"
            )));
        }
        match name {
            "high" => {
                events.high = value;
                found_high = true;
            }
            "max" => {
                events.max = value;
                found_max = true;
            }
            "oom" => {
                events.oom = value;
                found_oom = true;
            }
            "oom_kill" => {
                events.oom_kill = value;
                found_oom_kill = true;
            }
            "oom_group_kill" => {
                events.oom_group_kill = value;
                found_oom_group_kill = true;
            }
            _ => {}
        }
    }
    if !(found_high && found_max && found_oom && found_oom_kill && found_oom_group_kill) {
        return Err(io::Error::other(
            "memory.events lacks high, max, oom, oom_kill or oom_group_kill",
        ));
    }
    Ok(events)
}

fn event_value(path: &Path, key: &str) -> io::Result<bool> {
    let text = read_control(path)?;
    for line in text.lines() {
        let mut fields = line.split_ascii_whitespace();
        if fields.next() != Some(key) {
            continue;
        }
        return match (fields.next(), fields.next()) {
            (Some("0"), None) => Ok(false),
            (Some("1"), None) => Ok(true),
            _ => Err(io::Error::other(format!(
                "{} has an invalid {key} row",
                path.display()
            ))),
        };
    }
    Err(io::Error::other(format!(
        "{} has no {key} row",
        path.display()
    )))
}

fn write_control(path: &Path, value: &str) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).open(path).map_err(|error| {
        io::Error::new(error.kind(), format!("open {}: {error}", path.display()))
    })?;
    let command = format!("{value}\n");
    let written = file.write(command.as_bytes()).map_err(|error| {
        io::Error::new(error.kind(), format!("write {}: {error}", path.display()))
    })?;
    if written != command.len() {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            format!(
                "write {} consumed {written} of {} bytes",
                path.display(),
                command.len()
            ),
        ));
    }
    Ok(())
}

fn read_control(path: &Path) -> io::Result<String> {
    Ok(read_bounded(path)?.trim().to_string())
}

fn read_bounded(path: &Path) -> io::Result<String> {
    read_open(&fs::File::open(path)?, &path.display())
}

fn read_open(file: &fs::File, name: &dyn std::fmt::Display) -> io::Result<String> {
    let mut bytes = Vec::new();
    file.take(MAX_CONTROL_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CONTROL_BYTES {
        return Err(io::Error::other(format!(
            "{name} exceeds {MAX_CONTROL_BYTES} bytes"
        )));
    }
    String::from_utf8(bytes)
        .map_err(|error| io::Error::other(format!("{name} is not UTF-8: {error}")))
}

fn require_words(text: &str, required: &[&str], name: &str) -> io::Result<()> {
    for required in required {
        if !text.split_ascii_whitespace().any(|word| word == *required) {
            return Err(io::Error::other(format!(
                "{name} lacks required controller {required:?}"
            )));
        }
    }
    Ok(())
}

fn require_owner(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.uid() != uid || metadata.gid() != gid {
        return Err(io::Error::other(format!(
            "{} is not owned by {uid}:{gid}",
            path.display()
        )));
    }
    Ok(())
}

fn validate_instance_name(instance: &str) -> io::Result<()> {
    let Some((application, suffix)) = instance.rsplit_once('-') else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "application cgroup instance has no random suffix",
        ));
    };
    authority::validate_application_name(application)?;
    if suffix.len() != 16
        || !suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "application cgroup instance suffix is not 16 lowercase hexadecimal characters",
        ));
    }
    Ok(())
}

fn instance_belongs_to(instance: &str, application: &str) -> bool {
    validate_instance_name(instance).is_ok()
        && instance
            .strip_prefix(application)
            .is_some_and(|suffix| suffix.starts_with('-') && suffix.len() == 17)
}

fn validate_membership(membership: &str) -> io::Result<()> {
    Delegation::parse_membership(membership).map(|_| ())
}

fn require_membership_text(text: &str, expected: &str) -> io::Result<()> {
    validate_membership(expected)?;
    let mut lines = text.lines();
    let wanted = format!("0::{expected}");
    if lines.next() != Some(wanted.as_str()) || lines.next().is_some() {
        return Err(io::Error::other(format!(
            "unified cgroup membership is {text:?}, expected {wanted:?}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn the_post_exit_report_tolerates_a_leaf_already_reaped() {
        let base =
            std::env::temp_dir().join(format!("td-jail-cgroup-report-{}", std::process::id()));
        let present = base.join("present");
        fs::create_dir_all(&present).unwrap();
        fs::write(
            present.join("memory.events"),
            "low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\noom_group_kill 0\n",
        )
        .unwrap();
        fs::write(present.join("memory.peak"), "4096\n").unwrap();
        fs::write(
            present.join("cpu.stat"),
            "usage_usec 1\nnr_periods 0\nnr_throttled 0\nthrottled_usec 0\n",
        )
        .unwrap();
        let live = Instance {
            directory: present.clone(),
            membership: "/td-user-1000/present".to_string(),
            remove_on_drop: false,
            report: None,
        };
        assert!(live.report_and_release().unwrap().is_some());
        // A leaf the cleanup already removed: gone, not a hard error.
        let gone = Instance {
            directory: base.join("gone"),
            membership: "/td-user-1000/gone".to_string(),
            remove_on_drop: false,
            report: None,
        };
        assert!(gone.report_and_release().unwrap().is_none());
        let _ = fs::remove_dir_all(&base);
    }

    /// The browsers' stage 1 has left the host's root by then, so that the
    /// path names nothing. An application killed for memory still says so.
    #[test]
    fn a_held_report_is_read_when_the_path_is_gone() {
        let owned = td_fs::TempDir::new("cgroup-report").unwrap();
        let leaf = owned.path().join("leaf");
        fs::create_dir(&leaf).unwrap();
        let events = |oom_kill: u64| {
            format!("low 0\nhigh 0\nmax 0\noom 0\noom_kill {oom_kill}\noom_group_kill 0\n")
        };
        fs::write(leaf.join("memory.events"), events(0)).unwrap();
        fs::write(leaf.join("memory.peak"), "4096\n").unwrap();
        fs::write(
            leaf.join("cpu.stat"),
            "nr_periods 0\nnr_throttled 0\nthrottled_usec 0\n",
        )
        .unwrap();
        let mut instance = Instance {
            directory: leaf.clone(),
            membership: "/td-user-1000/leaf".to_string(),
            remove_on_drop: false,
            report: None,
        };
        instance.hold_report().unwrap();
        // The kill comes later, and the report must tell of it.
        fs::write(leaf.join("memory.events"), events(3)).unwrap();
        fs::rename(&leaf, owned.path().join("elsewhere")).unwrap();
        let report = instance.report_and_release().unwrap().unwrap();
        assert_eq!(report.events.oom_kill, 3);
        let why = report.ended_by_memory(1280 << 20).unwrap();
        assert!(why.contains("all the memory it may, 1280 MiB"), "{why}");
        assert_eq!(Report::default().ended_by_memory(1280 << 20), None);
        assert_eq!(report.peak, 4096);
        assert!(leaf_is_gone(&io::Error::from_raw_os_error(ENODEV)));
    }

    #[test]
    fn a_task_reaped_mid_read_is_gone_rather_than_unreadable() {
        // The reason this function exists, pinned: `std` does NOT map
        // `ESRCH` to `NotFound`, so a caller matching on kind alone treats
        // the clearest possible "this process is gone" as a hard error.
        // Should a future `std` start mapping it, this assertion is what
        // says so rather than leaving the special case looking redundant.
        let esrch = std::io::Error::from_raw_os_error(super::ESRCH);
        assert_ne!(
            esrch.kind(),
            std::io::ErrorKind::NotFound,
            "ESRCH now has a kind; the raw-number check may be redundant"
        );
        assert!(super::reads_as_gone(&esrch));
        assert!(super::reads_as_gone(&std::io::Error::from(
            std::io::ErrorKind::NotFound
        )));
        // And nothing else. A permission problem or a short read is a
        // reason to fail, not evidence of a teardown.
        for errno in [13, 5, 22] {
            let other = std::io::Error::from_raw_os_error(errno);
            assert!(
                !super::reads_as_gone(&other),
                "errno {errno} must not read as a reaped process"
            );
        }
    }

    #[test]
    fn instance_and_membership_grammars_are_closed() {
        let instance = "firefox-0123456789abcdef";
        validate_instance_name(instance).unwrap();
        assert!(instance_belongs_to(instance, "firefox"));
        assert!(!instance_belongs_to(instance, "fire"));
        validate_instance_for_application(instance, "firefox").unwrap();
        assert!(validate_instance_for_application(instance, "fire").is_err());
        assert!(require_process_membership(0, "/td-user-1000/firefox-0123456789abcdef").is_err());
        let membership = format!("/{DELEGATE_COMPONENT}/{instance}");
        assert_eq!(membership_for_instance(instance, 1000).unwrap(), membership);
        validate_membership(&membership).unwrap();
        require_membership_text(&format!("0::{membership}\n"), &membership).unwrap();
        for invalid in [
            "firefox",
            "firefox-0123",
            "firefox-0123456789abcdeG",
            "fire/fox-0123456789abcdef",
        ] {
            assert!(
                validate_instance_name(invalid).is_err(),
                "accepted {invalid:?}"
            );
        }
        assert!(require_membership_text("1:name:/elsewhere\n", &membership).is_err());
        assert!(require_membership_text("0::/elsewhere\n", &membership).is_err());
    }

    #[test]
    fn external_identities_select_disjoint_delegations() {
        let instance = "mail-0123456789abcdef";
        for uid in [1000, 65536, 65537, 98303, 98304, 131071, 131072, 163839] {
            let mut scratch = [0; COMPONENT_BYTES];
            let delegation = Delegation::for_uid(uid, &mut scratch).unwrap();
            let membership = membership_for_instance(instance, uid).unwrap();
            let (parsed, leaf) = Delegation::parse_membership(&membership).unwrap();
            assert_eq!(parsed.uid, uid);
            assert_eq!(leaf, instance);
            assert_eq!(parsed.root(), delegation.root());
            assert_eq!(
                delegation.root().join(instance),
                Path::new("/sys/fs/cgroup").join(membership.trim_start_matches('/'))
            );
            assert!(parsed.require_uid(uid).is_ok());
            assert!(parsed.require_uid(uid + 1).is_err());
        }
        assert_eq!(
            membership_for_instance(instance, 65536).unwrap(),
            "/td-app-65536/mail-0123456789abcdef"
        );
        assert_eq!(
            Delegation::for_uid(1000, &mut [0; COMPONENT_BYTES])
                .unwrap()
                .root(),
            Path::new(CGROUP_ROOT)
        );
        assert_ne!(
            Delegation::for_uid(65536, &mut [0; COMPONENT_BYTES])
                .unwrap()
                .root(),
            Delegation::for_uid(65537, &mut [0; COMPONENT_BYTES])
                .unwrap()
                .root()
        );
        // A sandbox's or workspace's account is the shared delegation's
        // `td-workload-UID`, never an application's spelling.
        assert_eq!(
            membership_for_instance(instance, 98304).unwrap(),
            "/td-workload-98304/mail-0123456789abcdef"
        );
        assert_eq!(
            Delegation::for_uid(98304, &mut [0; COMPONENT_BYTES])
                .unwrap()
                .component,
            crate::workload_accounts::delegation(98304)
                .unwrap()
                .to_string()
        );
        for uid in [0, 991, 1001, 65534, 65535, 163840, 2147483647, u32::MAX] {
            assert!(Delegation::for_uid(uid, &mut [0; COMPONENT_BYTES]).is_err());
        }
        for component in [
            "td-app-1000",
            "td-app-065536",
            "td-app-+65536",
            "td-app-65535",
            "td-app-2147483648",
            "td-app-98304",
            "td-workload-65536",
            "td-workload-098304",
            "td-workload-163840",
            "td-workload-1000",
            "td-user-1001",
        ] {
            assert!(
                validate_membership(&format!("/{component}/{instance}")).is_err(),
                "{component}"
            );
        }
        let first = membership_for_instance(instance, 65536).unwrap();
        let second = membership_for_instance(instance, 65537).unwrap();
        assert!(require_membership_text(&format!("0::{second}\n"), &first).is_err());
        for nested in [
            "../mail-0123456789abcdef",
            "/mail-0123456789abcdef",
            "a/mail-0123456789abcdef",
        ] {
            assert_eq!(
                validate_membership(&format!("/td-app-65536/{nested}"))
                    .unwrap_err()
                    .to_string(),
                "application cgroup membership is not one direct child"
            );
        }
        // Exercise the production cleanup planner without touching host cgroups.
        let error = owned_membership(&first, 65537).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(owned_membership(&first, 65536).is_ok());
    }

    #[test]
    fn memory_event_diagnostics_require_the_enforcement_rows() {
        let parsed =
            parse_memory_events("low 0\nhigh 2\nmax 3\noom 4\noom_kill 5\noom_group_kill 6\n")
                .unwrap();
        assert_eq!(
            parsed,
            MemoryEvents {
                high: 2,
                max: 3,
                oom: 4,
                oom_kill: 5,
                oom_group_kill: 6,
            }
        );
        assert!(parse_memory_events("high 0\nmax 0\noom 0\noom_kill 0\n").is_err());
        assert!(
            parse_memory_events("high 0 extra\nmax 0\noom 0\noom_kill 0\noom_group_kill 0\n")
                .is_err()
        );
    }

    #[test]
    fn cpu_diagnostics_require_the_bandwidth_rows() {
        let parsed = parse_cpu_stat(
            "usage_usec 100\nuser_usec 60\nsystem_usec 40\nnr_periods 7\nnr_throttled 2\nthrottled_usec 15\n",
        )
        .unwrap();
        assert_eq!(
            parsed,
            CpuStat {
                periods: 7,
                throttled: 2,
                throttled_usec: 15,
            }
        );
        assert!(parse_cpu_stat("usage_usec 100\nnr_periods 7\nnr_throttled 2\n").is_err());
        assert!(parse_cpu_stat("nr_periods 7 extra\nnr_throttled 2\nthrottled_usec 15\n").is_err());
    }

    #[test]
    fn controller_words_are_tokens_not_substrings() {
        require_words("cpu memory pids", &["cpu", "memory", "pids"], "controllers").unwrap();
        assert!(require_words("cpu memoryish pids", &["memory"], "controllers").is_err());
    }

    #[test]
    fn process_token_evidence_is_exact_and_bounded() {
        assert!(valid_process_token("-contentproc"));
        assert!(valid_process_token("tmc"));
        assert!(valid_process_token("tn"));
        assert!(!valid_process_token(""));
        assert!(!valid_process_token("content proc"));
        assert!(!valid_process_token("bad\nargument"));
        assert!(!valid_process_token(
            &"x".repeat(MAX_PROCESS_TOKEN_BYTES + 1)
        ));
        let command = b"/app/lib/firefox/firefox\0-contentproc\0--channel=7\0";
        assert!(command_has_token(command, "-contentproc"));
        assert!(!command_has_token(command, "contentproc"));
        assert!(!command_has_token(command, "-content"));
        // The program an entry runs as, with or without a directory, and
        // nothing in between: a path component is not a program name, and
        // an argv[0] that ends in a slash names no program at all.
        assert!(command_has_token(command, "firefox"));
        assert!(command_has_token(b"/app/bin/tmc\0", "tmc"));
        assert!(command_has_token(b"tn\0--offline\0", "tn"));
        assert!(!command_has_token(b"/app/bin/tmc\0", "bin"));
        assert!(!command_has_token(b"/app/bin/tmc\0", "tm"));
        assert!(!command_has_token(b"/app/bin/tmc/\0", "tmc"));
        assert!(!command_has_token(b"/\0", "tmc"));
        assert!(!command_has_token(b"", "tmc"));
        assert!(!command_has_token(b"/app/bin/tmc\0", ""));
        // A program token reads argv[0] alone: a wrapper carrying the name
        // as an argument is not the program, and the namespace-init stage,
        // which carries the entry path after `--launch`, names no program
        // by the path as a word either. A flag token reads the words alone.
        assert!(!command_has_token(
            b"/usr/bin/strace\0-o\0log\0tmc\0",
            "tmc"
        ));
        assert!(!command_has_token(STAGE2_COMMAND, "tmc"));
        assert!(!command_has_token(STAGE2_COMMAND, "/app/bin/tmc"));
        assert!(!valid_process_token("/app/bin/tmc"));
        assert!(command_has_token(STAGE2_COMMAND, "td-jail"));
        assert!(!command_has_token(
            b"/app/bin/-contentproc\0",
            "-contentproc"
        ));
    }

    const STAGE2_COMMAND: &[u8] =
        b"/td/store/h-td-jail-0.1.0/bin/td-jail\0--stage2\0tok\0--launch\0/app/bin/tmc\0";

    #[test]
    fn transient_or_oversized_process_commands_are_skipped() {
        let path = std::env::temp_dir().join(format!(
            "td-jail-process-command-{}-{}",
            std::process::id(),
            line!()
        ));
        fs::write(&path, b"firefox\0-contentproc\0").unwrap();
        assert_eq!(
            read_process_command(&path).unwrap(),
            b"firefox\0-contentproc\0"
        );
        fs::write(
            &path,
            vec![0u8; usize::try_from(MAX_PROCESS_CMDLINE_BYTES).unwrap() + 1],
        )
        .unwrap();
        assert!(read_process_command(&path).is_none());
        fs::remove_file(&path).unwrap();
        assert!(read_process_command(&path).is_none());
    }

    #[test]
    fn namespace_pid_and_sandbox_rows_are_exact() {
        let status =
            "Name:\tfirefox\nNSpid:\t8123\t17\nNoNewPrivs:\t1\nSeccomp:\t2\nSeccomp_filters:\t3\n";
        assert_eq!(namespace_process_id(status).unwrap(), 17);
        assert_eq!(decimal_status_field(status, "NoNewPrivs:").unwrap(), 1);
        assert_eq!(decimal_status_field(status, "Seccomp:").unwrap(), 2);
        assert_eq!(decimal_status_field(status, "Seccomp_filters:").unwrap(), 3);
        assert!(namespace_process_id(&status.replace("NSpid:", "Pidns:")).is_err());
        assert!(decimal_status_field(status, "NoNewPriv:").is_err());
    }

    #[test]
    fn the_filter_probe_reads_only_a_sandboxed_namespace_init_and_its_own_word() {
        let init =
            "Name:\ttd-jail\nNSpid:\t8123\t1\nNoNewPrivs:\t1\nSeccomp:\t2\nSeccomp_filters:\t1\n";
        let command =
            b"/app/td-jail\0--launch\0/app/bin/td-mail\0--application-filter\0mail\0--x\0";
        assert!(stage2_holds_filter(command, "mail", init));
        assert!(!stage2_holds_filter(command, "news", init));
        assert!(!stage2_holds_filter(command, "standard", init));
        // Only the program's own arguments follow the launch's word.
        let forged = b"td-jail\0--application-filter\0standard\0--application-filter\0mail\0";
        assert!(!stage2_holds_filter(forged, "mail", init));
        assert!(!stage2_holds_filter(
            b"td-jail\0--application-filter\0",
            "mail",
            init
        ));
        assert!(!stage2_holds_filter(b"td-jail\0mail\0", "mail", init));
        for status in [
            init.replace("\t1\nNoNewPrivs", "\t2\nNoNewPrivs"),
            init.replace("NoNewPrivs:\t1", "NoNewPrivs:\t0"),
            init.replace("Seccomp:\t2", "Seccomp:\t0"),
            init.replace("Seccomp_filters:\t1", "Seccomp_filters:\t0"),
            init.replace("NSpid:", "Pidns:"),
        ] {
            assert!(!stage2_holds_filter(command, "mail", &status), "{status}");
        }
    }

    #[test]
    fn process_token_requires_the_installed_application_sandbox() {
        let status =
            "Name:\tfirefox\nNSpid:\t8123\t17\nNoNewPrivs:\t1\nSeccomp:\t2\nSeccomp_filters:\t3\n";
        let command = b"/app/lib/firefox/firefox\0--marionette\0";
        assert_eq!(
            token_process_sandbox(command, "--marionette", status)
                .unwrap()
                .namespace_pid,
            17
        );
        assert!(token_process_sandbox(command, "-contentproc", status).is_none());
        let namespace_init = status.replace("NSpid:\t8123\t17", "NSpid:\t8123\t1");
        assert!(token_process_sandbox(command, "--marionette", &namespace_init).is_none());
        assert!(token_process_sandbox(
            command,
            "--marionette",
            &status.replace("NoNewPrivs:\t1", "NoNewPrivs:\t0"),
        )
        .is_none());
        assert!(token_process_sandbox(
            command,
            "--marionette",
            &status.replace("Seccomp:\t2", "Seccomp:\t0"),
        )
        .is_none());
        assert!(token_process_sandbox(
            command,
            "--marionette",
            &status.replace("Seccomp_filters:\t3", "Seccomp_filters:\t0"),
        )
        .is_none());

        let content_command = b"/app/lib/firefox/firefox-bin\0-contentproc\0";
        assert_eq!(
            token_process_sandbox(content_command, "-contentproc", status)
                .unwrap()
                .namespace_pid,
            17
        );
        assert!(token_process_sandbox(content_command, "-contentproc", &namespace_init).is_none());

        // A program-name token is held to the same namespace PID: the entry
        // is the namespace init's child, and the namespace init itself,
        // which runs as `td-jail`, answers for no token.
        let entry_command = b"/app/bin/tmc\0";
        assert_eq!(
            token_process_sandbox(entry_command, "tmc", status)
                .unwrap()
                .namespace_pid,
            17
        );
        assert!(token_process_sandbox(entry_command, "tmc", &namespace_init).is_none());
        assert!(token_process_sandbox(STAGE2_COMMAND, "td-jail", &namespace_init).is_none());
        assert!(token_process_sandbox(STAGE2_COMMAND, "tmc", status).is_none());
    }

    #[test]
    fn stable_process_identity_ignores_dynamic_status_rows() {
        let before = "Name:\tfirefox\nNSpid:\t8123\t17\nVmRSS:\t100 kB\nNoNewPrivs:\t1\nSeccomp:\t2\nSeccomp_filters:\t2\nvoluntary_ctxt_switches:\t9\n";
        let after = "Name:\tfirefox\nNSpid:\t8123\t17\nVmRSS:\t180 kB\nNoNewPrivs:\t1\nSeccomp:\t2\nSeccomp_filters:\t3\nvoluntary_ctxt_switches:\t12\n";
        assert_ne!(before, after);
        let initial = sandbox_status(before).unwrap();
        let revalidated = sandbox_status(after).unwrap();
        assert_eq!(
            revalidated_sandbox(initial, revalidated, 4242, 4242),
            Some(revalidated)
        );
        assert_eq!(revalidated.filters, 3);
        assert_eq!(
            revalidated_sandbox(
                initial,
                ProcessSandbox {
                    namespace_pid: 18,
                    ..revalidated
                },
                4242,
                4242,
            ),
            None
        );
        assert_eq!(revalidated_sandbox(initial, revalidated, 4242, 4243), None);

        let stat = "8123 (firefox child) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 4242 20";
        assert_eq!(process_starttime(stat).unwrap(), 4242);
        assert!(process_starttime("8123 firefox S 1 2").is_err());
        let path = std::env::temp_dir().join(format!(
            "td-jail-process-starttime-{}-{}",
            std::process::id(),
            line!()
        ));
        fs::write(&path, stat).unwrap();
        assert_eq!(revalidated_process_starttime(&path, 4242), Some(4242));
        assert_eq!(revalidated_process_starttime(&path, 4243), None);
        fs::remove_file(path).unwrap();
        assert_eq!(
            process_token_evidence("firefox-abcd", "--marionette", 8123, 4242),
            "TD-JAIL-PROCESS-TOKEN-OK instance=firefox-abcd token=--marionette \
             pid=8123 starttime=4242"
        );
    }
}
